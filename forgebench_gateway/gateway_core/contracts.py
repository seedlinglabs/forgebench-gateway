"""Validate provider responses before returning them to a Chat client."""

from __future__ import annotations

import asyncio
import logging
from collections import deque
from collections.abc import AsyncIterator, Callable, Iterable, Mapping
from typing import Any

from .. import response_contract
from .errors import GatewayError

logger = logging.getLogger(__name__)
Record = Callable[[str, object, str], None]


def _ignore(code: str, model: object, outcome: str) -> None:
    """Default recorder for callers without metrics."""


class UpstreamContractViolation(GatewayError):
    """The provider replied with content the request did not permit.

    Keep the rejected reply's usage for settlement. This failure applies only
    to the request, so it must not put the provider into cooldown.
    """

    code = "upstream_contract_violation"
    request_scoped = True
    reply_rejected = True
    reason = "contract_violation"

    def __init__(
        self,
        violation: response_contract.Violation,
        *,
        headers: Mapping[str, str] | None = None,
    ) -> None:
        super().__init__(
            502,
            f"upstream reply broke the request contract ({violation.code}): {violation.detail}",
            headers=headers,
        )
        self.violation = violation
        self.usage = violation.usage
        self.reason = f"contract_{violation.code}"


def enforce_contract(
    payload: Mapping[str, Any],
    body: Any,
    mode: str,
    *,
    record: Record = _ignore,
    headers: Mapping[str, str] | None = None,
) -> None:
    """Reject violations in enforce mode and only record them in observe mode."""
    if mode == "off":
        return
    v = response_contract.completion_violation(payload, body)
    if v is None:
        return
    model = payload.get("model")
    record(v.code, model, "rejected" if mode == "enforce" else "observed")
    logger.warning(
        "upstream reply broke the request contract model=%s code=%s mode=%s",
        model,
        v.code,
        mode,
    )
    if mode == "enforce":
        raise UpstreamContractViolation(v, headers=headers)


class _Watch:
    """Relay ``chunks`` untouched while the parser keeps reading them, and count a contract
    violation the first time one appears. ``outcome`` is what that count is called: ``observed``
    in observe mode, ``mid_stream`` after enforce released the stream (the reply had already
    started, so nothing can be unsent). ``held`` chunks go first."""

    def __init__(
        self,
        chunks: AsyncIterator[bytes],
        peek: response_contract.StreamPeek,
        model: object,
        outcome: str,
        record: Record,
        held: Iterable[bytes] = (),
    ) -> None:
        self._chunks = chunks
        self._peek = peek
        self._model = model
        self._outcome = outcome
        self._record = record
        self._held = deque(held)
        self._closed = False

    def __aiter__(self) -> "_Watch":
        return self

    async def __anext__(self) -> bytes:
        if self._closed:
            raise StopAsyncIteration
        try:
            chunk = self._held.popleft() if self._held else await self._chunks.__anext__()
            v = self._peek.feed(chunk)
            if v is not None:
                self._record(v.code, self._model, self._outcome)
                logger.warning(
                    "upstream stream broke the request contract model=%s code=%s outcome=%s: %s",
                    self._model,
                    v.code,
                    self._outcome,
                    v.detail,
                )
            return chunk
        except BaseException:
            await self.aclose()
            raise

    async def aclose(self) -> None:
        if not self._closed:
            self._closed = True
            self._held.clear()
            await self._chunks.aclose()


async def _drain_usage(
    chunks: AsyncIterator[bytes], peek: response_contract.StreamPeek
) -> None:
    """After a violation, read a bounded amount more of the stream to learn what the rejected
    reply used (the usage block is the stream's last event). Best effort: never raises."""
    try:
        limit = peek.events + response_contract.DRAIN_MAX_EVENTS

        async def read() -> None:
            async for chunk in chunks:
                peek.feed(chunk)
                if peek.events >= limit or peek.usage is not None:
                    return

        await asyncio.wait_for(read(), timeout=5.0)
    except Exception:  # noqa: BLE001
        return  # Usage recovery is best effort. Preserve the original violation.


async def contract_stream(
    chunks: AsyncIterator[bytes],
    payload: Mapping[str, Any],
    mode: str,
    *,
    record: Record = _ignore,
) -> AsyncIterator[bytes]:
    """In enforce mode, check the first meaningful delta before releasing data.

    A caller can still switch providers until the first byte is sent. Once the
    stream starts, both observe and enforce modes only record violations.
    """
    model = payload.get("model")
    peek = response_contract.StreamPeek(payload)
    if mode == "observe":
        return _Watch(chunks, peek, model, "observed", record)
    held: list[bytes] = []
    violation = None
    try:
        async for chunk in chunks:
            held.append(chunk)
            violation = peek.feed(chunk)
            if violation is not None and peek.late:
                violation = None  # As if it had come in a later read. _Watch reports it.
                peek.report_again()
            if violation is not None or peek.released:
                break
    except BaseException:
        await chunks.aclose()
        raise
    if violation is not None:
        try:
            await _drain_usage(chunks, peek)
        finally:
            await chunks.aclose()
        violation = response_contract.Violation(
            violation.code, violation.detail, peek.usage or violation.usage
        )
        record(violation.code, model, "rejected")
        logger.warning(
            "upstream stream broke the request contract model=%s code=%s mode=enforce: %s",
            model,
            violation.code,
            violation.detail,
        )
        raise UpstreamContractViolation(violation)
    return _Watch(chunks, peek, model, "mid_stream", record, held)
