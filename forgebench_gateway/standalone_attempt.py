"""Carry one request through its provider sends.

A ProviderAttempt owns everything that can differ between sends: the leased
replica, its timeouts and first-data latency, and the single opt-in retry of an
unmetered 429. It also applies the client's timeout and retry headers, which can
only tighten the operator's settings. The caller owns request validation, response
caching and the client's concurrency slot.
"""

import re
from asyncio import get_running_loop
from collections.abc import Awaitable, Callable
from contextlib import AbstractContextManager
from dataclasses import dataclass, replace
from math import isfinite

import httpx
from starlette.datastructures import Headers

from .gateway_core.budget_evidence import Capture
from .gateway_core.deployment_pool import DeploymentLease, DeploymentRefusal, LatencyLease
from .gateway_core.errors import GatewayError, NativeHTTPError, retry_delay
from .gateway_core.results import GatewayStream, OwnedStream, PassthroughResult
from .providers import customer_gateway, native, transport
from .providers.deployment_config import DeploymentGroup


_TIMEOUT_SECONDS = re.compile(r"[ \t]*[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?[ \t]*")
_ZERO_RETRIES = re.compile(r"[ \t]*[+-]?0+[ \t]*")


@dataclass(frozen=True, slots=True)
class AttemptPolicy:
    """Operator settings shared by every request."""

    max_attempts: int
    stream_idle: float | None
    evidence_context: Callable[[], AbstractContextManager[Capture | None]]
    clock: Callable[[], float]  # Wall time, for Retry-After dates.


class ProviderAttempt:
    __slots__ = (
        "lease", "evidence", "_policy", "_target", "_single", "_retry", "_stream_idle",
        "_connect_shortened", "_elapsed", "_rejected", "_retry_sent",
    )

    def __init__(self, policy: AttemptPolicy, target: native.Target):
        self.lease: DeploymentLease | None = None
        self.evidence: Capture | None = None
        self._policy = policy
        self._target = target
        self._single = target.family == customer_gateway.MESSAGES
        self._retry = None
        self._stream_idle = policy.stream_idle
        self._connect_shortened = False
        self._elapsed = 0.0
        self._rejected: NativeHTTPError | None = None
        self._retry_sent: transport.DispatchTracker | None = None

    def select(self, group: DeploymentGroup, acquire: Callable[..., DeploymentLease], *, retryable: bool) -> None:
        """Lease the first replica, or raise DeploymentRefusal."""
        self.lease = acquire()
        self._target = group.targets[self.lease.index]
        if retryable and group.retry_on_429:
            self._retry = group.targets, acquire
        self._single = self._retry is not None or group.tag is not None or group.selector.single_attempt

    async def run(self, send: Callable[[native.Target], Awaitable], headers: Headers, *, stream: bool):
        """Send once, or twice if the first replica rejects the request without metering it.

        The client's headers can shorten the timeout or turn off every retry, including
        connection attempts. They never extend the timeout or add a retry.
        """
        if _retries_disabled(headers):
            self._single, self._retry = True, None
        self._cap_timeout(_requested_timeout(headers, stream), stream)
        if self._retry is None:
            return await self._send(send)
        targets, acquire = self._retry
        loop = get_running_loop()
        deadline = loop.time() + self._target.timeout
        try:
            return await self._send(send)
        except NativeHTTPError as exc:
            remaining = deadline - loop.time()
            # Every replica of such a pool is the same provider.
            if not exc.unmetered_429 or exc.refuses_retry or remaining <= 0:
                raise
            # Leave the first replica only once another is leased. The client's slot never moves.
            try:
                other = acquire(exclude=self.lease.index)
            except DeploymentRefusal:
                raise exc from None
            self._cool(exc)
            self._rejected, self.lease = exc, other
        self._target = targets[other.index]
        self._cap_timeout(remaining, stream)
        # Each send is admitted separately, so one budget hold never covers two. Track this one
        # apart, since the first already marked the caller's idempotency tracker.
        with transport.track_dispatch() as self._retry_sent:
            return await self._send(send)

    async def _send(self, send):
        with (
            transport.native_attempts(
                1 if self._single else self._policy.max_attempts,
                stream_idle=self._stream_idle, allow_response_retries=not self._single,
            ),
            self._policy.evidence_context() as self.evidence,
        ):
            if not isinstance(self.lease, LatencyLease):
                return await send(self._target)
            started = self.lease.clock()
            result = await send(self._target)
            self._elapsed = self.lease.clock() - started
            # Measure the provider before a translator or a tool check can hold its first chunk.
            if isinstance(result, GatewayStream) or (
                isinstance(result, PassthroughResult) and result.chunks is not None and 200 <= result.status_code < 300
            ):
                chunks = result.chunks
                result.chunks = OwnedStream(timed_chunks(chunks, self.lease, self._elapsed), chunks)
            return result

    def _cap_timeout(self, timeout: float | None, stream: bool) -> None:
        target, idle = self._target, self._policy.stream_idle
        self._connect_shortened = False
        if timeout is not None and timeout < target.timeout:
            if stream and idle is None:
                idle = target.timeout  # Preserve the default provider read window.
            self._connect_shortened = timeout < min(target.timeout, transport.CONNECT_TIMEOUT_S)
            self._target = replace(target, timeout=timeout)
        self._stream_idle = idle

    def observe(self) -> None:
        """Record the latency of a complete response."""
        if isinstance(self.lease, LatencyLease):
            self.lease.observe(self._elapsed)

    def fail(self, exc: GatewayError) -> GatewayError:
        """Cool the replica if it caused this failure. Return the error to report."""
        # A local allowance, budget refusal or downstream cancellation never affects later picks.
        if self.lease is not None and _deployment_failed(exc, connect_shortened=self._connect_shortened):
            self._cool(exc)
        if self._rejected is not None and not self._retry_sent.started:
            return self._rejected  # The retry never reached a provider, e.g. a spent client limit.
        return exc

    def _cool(self, exc: GatewayError) -> None:
        self.lease.release(failed=True, retry_after=retry_delay(exc.retry_after, now=self._policy.clock()))
        self.lease = None

    def detach(self) -> DeploymentLease | None:
        """End the attempt. The caller must release the returned lease."""
        self._rejected = None  # Its traceback refers back to this attempt.
        lease, self.lease = self.lease, None
        return lease


