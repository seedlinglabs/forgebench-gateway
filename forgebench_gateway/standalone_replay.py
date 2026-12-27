"""Send a request with an Idempotency-Key at most once, or replay its stored answer.

The caller has already authorized the request and chosen the fingerprint that
identifies it. A key is claimed before anything is sent. How the send ends decides
whether a repeat replays the answer, is refused or may send again.
"""

import json
from collections.abc import Awaitable, Callable
from inspect import isawaitable

from fastapi import HTTPException
from fastapi.responses import JSONResponse, Response

from .gateway_core.client_keys import ClientAccess
from .gateway_core.idempotency import Claim, Conflict, LocalIdempotencyStore, Replay
from .gateway_core.sqlite_idempotency import SQLiteClaim, SQLiteIdempotencyStore, StorageError
from .gateway_core.tool_permissions import check_response_tools
from .gateway_core.valkey_idempotency import ValkeyClaim, ValkeyIdempotencyStore
from .providers import checked_chat_stream, checked_messages, transport
from .providers.request_json import strict_json
from .standalone_response import CompletedRefusal, ProviderStreamResponse, ToolRefusal, settle


async def replay_or_send(
    store: LocalIdempotencyStore | SQLiteIdempotencyStore | ValkeyIdempotencyStore,
    access: ClientAccess | None, keys: list[str], fingerprint: list,
    send: Callable[[], Awaitable[Response]], *, recheck_tools: frozenset[str] | None, messages: bool = False,
    family: str | None = None,
) -> Response:
    """Pass recheck_tools if a stored reply may predate the current tool policy.

    Set messages if the stored reply is a native Messages one instead of Chat.
    Pass the family of the alias's target, which decides how a Chat reply is checked.
    """
    try:
        canonical = json.dumps(fingerprint, allow_nan=False, sort_keys=True, separators=(",", ":"))
    except (ValueError, RecursionError) as exc:
        raise HTTPException(400, "Expected valid JSON") from exc
    try:
        claim = store.claim(
            "client:" + access.client_id if access is not None else "single",
            keys[0] if len(keys) == 1 else "",
            canonical,
        )
        if isawaitable(claim):
            claim = await claim
    except StorageError:
        return JSONResponse(
            {"error": {"code": "idempotency_unavailable", "message": "Replay storage unavailable"}},
            status_code=503,
        )
    except Conflict as exc:
        retry = exc.code == "idempotency_key_in_flight"
        return JSONResponse(
            {"error": {"code": exc.code, "message": exc.message}},
            status_code=exc.status,
            headers={"Retry-After": "1", "x-should-retry": "true"} if retry else {"x-should-retry": "false"},
        )
    if isinstance(claim, Replay):
        return _replay(claim, recheck_tools, messages=messages, family=family)
    with transport.track_dispatch() as tracker:
        response = None
        try:
            response = await send()
            return response
        finally:
            # Hand a stream its claim before leaving the dispatch tracker.
            await _settle_claim(claim, response, dispatched=tracker.started)


def _replay(
    stored: Replay, recheck_tools: frozenset[str] | None, *, messages: bool, family: str | None,
) -> Response:
    headers = {"Idempotent-Replayed": "true"}
    if recheck_tools is not None:
        try:
            reply = strict_json(stored.body)
            if messages:
                checked = checked_messages.check_reply(reply, recheck_tools)
            elif family in checked_chat_stream.DIRECT_FAMILIES:
                checked = checked_chat_stream.check_direct_reply(reply, recheck_tools)
            else:
                check_response_tools(reply, recheck_tools)
                checked = reply
            if checked is not reply:
                # Saved before unknown members were left out.
                return JSONResponse(checked, stored.status, headers, stored.media_type)
        except (ValueError, RecursionError):
            return ToolRefusal(messages=messages)
    return Response(stored.body, status_code=stored.status, media_type=stored.media_type, headers=headers)


async def _settle_claim(
    claim: Claim | SQLiteClaim | ValkeyClaim, response: Response | None, *, dispatched: bool,
) -> None:
    """Record how the request ended, or let a stream do so once it closes."""
    if isinstance(response, ProviderStreamResponse):
        response.claim = claim
    elif isinstance(response, CompletedRefusal):
        # Use the same completed, non-replayable marker as a finished stream.
        await settle(claim.complete_stream())
    elif isinstance(response, JSONResponse) and 200 <= response.status_code < 300:
        await settle(claim.complete(response.status_code, response.body, response.media_type))
    elif dispatched:
        await settle(claim.uncertain())
    else:
        await settle(claim.release())
