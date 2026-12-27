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


async def _wait_for_load(client):
    from redis.exceptions import BusyLoadingError, ConnectionError

    # Valkey can answer INFO with aof_enabled=0 while loading an existing log.
    for _ in range(300):
        try:
            info = await client.info("persistence")
            if not info["loading"]:
                return info
        except (BusyLoadingError, ConnectionError):
            pass
        await asyncio.sleep(0.1)
    raise SystemExit("Valkey timed out while connecting or loading the ledger.")


async def initialize():
    async with primary() as client:
        await _wait_for_load(client)
        await provision_month(client, NAMESPACE, today().strftime("%Y-%m"))


async def storage_info():
    async with primary() as client:
        info = await _wait_for_load(client)
        fsync = "off"
        if info["aof_enabled"]:
            fsync = (await client.config_get("appendfsync"))["appendfsync"]
        return {
            "appendfsync": fsync,
            "scripts": {k: v for k, v in (await client.info("commandstats")).items() if "eval" in k},
            "used_cpu": {k: v for k, v in (await client.info("cpu")).items() if k in ("used_cpu_sys", "used_cpu_user")},
            "evicted_keys": (await client.info("stats"))["evicted_keys"],
            "aof_last_write_status": info.get("aof_last_write_status"),
            "aof_last_bgrewrite_status": info.get("aof_last_bgrewrite_status"),
            "aof_rewrites": info.get("aof_rewrites"),
            "aof_rewrite_in_progress": info.get("aof_rewrite_in_progress"),
            "aof_delayed_fsync": info.get("aof_delayed_fsync"),
        }


def check_storage(info, expected):
    if info["appendfsync"] != expected:
        raise SystemExit(f"Expected appendfsync={expected}, got {info['appendfsync']}.")
    if info["evicted_keys"]:
        raise SystemExit(f"Valkey evicted {info['evicted_keys']} keys.")
    if expected != "off":
        for field in ("aof_last_write_status", "aof_last_bgrewrite_status"):
            if info[field] != "ok":
                raise SystemExit(f"Valkey reported {field}={info[field]}.")


def configure(root: Path, model: str, token: str, shared: bool, **options):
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
            **options,
        )
    path = root / "policy.json"
    path.write_text(json.dumps(policy))
    path.chmod(0o600)
    os.environ["FORGEBENCH_GATEWAY_POLICY"] = str(path)


async def balances():
    """Read the committed totals. Idle allowances return within seconds of the last call."""
    for _ in range(20):
        day, snapshots = await _snapshots()
        if not any(s.held for s in snapshots):
            break
        await asyncio.sleep(0.5)
    if len(snapshots) != 4 or any(s.held for s in snapshots):
        raise SystemExit("Expected four budget balances with no pending holds.")
    return day, [s.committed for s in snapshots]


async def _snapshots():
    day = today()
    scopes = ("client:demo", "team:team")
    async with primary() as client:
        ledger = ValkeyCalendarBudget(
            client,
            NAMESPACE,
            daily=dict.fromkeys(scopes, LIMITS["daily"]),
            monthly=dict.fromkeys(scopes, LIMITS["monthly"]),
        )
        return day, await ledger.for_day(day).snapshots()


def reconcile(before, calls: int, input_tokens: int):
    day, start = before
    end_day, end = asyncio.run(balances())
    if day != end_day:
        raise SystemExit("The run crossed UTC midnight. Repeat within one budget day.")
    amount = calls * (input_tokens * INPUT_PRICE + OUTPUT_TOKENS * OUTPUT_PRICE)
    if any(b - a != amount for a, b in zip(start, end, strict=True)):
        raise SystemExit("Budget settlement differs from the mock's reported usage.")
    return {"balances_checked": 4, "units_per_balance": amount, "pending_holds": 0}