async def timed_chunks(chunks, lease: LatencyLease, elapsed: float):
    # Time only provider reads. ASGI response.start and sends (including
    # empty chunks) may block arbitrarily on the downstream connection.
    while True:
        start = lease.clock()
        chunk = await anext(chunks, None)
        if chunk is None:
            return
        elapsed += lease.clock() - start
        if chunk:
            lease.observe(elapsed)
            yield chunk
            break
        yield chunk
    async for chunk in chunks:
        yield chunk


def _requested_timeout(headers: Headers, stream: bool) -> float | None:
    """A stream uses the general timeout if its own is missing or invalid."""
    timeout = _timeout_header(headers, "x-litellm-stream-timeout") if stream else None
    return _timeout_header(headers, "x-litellm-timeout") if timeout is None else timeout


def _timeout_header(headers: Headers, name: str) -> float | None:
    values = headers.getlist(name)
    if len(values) != 1 or not _TIMEOUT_SECONDS.fullmatch(values[0]):
        return None
    try:
        seconds = float(values[0])
    except (OverflowError, ValueError):
        return None
    return seconds if isfinite(seconds) and seconds > 0 else None


def _retries_disabled(headers: Headers) -> bool:
    """Only zero has an effect. Other values leave the operator's retry policy in place."""
    values = headers.getlist("x-litellm-num-retries")
    return len(values) == 1 and _ZERO_RETRIES.fullmatch(values[0]) is not None


def _deployment_failed(exc: GatewayError, *, connect_shortened: bool) -> bool:
    if exc.upstream:
        return exc.status_code == 429 or 500 <= (exc.status_code or 0) < 600
    if isinstance(exc.__cause__, httpx.ConnectTimeout):
        return not connect_shortened
    return isinstance(exc.__cause__, httpx.ConnectError)
