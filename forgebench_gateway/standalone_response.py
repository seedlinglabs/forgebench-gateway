"""Turn a provider result into the client's HTTP response.

A buffered response is complete when its handler returns. A stream outlives the
handler, so its response takes over what the request still holds: the provider
iterator, the leased replica, the client's concurrency slot and the idempotency
claim. It frees them in that order, even if the client disconnects.
"""

import logging
from collections.abc import AsyncIterator, Awaitable, Callable
from inspect import isawaitable

import anyio
import httpx
from fastapi import Request
from fastapi.responses import JSONResponse, Response, StreamingResponse

from .gateway_core.budget import Settlement
from .gateway_core.deployment_pool import DeploymentLease
from .gateway_core.errors import GatewayError, LimitExceeded, UnusableReply, standalone_error
from .gateway_core.idempotency import Claim
from .gateway_core.results import (
    PATH_COUNT_TOKENS,
    PATH_MESSAGES,
    PATH_RESPONSES,
    PATH_RESPONSES_COMPACT,
    GatewayCompletion,
    GatewayStream,
    OwnedStream,
    PassthroughResult,
)
from .gateway_core.sqlite_idempotency import SQLiteClaim, StorageError
from .gateway_core.valkey_idempotency import ValkeyClaim
from .providers import customer_gateway, execution, unit_execution
from .providers.checked_chat_stream import CHAT_ENVELOPE
from .providers.streams import SseEvents
from .harness_wire import error_body_anthropic
from .sse_frame import SseFrame
from .standalone_attempt import ProviderAttempt
from .standalone_http import DIRECT_SEND, refusal_body
from .standalone_minute_limits import MinuteLimitExceeded

logger = logging.getLogger(f"{__package__}.standalone")

_EMBEDDINGS = "/v1/embeddings"
# Operations whose buffered responses can carry a cost header.
COST_PATHS = frozenset({execution.CHAT, PATH_MESSAGES, PATH_RESPONSES, PATH_RESPONSES_COMPACT, _EMBEDDINGS})
# Budget, rate and concurrency checks refuse with these: denied, exhausted or unavailable.
_LIMIT_STATUSES = frozenset({403, 429, 503})
_USAGE_FIELDS = frozenset((*CHAT_ENVELOPE, "usage", "choices"))


class CompletedRefusal(JSONResponse):
    """The upstream already answered. Do not dispatch again or store the answer."""

    def __init__(self, body: dict):
        super().__init__(body, status_code=502, headers={"x-should-retry": "false"})


class ToolRefusal(CompletedRefusal):
    def __init__(self, *, messages: bool = False):
        error = {"code": "tool_response_blocked", "message": "Tool response not permitted"}
        super().__init__({"type": "error", "error": {**error, "type": "api_error"}} if messages else {"error": error})


class ProviderStreamResponse(StreamingResponse):
    """The caller hands over the lease, slot and claim by assigning them before it returns."""

    lease: DeploymentLease | None = None
    release_slot: Callable[[], Awaitable[None]] | None = None
    claim: Claim | SQLiteClaim | ValkeyClaim | None = None
    checkpoint: Callable[[], Awaitable[None]] | None = None

    _direct_send = None

    async def stream_response(self, send):
        await send({"type": "http.response.start", "status": self.status_code, "headers": self.raw_headers})
        # The wrappers around send have now recorded the start. Bodies can skip them.
        send = self._direct_send or send
        async for chunk in self.body_iterator:
            await send({"type": "http.response.body", "body": chunk, "more_body": True})
        await send({"type": "http.response.body", "body": b"", "more_body": False})

    async def __call__(self, scope, receive, send):
        self._direct_send = scope.get(DIRECT_SEND)
        try:
            if self.checkpoint is not None:
                await self.checkpoint()
            await super().__call__(scope, receive, send)
        finally:
            # A disconnect may interrupt the downstream send while the provider
            # iterator is suspended at yield, before it can close its own pool slot.
            try:
                with anyio.CancelScope(shield=True):
                    await self.body_iterator.aclose()
            finally:
                try:
                    await release_request(self.lease, self.release_slot)
                finally:
                    # Even a disconnect at response.start can follow provider output.
                    if self.claim is not None:
                        await settle(self.claim.complete_stream())


def _usage_only(frame: SseFrame) -> bool:
    try:
        event = frame.event
    except RecursionError:
        return False
    return (
        event is not None and event.keys() <= _USAGE_FIELDS
        and event.get("choices") == [] and isinstance(event.get("usage"), dict)
    )


def _without_usage(chunk: bytes) -> bytes:
    # Chat adapters emit whole events, sometimes sharing a chunk with [DONE].
    if chunk.find(b'"usage"') < 0 and chunk.find(b"\\u") < 0:
        return chunk
    events = SseEvents()
    frames = events.feed(chunk)
    if (tail := events.finish()) is not None:
        frames.append(tail)
    return b"".join(frame.raw for frame in frames if not _usage_only(frame))


def hide_chat_usage(chunks: AsyncIterator[bytes]) -> AsyncIterator[bytes]:
    """Filter after billing and tool checks have seen the complete Chat reply."""
    if type(chunks) is execution._ObservedStream and chunks.visible is None:
        chunks.visible = _without_usage
        return chunks

    async def visible() -> AsyncIterator[bytes]:
        async for chunk in chunks:
            if chunk := _without_usage(chunk):
                yield chunk

    return OwnedStream(visible(), chunks)


