"""Inspect or settle one existing standalone Valkey expense with all its original caps.

Stop writers, back up the primary and pipe a private JSON record on stdin.
The operator must independently verify and preserve the final spend evidence.
The command never initializes or resets missing state and never ages out claims.
"""

import asyncio
import json
import re
import sys
from datetime import date

from .budget import Hold
from .errors import GatewayError
from .reconcile_budget import _run_cli, _settlement_amount
from .valkey_budget import _MONTH_FIELD, ValkeyCalendarBudget, _integer, _month_key, _month_marker
from .valkey_policy import primary, validate_namespace

_ATTEMPT = re.compile(r"[0-9]{4}-[0-9]{2}:[0-9]{2}:[0-9a-f]{32}")


def _limits(data):
    daily, monthly = data.pop("daily"), data.pop("monthly")
    if not isinstance(daily, dict) or not isinstance(monthly, dict) or not (daily or monthly):
        raise ValueError
    owners = set()
    for name in daily.keys() | monthly.keys():
        scope, _, identity = name.partition(":")
        if scope not in {"client", "team"} or scope in owners or not identity.strip() or "\0" in identity:
            raise ValueError
        owners.add(scope)
    return daily, monthly


async def _pending_record(conn, key, namespace, month, field, raw):
    attempt = field[2:].decode("ascii")
    if not _ATTEMPT.fullmatch(attempt) or not attempt.startswith(month + ":"):
        raise ValueError
    day = date.fromisoformat(month + "-" + attempt[8:10]).isoformat()
    _, estimate, raw_names = raw.split(b":", 2)
    names = json.loads(raw_names)
    if not isinstance(names, list) or not 1 <= len(names) <= 4 or not all(isinstance(n, str) for n in names):
        raise ValueError
    balances = await conn.hmget(key, ["s:" + name for name in names])
    periods = {day: {}, month: {}}
    for name, value in zip(names, balances, strict=True):
        period, _, owner = name.partition(":")
        if not value or period not in periods or owner in periods[period]:
            raise ValueError
        periods[period][owner] = _integer(value.split(b":", 1)[0])
    result = dict(namespace=namespace, attempt=attempt, estimate=_integer(estimate),
                  daily=periods[day], monthly=periods[month])
    daily, monthly = _limits(result.copy())
    ledger = ValkeyCalendarBudget(conn, namespace, daily=daily, monthly=monthly)
    # Confirm this exact group and estimate atomically before offering the operator a record.
    if await ledger.inspect(Hold(attempt, result["estimate"])) is not None:
        raise ValueError
    return result


async def _pending(data):
    """Page one stopped deployment's monthly hash. Cursors are opaque decimal strings."""
    namespace = validate_namespace(data.pop("namespace"))
    month = data.pop("month")
    cursor = data.pop("cursor", "0")
    if data or not isinstance(cursor, str) or date.fromisoformat(month + "-01").isoformat()[:7] != month:
        raise ValueError
    start = _integer(cursor.encode("ascii"), bits=64)
    key = _month_key(namespace, month)
    async with primary() as conn:
        try:
            async with conn.pipeline(transaction=True) as pipe:
                pipe.pttl(key).hlen(key).hget(key, _MONTH_FIELD)
                pipe.hscan(key, cursor=start, match="a:*", count=128)
                ttl, size, marker, (next_cursor, entries) = await pipe.execute()
            _, count = _month_marker(key, ttl, size, marker)
            records = [
                await _pending_record(conn, key, namespace, month, name, value)
                for name, value in entries.items() if value.startswith(b":")
            ]
            if len(records) > count or (start == next_cursor == 0 and len(records) != count):
                raise ValueError
            return {"cursor": str(next_cursor), "pending": count, "records": records}
        except Exception:
            # Never expose driver diagnostics or print a partially validated page.
            raise ValueError from None


async def _reconcile(action, data):
    if action == "pending":
        return await _pending(data.copy())
    if action not in ("inspect", "apply"):
        raise ValueError
    data = data.copy()
    namespace = validate_namespace(data.pop("namespace"))
    daily, monthly = _limits(data)
    actual = _settlement_amount(data) if action == "apply" else None
    if data.keys() != {"attempt", "estimate"}:
        raise ValueError
    hold = Hold(**data)
    if not _ATTEMPT.fullmatch(hold.attempt):
        raise ValueError
    async with primary() as connection:
        ledger = ValkeyCalendarBudget(connection, namespace, daily=daily, monthly=monthly)
        if actual is not None:
            # The settlement script compares the attempt, estimate, all scope names,
            # caps and any prior settlement together on the primary.
            await ledger.settle(hold, actual)
            return {"status": "settled"}
        value, hint = await ledger.inspect_request(hold)
        return {"status": "pending", **hint} if value is None else {"status": "settled", "actual": value}


def _run(action, data):
    try:
        return asyncio.run(_reconcile(action, data))
    except GatewayError:
        raise ValueError from None


def main():
    return _run_cli(_run, __spec__.name, __doc__, actions=("pending", "inspect", "apply"))


if __name__ == "__main__":
    sys.exit(main())
