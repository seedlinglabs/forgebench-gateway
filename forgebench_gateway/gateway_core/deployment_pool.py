"""Process-local selection among replicas of one provider and model."""

import re
from collections import deque
from collections.abc import Callable, Sequence
from math import ceil, inf, isfinite
from random import randrange
from threading import Lock
from time import monotonic
from typing import NoReturn

_MAX_COOLDOWN = 3600
_MAX_ALLOWED_FAILS = 100
_FAILURE_WINDOW_SECONDS = 60
_LATENCY_ALPHA = 0.25
_PROBE_INTERVAL_PER_REPLICA = 8


def validate_routing_tag(value: object) -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]{0,63}", value):
        raise ValueError("Expected a routing_tag of 1 to 64 ASCII identifier characters")
    return value


def validate_allowed_fails(value: object, cooldown_seconds: int) -> None:
    if type(value) is not int or not 0 <= value <= _MAX_ALLOWED_FAILS:
        raise ValueError(f"allowed_fails must be an integer from 0 to {_MAX_ALLOWED_FAILS}")
    if cooldown_seconds <= 0:
        raise ValueError("allowed_fails requires positive cooldown_seconds")


def validate_usage_based(weights: Sequence[int | None], rpm: Sequence[int | None] | None) -> None:
    """RPM defines the utilization denominator. TPM only affects eligibility."""
    if rpm is None or None in rpm:
        raise ValueError("usage_based requires a positive rpm on every deployment")
    if any(weight != 1 for weight in weights):
        raise ValueError("For usage_based, omit weight or set it to 1")


class DeploymentRefusal(Exception):
    """No replica can take this request. The attributes define the client's error."""

    code: str
    status_code: int
    retry_after: int | None = None


class AllDeploymentsCooling(DeploymentRefusal):
    code = "deployments_cooling"
    status_code = 503

    def __init__(self, retry_after: int) -> None:
        super().__init__("All deployments are cooling down")
        self.retry_after = retry_after


class AllDeploymentsBusy(DeploymentRefusal):
    """Every deployment outside cooldown is at its concurrency limit."""

    code = "deployments_busy"
    status_code = 429


class AllDeploymentsRateLimited(DeploymentRefusal):
    """Every free deployment outside cooldown has spent its minute allowance."""

    code = "deployments_rate_limited"
    status_code = 429

    def __init__(self, retry_after: int) -> None:
        super().__init__("Model request rate limit reached")
        self.retry_after = retry_after


class DeploymentRequestTooLarge(DeploymentRefusal):
    """No replica could fit this estimate even with an empty window."""

    code = "deployment_request_too_large"
    status_code = 400


class DeploymentInputTooLarge(DeploymentRequestTooLarge):
    """The estimated input alone exceeds every replica's max_input_tokens."""

    code = "deployment_input_too_large"


class _TokenWindow:
    """Accessed only while the pool lock is held."""

    def __init__(self, limit: int) -> None:
        self.limit = limit
        self.used = 0
        self.charges: deque[tuple[float, int]] = deque()

    def fits(self, now: float, tokens: int) -> bool:
        while self.charges and self.charges[0][0] <= now:
            self.used -= self.charges.popleft()[1]
        return self.used + tokens <= self.limit

    def charge(self, now: float, tokens: int) -> None:
        self.charges.append((now + 60, tokens))
        self.used += tokens

    def ready_at(self, now: float, tokens: int) -> float:
        # Only scan on denial. One expiry may free too few tokens.
        excess = self.used + tokens - self.limit
        if excess <= 0:
            return now
        for deadline, amount in self.charges:
            excess -= amount
            if excess <= 0:
                return deadline
        raise AssertionError("Request exceeds deployment TPM")


class DeploymentLease:
    """Release in a finally block, including on cancellation or stream close."""

    __slots__ = ("_pool", "_index", "_released")

    def __init__(self, pool: "DeploymentPool", index: int) -> None:
        self._pool = pool
        self._index = index
        self._released = False

    @property
    def index(self) -> int:
        return self._index

    def release(self, *, failed: bool = False, retry_after: int | None = None) -> None:
        """Only the first release counts, even if several cleanup paths race."""
        pool = self._pool
        with pool._lock:
            if self._released:
                return
            self._released = True
            i = self._index
            pool._busy[i] -= 1
            if failed is True and pool._cooldown:
                delay = pool._cooldown
                has_retry_after = type(retry_after) is int and retry_after >= 0
                if has_retry_after:
                    delay = min(_MAX_COOLDOWN, max(delay, retry_after))
                now = pool._clock()
                if pool._failures is not None:
                    expires = pool._failures[i]
                    while expires and expires[0] <= now:
                        expires.popleft()
                    exceeded = len(expires) == expires.maxlen
                    expires.append(now + _FAILURE_WINDOW_SECONDS)
                    if not exceeded and not has_retry_after:
                        return
                # A slower completion cannot shorten another request's penalty.
                pool._until[i] = max(pool._until[i], now + delay)