def _json_reply(body: dict | None, status: int = 200) -> JSONResponse:
    try:
        return JSONResponse(body, status_code=status)
    except (TypeError, ValueError, RecursionError, OverflowError) as exc:
        if not 200 <= status < 300:
            raise
        # Some decoders accept non-finite numbers and lone surrogates.
        raise UnusableReply("Upstream response could not be encoded as JSON") from exc


def render(
    result: httpx.Response | GatewayCompletion | GatewayStream | PassthroughResult, attempt: ProviderAttempt,
) -> Response:
    """Build the client's response and record the attempt's latency if it succeeded."""
    if isinstance(result, httpx.Response):
        # Return audio bytes only. Upstream cookies, credentials, content
        # encoding and transfer headers must stay at the provider boundary.
        mime = result.headers.get("content-type", "").partition(";")[0].strip().lower()
        if not mime.startswith("audio/") and mime != "application/octet-stream":
            raise UnusableReply("Invalid audio response")
        response = Response(result.content, status_code=result.status_code, media_type=mime)
    elif isinstance(result, GatewayCompletion):
        response = _json_reply(result.body)
    elif isinstance(result, GatewayStream) or result.chunks is not None:
        response = ProviderStreamResponse(result.chunks, media_type="text/event-stream")
        evidence = attempt.evidence
        if evidence is not None and evidence.stream_checkpoint is not None:
            response.checkpoint = evidence.checkpoint_stream
        return response
    else:
        response = _json_reply(result.json_body, result.status_code)
    if 200 <= response.status_code < 300:
        attempt.observe()
    return response


def error_response(request: Request, exc: GatewayError, *, translated: bool = False) -> JSONResponse:
    if not exc.upstream and exc.status_code in _LIMIT_STATUSES:
        return limit_refusal(
            request, exc.status_code, exc.detail,
            code=exc.code if isinstance(exc, LimitExceeded) else None,
            retry_after=exc.retry_after if isinstance(exc, MinuteLimitExceeded) else None,
        )
    body, headers = standalone_error(exc)
    status = exc.status_code or 502
    if translated:
        body = refusal_body(request, status, "Upstream request failed" if exc.upstream else exc.detail)
    elif request.scope["route"].path in (PATH_MESSAGES, PATH_COUNT_TOKENS):
        plain = error_body_anthropic(status, None, exc.detail)
        body = {**plain, "error": {**plain["error"], **body["error"]}}
    return JSONResponse(body, status_code=status, headers=headers)


def limit_refusal(
    request: Request, status: int, message: str, *, code: str | None, retry_after: str | None,
) -> JSONResponse:
    """Refuse over one of the gateway's own limits. Both formats carry its code, if it has one."""
    body = refusal_body(request, status, message)
    if code is not None:
        body["error"]["code"] = code
    headers = {} if retry_after is None else {"Retry-After": retry_after}
    if code == "insufficient_quota":
        headers["x-should-retry"] = "false"  # The next call will not fit either. Clients would try ten times.
    return JSONResponse(body, status_code=status, headers=headers)


def response_cost(receipt: Settlement, path: str, units_per_usd: int) -> str | None:
    """Only a single completed policy settlement can authorize a cost header."""
    call, outcome, actual = receipt.call, receipt.outcome, receipt.actual
    if (
        path not in COST_PATHS or receipt.ambiguous or receipt.admissions != 1 or receipt.finishes != 1
        or type(actual) is not int or actual < 0
    ):
        return None
    if path == _EMBEDDINGS:
        if (
            not isinstance(call, unit_execution.UnitCall) or call.unit != "tokens"
            or not isinstance(outcome, unit_execution.UnitOutcome)
        ):
            return None
    else:
        if not isinstance(call, execution.Call) or call.stream or not isinstance(outcome, execution.Outcome):
            return None
        # An empty evidence map witnesses absent optional counters. None means
        # the native usage was missing, inconsistent or unsupported.
        if path == PATH_MESSAGES and not (
            call.provider in ("anthropic", customer_gateway.MESSAGES) and isinstance(outcome.usage, dict)
            and isinstance(outcome.messages_evidence, dict)
        ):
            return None
        if path in (PATH_RESPONSES, PATH_RESPONSES_COMPACT):
            if not isinstance(outcome.usage, dict):
                return None
            if call.provider == customer_gateway.RESPONSES:
                if not receipt.customer_responses_verified:
                    return None
            elif call.provider not in ("openai", "azure") or not isinstance(outcome.responses_evidence, dict):
                return None
    if (
        call.path != path or outcome.state != "complete" or outcome.usage_unverified
        or type(outcome.status) is not int or not 200 <= outcome.status < 300
    ):
        return None
    whole, fraction = divmod(actual, units_per_usd)
    if not fraction:
        return str(whole)
    places = len(str(units_per_usd)) - 1
    return f"{whole}.{fraction:0{places}d}".rstrip("0")


async def release_request(
    lease: DeploymentLease | None, release_slot: Callable[[], Awaitable[None]] | None,
) -> None:
    """Free the replica, then the client's slot, whichever of them the request still holds."""
    try:
        if lease is not None:
            lease.release()
    finally:
        if release_slot is not None:
            await release_slot()


async def settle(settlement: Awaitable[None] | None) -> None:
    if isawaitable(settlement):
        try:
            with anyio.CancelScope(shield=True):
                await settlement
        except StorageError:
            # Preserve the original answer or failure and keep the key blocked.
            logger.error("Replay settlement failed. Reconcile the active claim.")
