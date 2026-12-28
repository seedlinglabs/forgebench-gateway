"""Opt-in budget hooks. Bind one store per trusted budget scope and period.

Amounts are integer multiples of a caller-selected unit. The caller supplies
pricing and a stable opaque ID per billable attempt, never a raw API key.
"""

import asyncio
import logging
from collections.abc import Awaitable, Callable, Mapping
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass, field
from threading import Lock
from typing import Protocol, TypeVar

from . import budget_evidence
from .errors import GatewayError, LimitExceeded
from .settlement import BudgetUnavailable, release, settle

logger = logging.getLogger(__name__)

# Every store can keep this amount exactly.
_MOST = 2**53 - 1


def _amount(value: int) -> None:
    if type(value) is not int or value < 0:
        raise ValueError("Expected a nonnegative integer amount")


@dataclass(frozen=True, slots=True)
class Hold:
    attempt: str
    estimate: int
    # The estimate is a ceiling. A higher charge can't be true, so it waits for the operator.
    strict: bool = field(default=False, compare=False)

    def __post_init__(self) -> None:
        if type(self.attempt) is not str or not self.attempt.strip():
            raise ValueError("Expected a nonempty attempt ID")
        _amount(self.estimate)


class BudgetExceeded(Exception):
    """Insufficient available balance. No hold created."""


class BudgetConflict(Exception):
    """Attempt ID reused with different terms or conflicting final usage."""


@dataclass(frozen=True, slots=True)
class BudgetSnapshot:
    """One scope and period in caller units. Overages make remaining negative."""

    limit: int
    committed: int
    held: int
    remaining: int

    @classmethod
    def from_balance(cls, limit: int, remaining: int, held: int) -> "BudgetSnapshot":
        return cls(limit, limit - remaining - held, held, remaining)


class BudgetStore(Protocol):
    async def reserve(self, hold: Hold) -> bool:
        """Atomically check available funds and hold, or raise BudgetExceeded.

        True authorizes one send. Return False on identical replay even after
        settlement. Raise BudgetConflict if the estimate differs.
        """
        ...

    async def settle(self, hold: Hold, actual: int | None) -> None:
        """Atomically replace the hold with exact spend, including overages.

        None leaves the hold pending. Zero explicitly releases it. Ignore
        identical or unknown replays, reject conflicting amounts or terms
        with BudgetConflict and missing attempts with KeyError.
        """
        ...


class MemoryBudget:
    """Single-process reference. Retains attempt history for its lifetime."""

    def __init__(self, limit: int):
        _amount(limit)
        self._limit = limit
        self._available = limit
        self._entries: dict[str, tuple[int, int | None]] = {}
        self._lock = Lock()

    async def snapshot(self) -> BudgetSnapshot:
        """Read this store's balance and pending holds together."""
        with self._lock:
            held = sum(estimate for estimate, actual in self._entries.values() if actual is None)
            return BudgetSnapshot.from_balance(self._limit, self._available, held)

    @property
    def available(self) -> int:
        """Limit less pending holds and settled spend. May be negative."""
        with self._lock:
            return self._available

    async def reserve(self, hold: Hold) -> bool:
        with self._lock:
            entry = self._entries.get(hold.attempt)
            if entry is not None:
                if entry[0] != hold.estimate:
                    raise BudgetConflict
                return False
            if hold.estimate > self._available:
                raise BudgetExceeded
            self._entries[hold.attempt] = (hold.estimate, None)
            self._available -= hold.estimate
            return True

    async def settle(self, hold: Hold, actual: int | None) -> None:
        if actual is not None:
            _amount(actual)
        with self._lock:
            estimate, previous = self._entries[hold.attempt]
            if estimate != hold.estimate:
                raise BudgetConflict
            if actual is None or previous == actual:
                return
            if previous is not None:
                raise BudgetConflict
            self._entries[hold.attempt] = (estimate, actual)
            self._available += estimate - actual


Call = TypeVar("Call")
Outcome = TypeVar("Outcome")


@dataclass(slots=True)
class Settlement:
    """One logical charge, even when the store commits several budget scopes."""

    admissions: int = 0
    finishes: int = 0
    call: object | None = None
    outcome: object | None = None
    actual: int | None = None
    ambiguous: bool = False
    # Customer wire verification authorizes disclosure only, never native cache pricing.
    customer_responses_verified: bool = False


_current_settlement = ContextVar[Settlement | None]("budget_settlement", default=None)


def current_settlement() -> Settlement | None:
    return _current_settlement.get()


@contextmanager
def capture_settlement():
    receipt = Settlement()
    token = _current_settlement.set(receipt)
    try:
        yield receipt
    finally:
        _current_settlement.reset(token)


