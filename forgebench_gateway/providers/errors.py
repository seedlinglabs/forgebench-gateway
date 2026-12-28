"""Preserve the provider's HTTP status and mask details before exposing them.

Pass the request's credential values in ``secrets`` to cover formats that
pattern matching cannot recognize.
"""

from __future__ import annotations

import re
from collections.abc import Iterable

import httpx

from ..gateway_core.error_context import redact
from ..gateway_core.errors import (
    GatewayError,
    NativeHTTPError,
    UnusableReply,
    error_parts,
    mask_patterns,
    transport_error_detail,
)
from .request_json import strict_json


def mask(text: str, secrets: Iterable[str] = ()) -> str:
    """``text`` with each of ``secrets`` and anything key-like replaced."""
    for secret in secrets:
        if secret:
            text = text.replace(secret, "***")
    return mask_patterns(redact(text))


def _rate_limit_rejection(body: bytes) -> bool:
    """Only a plain provider error can trigger a second billable attempt."""
    try:
        envelope = strict_json(body)
    except (ValueError, RecursionError):
        return False
    if not isinstance(envelope, dict) or envelope.keys() - {"type", "error", "request_id"}:
        return False
    error = envelope.get("error")
    # Unknown fields, nested objects or a mixed success/error reply may carry usage.
    return (
        envelope.get("type", "error") == "error"
        and isinstance(envelope.get("request_id", ""), str)
        and isinstance(error, dict)
        and not error.keys() - {"type", "message", "code", "param"}
        and isinstance(error.get("message"), str)
        and bool(error["message"].strip())
        and all(v is None or isinstance(v, str) for v in error.values())
    )


def _names_usage(value: object) -> bool:
    if isinstance(value, dict):
        return any("usage" in key.lower() for key in value) or any(map(_names_usage, value.values()))
    return isinstance(value, list) and any(map(_names_usage, value))


def _turned_away(status: int, body: bytes, *, openai: bool) -> bool:
    """Whether a complete error reply says that the provider was too busy to start.

    OpenAI's error guide names its own overload with a code. No other provider documents a 503
    of that kind, and any other 503 can come from a proxy after the work was done.
    """
    if status not in (429, 529) and not (status == 503 and openai):
        return False
    try:
        reply = strict_json(body)
        if not isinstance(reply, dict) or _names_usage(reply):
            return False
    except (ValueError, RecursionError):
        return False  # Cut off, too large, or not from the provider's API.
    error = reply.get("error")
    return status != 503 or (isinstance(error, dict) and error.get("code") == "server_is_overloaded")


def http_error(
    response: httpx.Response, body: bytes, *, secrets: Iterable[str] = (), openai: bool = False,
) -> NativeHTTPError:
    """The provider answered, but not with a 2xx: its status (a 1xx or 3xx is a 502), its message and headers.

    Set ``openai`` if the request went to OpenAI itself.
    """
    secrets = tuple(secrets)
    headers = {name: mask(value, secrets) for name, value in response.headers.items()}
    text = body.decode("utf-8", errors="replace")
    message, error = error_parts(text)
    detail = mask(message, secrets)[:2000]
    status = response.status_code
    if status < 400:
        status, detail = 502, f"provider answered HTTP {status}: {detail}"
        error = {}
    # Never copy the envelope or turn a masked credential into a client error identifier.
    fields = {
        name: value for name in ("type", "code")
        if isinstance(value := error.get(name), str)
        and re.fullmatch(r"[a-zA-Z][a-zA-Z0-9_-]{0,63}", value)
        and mask(value, secrets) == value
    }
    result = NativeHTTPError(status, detail, headers=headers, fields=fields)
    result.unmetered_429 = status == 429 and _rate_limit_rejection(body)
    result.turned_away = _turned_away(response.status_code, body, openai=openai)
    return result


def transport_error(exc: BaseException, *, secrets: Iterable[str] = (), accepted: bool = False) -> GatewayError:
    """No usable answer from the provider: a pool, connect, write or read failure, or the call's deadline. Raise it
    ``from exc``: failover counts an ``httpx`` cause as provider evidence. ``accepted`` means a 2xx status had
    already arrived, so the provider may bill the lost reply and the client should not resend it."""
    return GatewayError(None, mask(transport_error_detail(exc), secrets), reply_rejected=accepted)


def stream_error(status: int, detail: str) -> GatewayError:
    """The provider reported a failure inside a 2xx stream, or sent one we cannot decode."""
    return GatewayError(status, mask(detail), upstream=True)


def rejected_reply(response: httpx.Response, detail: str) -> GatewayError:
    """A 2xx reply that the client cannot get. It may be billed unless it reports an error itself."""
    try:
        raise_reported_error(response.json(), detail)
    except (ValueError, RecursionError):
        pass
    return UnusableReply(detail)


def raise_reported_error(reply: object, detail: str) -> None:
    """Preserve normal retry handling for errors reported inside a successful HTTP response."""
    if isinstance(reply, dict) and (reply.get("error") or reply.get("type") == "error"):
        raise stream_error(502, detail)