class LatencyLease(DeploymentLease):
    """Record first data separately from releasing the concurrency slot."""

    __slots__ = ("clock", "_observed")

    def __init__(self, pool: "DeploymentPool", index: int) -> None:
        super().__init__(pool, index)
        self.clock = pool._clock
        self._observed = False

    def observe(self, seconds: float) -> None:
        if not isfinite(seconds) or seconds < 0:
            return
        pool = self._pool
        with pool._lock:
            if self._released or self._observed:
                return
            self._observed = True
            previous = pool._latency[self.index]
            pool._latency[self.index] = (
                seconds if previous is None else previous + _LATENCY_ALPHA * (seconds - previous)
            )


class DeploymentPool:
    """Select once per acquisition. No lock is held during the caller's send."""

    def __init__(
        self,
        weights: tuple[int | None, ...],
        *,
        strategy: str,
        cooldown_seconds: int = 0,
        allowed_fails: int | None = None,
        max_parallel_requests: tuple[int | None, ...] | None = None,
        rpm: tuple[int | None, ...] | None = None,
        tpm: tuple[int | None, ...] | None = None,
        order: tuple[int | None, ...] | None = None,
        max_input_tokens: tuple[int | None, ...] | None = None,
        clock: Callable[[], float] = monotonic,
        allow_singleton: bool = False,
    ) -> None:
        # A partition of a valid multi-replica route can have just one member.
        minimum = 1 if allow_singleton else 2
        if type(weights) is not tuple or not minimum <= len(weights) <= 32:
            raise ValueError(f"Expected a tuple of {minimum} to 32 deployment weights")
        if any(
            type(w) is not int or not 1 <= w <= 1000
            for w in weights if w is not None or strategy != "simple_shuffle"
        ):
            raise ValueError("Deployment weights must be integers from 1 to 1000")
        if type(strategy) is not str or strategy not in DEPLOYMENT_STRATEGIES:
            raise ValueError(f"Expected one of {', '.join(DEPLOYMENT_STRATEGIES)}")
        if type(cooldown_seconds) is not int or not 0 <= cooldown_seconds <= _MAX_COOLDOWN:
            raise ValueError("cooldown_seconds must be an integer from 0 to 3600")
        if allowed_fails is not None:
            validate_allowed_fails(allowed_fails, cooldown_seconds)
        for field, values in (
            ("max_parallel_requests", max_parallel_requests), ("rpm", rpm), ("tpm", tpm),
            ("max_input_tokens", max_input_tokens),
        ):
            if values is not None and (
                type(values) is not tuple
                or len(values) != len(weights)
                or any(v is not None and (type(v) is not int or v < 1) for v in values)
            ):
                raise ValueError(f"Expected one positive {field} integer or None per deployment")
        if order is not None and (
            type(order) is not tuple
            or len(order) != len(weights)
            or any(value is not None and type(value) is not int for value in order)
        ):
            raise ValueError("Expected one order integer or None per deployment")

        if strategy == "usage_based":
            validate_usage_based(weights, rpm)

        self._weights = tuple(1 if weight is None else weight for weight in weights)
        self._order_groups: tuple[list[tuple[int, int]], ...] = ()
        if order is not None:
            groups: dict[int, list[tuple[int, int]]] = {}
            unordered = []
            for i, value in enumerate(order):
                candidate = (i, self._weights[i])
                if value is None:
                    unordered.append(candidate)
                else:
                    groups.setdefault(value, []).append(candidate)
            if groups:
                self._order_groups = tuple(groups[value] for value in sorted(groups))
                if unordered:
                    self._order_groups += (unordered,)
        self._limits = max_parallel_requests or (None,) * len(weights)
        # Each capped replica retains at most its limit in expiration times.
        self._rpm: dict[int, tuple[int, deque[float]]] = {
            i: (limit, deque()) for i, limit in enumerate(rpm or ()) if limit is not None
        }
        self._tpm = {
            i: _TokenWindow(limit) for i, limit in enumerate(tpm or ()) if limit is not None
        }
        # A fixed per-request ceiling, unlike the windows above. Nothing is charged.
        self._max_input = max_input_tokens if any(max_input_tokens or ()) else None
        # Resolve the unbound selector once, outside the acquisition lock.
        self._select = _SELECTORS[strategy]
        self._lease_type = LatencyLease if strategy == "latency_based" else DeploymentLease
        self.single_attempt = (
            allowed_fails is not None or strategy in ("latency_based", "simple_shuffle")
            or self.rpm_limited or self.tpm_limited or self.has_order
        )
        if strategy == "simple_shuffle":
            missing = (None,) * len(weights)
            self._shuffle_weights = (
                tuple(weight or 0 for weight in weights),
                tuple(limit or 0 for limit in rpm or missing),
                tuple(limit or 0 for limit in tpm or missing),
                (1,) * len(weights),
            )
        self._cooldown = cooldown_seconds
        # The newest N failures suffice to decide whether the next one exceeds N.
        self._failures: tuple[deque[float], ...] | None = (
            None if allowed_fails is None else tuple(deque(maxlen=allowed_fails) for _ in weights)
        )
        self._clock = clock
        self._lock = Lock()
        self._until = [-inf] * len(weights)
        self._busy = [0] * len(weights)
        self._credit = [0] * len(weights)
        self._last_pick = [0] * len(weights)
        self._sequence = 0
        if strategy == "latency_based":
            self._latency: list[float | None] = [None] * len(weights)

    @property
    def rpm_limited(self) -> bool:
        return bool(self._rpm)

    @property
    def tpm_limited(self) -> bool:
        return bool(self._tpm)

    @property
    def input_limited(self) -> bool:
        return self._max_input is not None

    @property
    def has_order(self) -> bool:
        return bool(self._order_groups)

    def all_cooling(self) -> bool:
        """Report passive cooldown without running selection or updating state."""
        if not self._cooldown:
            return False
        with self._lock:
            return min(self._until) > self._clock()

    def acquire(
        self, tokens: int | None = None, *, input_tokens: int | None = None, exclude: int | None = None,
    ) -> DeploymentLease:
        """Select and charge one replica. ``exclude`` hides the one a retry just left."""
        if tokens is None and not self._tpm:
            tokens = 0
        elif type(tokens) is not int or tokens < 1:
            raise ValueError("Expected a positive integer token estimate")
        groups = self._order_groups
        if self._max_input is not None and (type(input_tokens) is not int or input_tokens < 0):
            raise ValueError("Expected a nonnegative integer input token estimate")
        if self._max_input is not None or exclude is not None:
            # Hide unusable replicas, so no strategy can pick or credit them.
            groups = tuple(
                [
                    candidate for candidate in group
                    if candidate[0] != exclude and self._fits_input(candidate[0], input_tokens)
                ]
                for group in groups or (list(enumerate(self._weights)),)
            )
        with self._lock:
            now = self._clock() if self._cooldown or self._rpm or self._tpm else 0
            index = self._select_ordered(now, tokens, groups) if groups else self._select(self, now, tokens)
            if index is None:
                self._refuse(now, tokens, input_tokens)
            lease = self._lease_type(self, index)
            # Charge selection once, even if the caller never sends or cancels.
            if index in self._rpm:
                _, expires = self._rpm[index]
                expires.append(now + 60)
            if index in self._tpm:
                self._tpm[index].charge(now, tokens)
            self._busy[index] += 1
            return lease

    def _fits_input(self, i: int, input_tokens: int | None) -> bool:
        limit = None if self._max_input is None else self._max_input[i]
        return limit is None or (input_tokens is not None and input_tokens <= limit)

    def _refuse(self, now: float, tokens: int, input_tokens: int | None) -> NoReturn:
        # Only replicas that could ever fit the request affect the refusal.
        earliest = retry = inf
        input_fits = False
        for i, until in enumerate(self._until):
            if not self._fits_input(i, input_tokens):
                continue
            input_fits = True
            window = self._tpm.get(i)
            if window is not None and tokens > window.limit:
                continue
            earliest = min(earliest, until)
            if not self._free(i, now):
                continue
            # Selection has already expired both windows for every free replica.
            ready = window.ready_at(now, tokens) if window is not None else now
            if i in self._rpm:
                limit, expires = self._rpm[i]
                if len(expires) >= limit:
                    ready = max(ready, expires[0])
            retry = min(retry, ready)
        if not input_fits:
            raise DeploymentInputTooLarge("Estimated input tokens exceed every deployment's max_input_tokens")
        if earliest == inf:
            scope = "every deployment's TPM limit"
            if self._max_input is not None:
                scope = "the TPM limit of every deployment that fits the input"
            raise DeploymentRequestTooLarge(f"Estimated tokens exceed {scope}")
        if earliest > now:
            raise AllDeploymentsCooling(ceil(earliest - now))
        if retry < inf:
            raise AllDeploymentsRateLimited(ceil(retry - now))
        raise AllDeploymentsBusy("Model is busy")

    def _free(self, i: int, now: float) -> bool:
        limit = self._limits[i]
        return self._until[i] <= now and (limit is None or self._busy[i] < limit)

    def _eligible(self, i: int, now: float, tokens: int) -> bool:
        if not self._free(i, now):
            return False
        fits = i not in self._tpm or self._tpm[i].fits(now, tokens)
        if i not in self._rpm:
            return fits
        limit, expires = self._rpm[i]
        while expires and expires[0] <= now:
            expires.popleft()
        return fits and len(expires) < limit

    def _select_ordered(self, now: float, tokens: int, groups: tuple[list[tuple[int, int]], ...]) -> int | None:
        # Each group retains configuration order for strategy tie breaks.
        for group in groups:
            # The selector advances its counters only for an eligible pick.
            selected = self._select(self, now, tokens, group)
            if selected is not None:
                return selected
        return None

    def _round_robin(self, now: float, tokens: int, group: list[tuple[int, int]] | None = None) -> int | None:
        # Smooth weighted round robin. Only eligible replicas accrue credit.
        best = None
        total = 0
        for i, weight in enumerate(self._weights) if group is None else group:
            if not self._eligible(i, now, tokens):
                continue
            total += weight
            self._credit[i] += weight
            if best is None or self._credit[i] > self._credit[best]:
                best = i
        if best is not None:
            self._credit[best] -= total
        return best

    def _least_busy(self, now: float, tokens: int, group: list[tuple[int, int]] | None = None) -> int | None:
        best = None
        for i, weight in enumerate(self._weights) if group is None else group:
            if not self._eligible(i, now, tokens):
                continue
            if best is None:
                best = i
                continue
            # Compare in-flight/weight exactly, preferring the oldest pick on ties.
            delta = self._busy[i] * self._weights[best] - self._busy[best] * weight
            if delta < 0 or (delta == 0 and self._last_pick[i] < self._last_pick[best]):
                best = i
        if best is not None:
            self._sequence += 1
            self._last_pick[best] = self._sequence
        return best

    def _latency_based(self, now: float, tokens: int, group: list[tuple[int, int]] | None = None) -> int | None:
        # Try each idle cold replica once. Retry unsampled failures on the
        # same bounded schedule as slow replicas when a measured one is usable.
        interval = _PROBE_INTERVAL_PER_REPLICA * len(self._weights if group is None else group)
        best = best_rank = None
        for i, weight in enumerate(self._weights) if group is None else group:
            if not self._eligible(i, now, tokens):
                continue
            latency, busy, last = self._latency[i], self._busy[i], self._last_pick[i]
            if latency is None and busy:
                # Only duplicate a pending probe if there is no alternative.
                rank = (3, busy / weight, last)
            elif not last or self._sequence - last >= interval:
                rank = (0, 0.0, last)
            elif latency is None:
                rank = (2, 0.0, last)
            else:
                # Floor zero-duration observations at one microsecond so
                # both load and weight still matter on coarse clocks.
                rank = (1, max(latency, 1e-6) * (busy + 1) / weight, last)
            if best_rank is None or rank < best_rank:
                best, best_rank = i, rank
        if best is not None:
            self._sequence += 1
            self._last_pick[best] = self._sequence
        return best

    def _usage_based(self, now: float, tokens: int, group: list[tuple[int, int]] | None = None) -> int | None:
        # Compare selections in (now - 60, now] / RPM before charging this pick.
        # Ties go to the least recently selected, then the first configured.
        best = None
        rates = self._rpm.items() if group is None else ((i, self._rpm[i]) for i, _ in group)
        for i, (limit, expires) in rates:
            if not self._eligible(i, now, tokens):
                continue
            if best is None:
                best = i
                continue
            best_limit, best_expires = self._rpm[best]
            delta = len(expires) * best_limit - len(best_expires) * limit
            if delta < 0 or (delta == 0 and self._last_pick[i] < self._last_pick[best]):
                best = i
        if best is not None:
            self._sequence += 1
            self._last_pick[best] = self._sequence
        return best

    def _simple_shuffle(self, now: float, tokens: int, group: list[tuple[int, int]] | None = None) -> int | None:
        eligible = [
            i for i, _ in (enumerate(self._weights) if group is None else group)
            if self._eligible(i, now, tokens)
        ]
        if not eligible:
            return None

        for weights in self._shuffle_weights:
            total = sum(weights[i] for i in eligible)
            if total:
                break
        ticket = randrange(total)
        for i in eligible:
            ticket -= weights[i]
            if ticket < 0:
                return i
        raise AssertionError("An eligible deployment must have a shuffle weight")


_SELECTORS = {
    "round_robin": DeploymentPool._round_robin,
    "least_busy": DeploymentPool._least_busy,
    "latency_based": DeploymentPool._latency_based,
    "usage_based": DeploymentPool._usage_based,
    "simple_shuffle": DeploymentPool._simple_shuffle,
}
DEPLOYMENT_STRATEGIES = tuple(_SELECTORS)