def _reported(outcome: object) -> str:
    usage = getattr(outcome, "usage", None) or {
        "prompt_tokens": getattr(outcome, "prompt_tokens", None), "total_tokens": getattr(outcome, "total_tokens", None),
    }
    # A number can have thousands of digits.
    counts = ((name, usage.get(name)) for name in ("prompt_tokens", "completion_tokens", "total_tokens"))
    return ", ".join(f"{name} {n if n < 2**64 else 'above 64 bits'}" for name, n in counts if type(n) is int)


def _claims_more(call: object, outcome: object) -> bool:
    """Whether a finished reply reported usage that the model can't have. Then measure() gave no amount."""
    final = not getattr(call, "stream", False) or getattr(outcome, "usage_final", False)
    return (
        final and bool(getattr(outcome, "usage", None)) and getattr(outcome, "state", None) == "complete"
        and not getattr(outcome, "usage_unverified", False)
        and not (getattr(call, "searches", 0) != 0 and getattr(outcome, "searches", None) is None)
    )


def budget_admit(
    store: BudgetStore,
    quote: Callable[[Call], Hold],
    measure: Callable[[Call, Outcome], int | None],
) -> Callable[[Call], Awaitable[Callable[[Outcome], Awaitable[None]]]]:
    """Build standalone admit or unit_admit with caller-defined accounting.

    Return None from measure whenever exact usage is unavailable. A failed
    measurement also leaves funds held for explicit reconciliation. If the store
    is unavailable, finish returns and the settlement continues (see settlement).
    """
    async def admit(call: Call) -> Callable[[Outcome], Awaitable[None]]:
        hold = quote(call)
        try:
            fresh = await store.reserve(hold)
        except BudgetExceeded:
            raise LimitExceeded("Gateway budget exceeded", code="insufficient_quota") from None
        except BudgetConflict:
            fresh = False
        except (BudgetUnavailable, asyncio.CancelledError):
            # The hold may exist, now or later, but this call is never sent.
            release(getattr(store, "exact", store), hold, BudgetExceeded)
            raise
        if not fresh:
            raise GatewayError(409, "Budget attempt already reserved")

        # Bind at admission. Cleanup can run in a different task or context.
        receipt = current_settlement()
        if receipt is not None:
            receipt.admissions += 1
            receipt.call = call

        async def finish(outcome: Outcome) -> None:
            if receipt is not None:
                receipt.finishes += 1
            actual = measure(call, outcome)
            if hold.strict and actual is not None and hold.estimate < actual <= _MOST:
                # A balance that looks fine while the bill grows helps nobody. The next call is refused.
                logger.error(
                    "Budget hold %s was %d, but the provider reported %s. It is charged as %d. Compare the invoice",
                    hold.attempt, hold.estimate, _reported(outcome), actual,
                )
            elif getattr(outcome, "implausible", False) and not (hold.strict and actual is not None) or (
                actual is not None and actual > _MOST
            ) or hold.strict and actual is None and _claims_more(call, outcome):
                actual = None
                logger.log(
                    logging.ERROR if hold.strict else logging.WARNING,
                    "Budget hold %s stays pending. The provider reported more usage than the request allows: %s",
                    hold.attempt, _reported(outcome),
                )
            if actual == 0 and getattr(outcome, "turned_away", False):
                evidence = budget_evidence.current()
                match = evidence.match(hold.attempt) if evidence is not None else None
                logger.warning(
                    "Budget hold %s is released. The provider was too busy and answered %s. Its request: %s",
                    hold.attempt, outcome.status, match[1] if match else "not named",
                )
            settled = await settle(lambda: store.settle(hold, actual), hold.attempt, actual)
            # A late settlement completes no receipt, so its reply carries no cost header.
            if settled and receipt is not None:
                receipt.actual = actual
                receipt.outcome = outcome

        return finish

    return admit


def scoped_budget_admit(
    stores: Mapping[str, BudgetStore],
    quote: Callable[[Call], Hold],
    measure: Callable[[Call, Outcome], int | None],
) -> Callable[[str, Call], Awaitable[Callable[[Outcome], Awaitable[None]]]]:
    """Bind standalone client_admit or client_unit_admit to operator-owned stores.

    Provide a distinct store per client and period. Attempt IDs must be unique
    across operations sharing a store. Settlement stays with the original store
    even if the mapping changes while a request is in flight.
    """
    async def admit(client_id: str, call: Call) -> Callable[[Outcome], Awaitable[None]]:
        store = stores.get(client_id)
        if store is None:
            raise GatewayError(403, "Gateway budget unavailable")
        return await budget_admit(store, quote, measure)(call)

    return admit
