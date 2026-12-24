"""Read an operator's UTC budget balances without reserving or settling spend."""

from collections.abc import Collection
from dataclasses import dataclass
from datetime import date, datetime, timezone

from .budget import BudgetSnapshot
from .errors import GatewayError
from .valkey_budget import _MONTH_FIELD, _bytes, _integer, _month_key, _month_marker, _name


@dataclass(frozen=True, slots=True)
class CalendarReport:
    """A single primary read. A missing counter has no pinned limit yet."""

    namespace: str
    day: date
    observed_at: datetime
    sealed: bool
    pending_attempts: int
    daily: dict[str, BudgetSnapshot | None]
    monthly: dict[str, BudgetSnapshot | None]


def _balance(raw: str | bytes | None, pending: int) -> BudgetSnapshot | None:
    if raw is None:
        return None
    limit, committed, held = map(_integer, _bytes(raw).split(b":"))
    if held > limit or (held and not pending):
        raise ValueError
    return BudgetSnapshot(limit, committed, held, limit - committed - held)


def _scopes(names: Collection[str]) -> tuple[str, ...]:
    if isinstance(names, (str, bytes)):
        raise ValueError("Expected a collection of budget scopes")
    result = tuple(names)
    if any(type(name) is not str for name in result) or len(set(result)) != len(result):
        raise ValueError("Expected distinct budget scopes within each period")
    return result


async def read_calendar_report(
    client, namespace: str, day: date, *, daily: Collection[str] = (), monthly: Collection[str] = (),
) -> CalendarReport:
    """Read up to 2,048 daily and monthly scopes in one read-only transaction.

    Use an async client connected to the authoritative primary. Scope names
    come from trusted configuration (e.g. "client:alex" and "team:design").
    An absent or misspelled scope yields None. Pending attempts cover the
    entire month, including scopes outside this selection.
    """
    if type(day) is not date:
        raise ValueError("Expected a UTC date")
    daily_names, monthly_names = _scopes(daily), _scopes(monthly)
    if not 1 <= len(daily_names) + len(monthly_names) <= 2048:
        raise ValueError("Expected 1 to 2,048 budget scopes")
    month = day.isoformat()[:7]
    key = _month_key(namespace, month)
    fields = [_MONTH_FIELD]
    for period, names in ((day.isoformat(), daily_names), (month, monthly_names)):
        prefix = f"s:{period}:".encode()
        fields.extend(prefix + _name(name) for name in names)
    try:
        async with client.pipeline(transaction=True) as pipe:
            pipe.time().pttl(key).hlen(key).hmget(key, fields)
            (seconds, micros), ttl, size, (marker, *rows) = await pipe.execute()
        observed = datetime.fromtimestamp(seconds, timezone.utc).replace(microsecond=micros)
        if day > observed.date():
            raise ValueError
        sealed, pending = _month_marker(key, ttl, size, marker)
        balances = [_balance(raw, pending) for raw in rows]
        return CalendarReport(
            namespace, day, observed, sealed, pending,
            dict(zip(daily_names, balances[:len(daily_names)], strict=True)),
            dict(zip(monthly_names, balances[len(daily_names):], strict=True)),
        )
    except Exception:
        # Driver errors can include credentials. Never publish a partial report.
        raise GatewayError(503, "Gateway budget unavailable") from None
