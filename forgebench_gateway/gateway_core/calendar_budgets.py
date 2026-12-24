"""Per-client SQLite budgets selected at admission by UTC calendar period."""

import json
from collections.abc import Callable, Iterator, Mapping
from datetime import datetime, timezone
from math import floor
from pathlib import Path
from time import time
from typing import Literal

from .budget import _amount
from .sqlite_budget import SQLiteBudget


class CalendarBudgets(Mapping[str, SQLiteBudget]):
    """Pass directly to scoped_budget_admit. Each lookup pins one ledger."""

    def __init__(
        self,
        path: str | Path,
        limits: Mapping[str, int],
        *,
        period: Literal["day", "month"],
        namespace: str,
        clock: Callable[[], float] = time,
    ):
        self._path = Path(path)
        if not self._path.is_absolute():
            raise ValueError("Expected an absolute local database path")
        if period not in ("day", "month"):
            raise ValueError("Expected a day or month budget period")
        if not isinstance(namespace, str) or not namespace.strip():
            raise ValueError("Expected a nonempty budget namespace")
        self._limits = dict(limits)
        for client, cap in self._limits.items():
            if not isinstance(client, str) or not client.strip():
                raise ValueError("Expected a nonempty client identifier")
            _amount(cap)
        self._namespace = namespace
        self._period = period
        self._clock = clock

    def __iter__(self) -> Iterator[str]:
        return iter(self._limits)

    def __len__(self) -> int:
        return len(self._limits)

    def __getitem__(self, client: str) -> SQLiteBudget:
        return self.at(client, self._clock())

    def at(self, client: str, timestamp: float) -> SQLiteBudget:
        """Select a historical ledger for inspection or reconciliation."""
        cap = self._limits[client]
        date = datetime.fromtimestamp(floor(timestamp), timezone.utc).date().isoformat()
        label = date if self._period == "day" else date[:7]
        scope = json.dumps(
            ["calendar-v1", self._namespace, client, self._period, label],
            separators=(",", ":"),
        )
        return SQLiteBudget(self._path, scope, cap)

    def for_teams(self, membership: Mapping[str, str]) -> Mapping[str, SQLiteBudget]:
        """Treat limit IDs as teams and expose only explicitly assigned clients."""
        members = dict(membership)
        for client, team in members.items():
            if not isinstance(client, str) or not client.strip():
                raise ValueError("Expected a nonempty client identifier")
            if not isinstance(team, str) or team not in self._limits:
                raise ValueError("Unknown budget team")
        return _TeamBudgets(self, members)


class _TeamBudgets(Mapping[str, SQLiteBudget]):
    def __init__(self, budgets: CalendarBudgets, members: dict[str, str]):
        self._budgets = budgets
        self._members = members

    def __iter__(self) -> Iterator[str]:
        return iter(self._members)

    def __len__(self) -> int:
        return len(self._members)

    def __getitem__(self, client: str) -> SQLiteBudget:
        return self._budgets[self._members[client]]
