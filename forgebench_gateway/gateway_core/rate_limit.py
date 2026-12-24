"""Process-local rolling limits on admitted requests and estimated tokens."""

from bisect import bisect_left
from collections.abc import Callable, Collection
from contextlib import AbstractAsyncContextManager, ExitStack, contextmanager
from math import ceil
from threading import Lock
from time import monotonic
from typing import NamedTuple, Protocol, TypeVar


class Admission(NamedTuple):
    accepted: bool
    retry_after: int | None = None


class MinuteUsage(NamedTuple):
    """One applicable window after expiry, before the proposed charge."""

    rpm: int | None
    tpm: int | None
    requests: int
    tokens: int


def validate_model_scopes(
    scopes: Collection[tuple[str, str]], owners: Collection[str], kind: str,
) -> None:
    """Each per-alias rule refines an existing aggregate window."""
    for key in scopes:
        if (
            not isinstance(key, tuple) or len(key) != 2
            or not all(isinstance(part, str) and part.strip() for part in key)
            or key[0] not in owners
        ):
            raise ValueError(f"Expected (configured {kind} ID, model alias)")


_Receipt = TypeVar("_Receipt")


class SharedMinuteStore(Protocol[_Receipt]):
    def reserve(
        self,
        client: str,
        model: str,
        tokens: int,
        *,
        pending: bool = False,
        usage: list[MinuteUsage] | None = None,
    ) -> AbstractAsyncContextManager[tuple[Admission, _Receipt | None]]:
        """Admit all windows atomically and append their pre-charge usage.

        Yield a receipt for an admitted charge. A denial or an unmetered
        client has no receipt. Pending charges count immediately and commit
        to the store's window on normal exit.
        Roll back on error or cancellation.
        """
        ...

    async def settle(self, key: _Receipt, actual: int) -> None:
        """Replace the estimate for a live reservation without extending expiry."""
        ...


class MinuteLimiter:
    def __init__(
        self,
        *,
        rpm: int | None = None,
        tpm: int | None = None,
        clock: Callable[[], float] = monotonic,
    ):
        for name, limit in (("rpm", rpm), ("tpm", tpm)):
            if limit is not None and (type(limit) is not int or limit <= 0):
                raise ValueError(f"{name} must be a positive integer")
        self._rpm = rpm
        self._tpm = tpm
        self._clock = clock
        self._lock = Lock()
        # (cumulative committed tokens, deadline), ordered even for zero charges.
        self._entries: list[tuple[int, float]] = []
        self._head = 0
        self._expired_tokens = 0
        self._tokens = 0
        self._pending = 0

    @property
    def bounds(self) -> tuple[int | None, int | None]:
        return self._rpm, self._tpm

    def try_admit(self, tokens: int) -> bool:
        """Charge both limits atomically. Rejections consume neither allowance."""
        return self.admit(tokens).accepted

    def admit(self, tokens: int, *, usage: list[MinuteUsage] | None = None) -> Admission:
        return self._charge(tokens, pending=False, usage=usage)

    def _tracks(self, tokens: int) -> bool:
        return self._rpm is not None or (self._tpm is not None and tokens > 0)

    def _commit(self, now: float, tokens: int) -> None:
        previous = self._entries[-1][0] if self._entries else 0
        self._entries.append((previous + tokens, now + 60))

    def _expire(self, now: float) -> None:
        while self._head < len(self._entries) and self._entries[self._head][1] <= now:
            total = self._entries[self._head][0]
            self._tokens -= total - self._expired_tokens
            self._expired_tokens = total
            self._head += 1

        # Amortize prefix deletion. Keep the cumulative offset until empty.
        if self._head and self._head * 2 >= len(self._entries):
            del self._entries[:self._head]
            self._head = 0
            if not self._entries:
                self._expired_tokens = 0

    def _charge(self, tokens: int, *, pending: bool, usage: list[MinuteUsage] | None) -> Admission:
        if type(tokens) is not int or tokens < 0:
            raise ValueError("Expected a nonnegative integer token estimate")
        with self._lock:
            now = self._clock()
            decision = self._check(now, tokens, usage)
            if decision.accepted:
                self._record(now, tokens, pending)
            return decision

    def _check(self, now: float, tokens: int, usage: list[MinuteUsage] | None) -> Admission:
        self._expire(now)
        active = len(self._entries) - self._head + self._pending
        if usage is not None:
            usage.append(MinuteUsage(self._rpm, self._tpm, active, self._tokens))
        full = self._rpm is not None and active >= self._rpm
        excess = self._tokens + tokens - self._tpm if self._tpm is not None else 0
        if full or excess > 0:
            # One expiry frees an RPM slot. TPM may need several.
            # Pending charges have no deadline until they commit.
            if self._tpm is not None and tokens > self._tpm:
                return Admission(False)
            index = self._head
            if excess > 0:
                # A one-item tuple sorts before every equal-total entry.
                target = self._expired_tokens + excess
                index = bisect_left(self._entries, (target,), lo=self._head)
            if index == len(self._entries):
                return Admission(False)
            return Admission(False, ceil(self._entries[index][1] - now))
        return Admission(True)

    def _record(self, now: float, tokens: int, pending: bool) -> None:
        if self._tracks(tokens):
            if pending:
                self._pending += 1
            else:
                self._commit(now, tokens)
            self._tokens += tokens

    def provisional_pair(self, other: "MinuteLimiter", tokens: int):
        return self.provisional_group(tokens, other)

    @contextmanager
    def provisional_group(self, tokens: int, *others: "MinuteLimiter", usage: list[MinuteUsage] | None = None):
        """Reserve all applicable windows together. Never lock across a hook."""
        windows = sorted((self, *others), key=id)
        if len(set(map(id, windows))) != len(windows):
            raise ValueError("Expected distinct limiters")
        if type(tokens) is not int or tokens < 0:
            raise ValueError("Expected a nonnegative integer token estimate")
        with ExitStack() as locks:
            for limit in windows:
                locks.enter_context(limit._lock)
            times = [limit._clock() for limit in windows]
            checks = [limit._check(now, tokens, usage) for limit, now in zip(windows, times)]
            waits = [check.retry_after for check in checks if not check.accepted]
            if not waits:
                for limit, now in zip(windows, times):
                    limit._record(now, tokens, True)
        if waits:
            yield Admission(False, None if None in waits else max(waits))
            return
        commit = False
        try:
            yield Admission(True)
            commit = True
        finally:
            with ExitStack() as locks:
                for limit in windows:
                    locks.enter_context(limit._lock)
                for limit in windows:
                    if limit._tracks(tokens):
                        limit._pending -= 1
                        if commit:
                            limit._commit(limit._clock(), tokens)
                        else:
                            limit._tokens -= tokens

    @contextmanager
    def provisional(self, tokens: int):
        with self.provisional_admission(tokens) as decision:
            yield decision.accepted

    @contextmanager
    def provisional_admission(self, tokens: int, *, usage: list[MinuteUsage] | None = None):
        """Reserve capacity until admission completes, without holding the lock.

        A successful admission starts its minute at commit. Pending requests
        cannot expire mid-admission, even if the budget store stalls.
        """
        decision = self._charge(tokens, pending=True, usage=usage)
        if not decision.accepted or not self._tracks(tokens):
            yield decision
            return
        try:
            yield decision
        except BaseException:
            with self._lock:
                self._pending -= 1
                self._tokens -= tokens
            raise
        else:
            with self._lock:
                self._pending -= 1
                self._commit(self._clock(), tokens)


async def keep_estimate(outcome: object) -> None:
    """Admission-only policy. Executors can skip decoding usage for this callback."""
