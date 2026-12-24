"""Validate provider responses before returning them to a Chat client."""

from __future__ import annotations

import asyncio
import logging
from collections.abc import AsyncIterator, Callable, Mapping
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


async def _replay(
    held: list[bytes], rest: AsyncIterator[bytes]
) -> AsyncIterator[bytes]:
    try:
        for chunk in held:
            yield chunk
        async for chunk in rest:
            yield chunk
    finally:
        await rest.aclose()


async def _watch(
    chunks: AsyncIterator[bytes],
    peek: response_contract.StreamPeek,
    model: object,
    outcome: str,
    record: Record,
) -> AsyncIterator[bytes]:
    """Relay ``chunks`` untouched while the parser keeps reading them, and count a contract
    violation the first time one appears. ``outcome`` is what that count is called: ``observed``
    in observe mode, ``mid_stream`` after enforce released the stream (the reply had already
    started, so nothing can be unsent)."""
    try:
        async for chunk in chunks:
            v = peek.feed(chunk)
            if v is not None:
                record(v.code, model, outcome)
                logger.warning(
                    "upstream stream broke the request contract model=%s code=%s outcome=%s: %s",
                    model,
                    v.code,
                    outcome,
                    v.detail,
                )
            yield chunk
    finally:
        await chunks.aclose()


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
        return _watch(chunks, peek, model, "observed", record)
    held: list[bytes] = []
    violation = None
    try:
        async for chunk in chunks:
            held.append(chunk)
            violation = peek.feed(chunk)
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
    return _watch(_replay(held, chunks), peek, model, "mid_stream", record)
