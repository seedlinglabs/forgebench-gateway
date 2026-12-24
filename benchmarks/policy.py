"""Provision synthetic access and check the four balances after a timed run."""

import asyncio
import json
import os
from datetime import datetime, timezone
from pathlib import Path

from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys
from forgebench_gateway.gateway_core.valkey_budget import (
    ValkeyCalendarBudget,
    provision_month,
)
from forgebench_gateway.gateway_core.valkey_policy import primary

NAMESPACE = "benchmark"
LIMITS = {"daily": 10**11, "monthly": 10**12}
INPUT_PRICE = 2
OUTPUT_PRICE = 8
OUTPUT_TOKENS = 16


def today():
    return datetime.now(timezone.utc).date()


async def initialize():
    from redis.exceptions import ConnectionError

    async with primary() as client:
        for _ in range(50):
            try:
                await client.ping()
                break
            except ConnectionError:
                await asyncio.sleep(0.1)
        await provision_month(client, NAMESPACE, today().strftime("%Y-%m"))


def configure(root: Path, model: str, token: str, shared: bool):
    registry = root / "keys.db"
    access = ClientAccess(
        "demo", frozenset({model}), frozenset({"/v1/chat/completions"})
    )
    SQLiteClientKeys(registry).register(token, access)
    policy = {"version": 1, "key_db": str(registry)}
    if shared:
        os.environ["FORGEBENCH_GATEWAY_BUDGET_URL"] = "redis://127.0.0.1:6379/0"
        asyncio.run(initialize())
        price = {
            "reserve_max_output": True,
            "input_per_token": INPUT_PRICE,
            "output_per_token": OUTPUT_PRICE,
        }
        policy.update(
            valkey_budget_namespace=NAMESPACE,
            client_budgets={"demo": LIMITS},
            client_teams={"demo": "team"},
            team_budgets={"team": LIMITS},
            model_prices={"openai": {model: {"text": price}}},
        )
    path = root / "policy.json"
    path.write_text(json.dumps(policy))
    path.chmod(0o600)
    os.environ["FORGEBENCH_GATEWAY_POLICY"] = str(path)


async def balances():
    day = today()
    scopes = ("client:demo", "team:team")
    async with primary() as client:
        ledger = ValkeyCalendarBudget(
            client,
            NAMESPACE,
            daily=dict.fromkeys(scopes, LIMITS["daily"]),
            monthly=dict.fromkeys(scopes, LIMITS["monthly"]),
        )
        snapshots = await ledger.for_day(day).snapshots()
    if len(snapshots) != 4 or any(s.held for s in snapshots):
        raise SystemExit("Expected four budget balances with no pending holds.")
    return day, [s.committed for s in snapshots]


def reconcile(before, calls: int, input_tokens: int):
    day, start = before
    end_day, end = asyncio.run(balances())
    if day != end_day:
        raise SystemExit("The run crossed UTC midnight. Repeat within one budget day.")
    amount = calls * (input_tokens * INPUT_PRICE + OUTPUT_TOKENS * OUTPUT_PRICE)
    if any(b - a != amount for a, b in zip(start, end, strict=True)):
        raise SystemExit("Budget settlement differs from the mock's reported usage.")
    return {"balances_checked": 4, "units_per_balance": amount, "pending_holds": 0}
