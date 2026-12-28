"""Dependency-free gateway errors, text extraction and pattern masking."""

import json
import math
import re
from collections.abc import Mapping
from datetime import UTC
from email.utils import parsedate_to_datetime
from typing import Any

from .error_context import note_our_failure, note_provider_failure, redact

# In raw JSON a key can follow an escape such as \\n, whose letter would hide the word boundary.
_START = r"(?:\b|(?<=\\[bfnrt]))"
_SECRET_PATTERNS = (
    re.compile(_START + r"(?i:Bearer)\s+[A-Za-z0-9._~+/=-]{8,}"),
    re.compile(_START + r"sk-[A-Za-z0-9_-]{8,}"),
    re.compile(_START + r"AIza[0-9A-Za-z_-]{20,}"),
)


def mask_patterns(text: str) -> str:
    """``text`` with key-like substrings (``sk-...``, ``AIza...``, Bearer tokens)
    replaced: an upstream error can echo the credential it was sent, and that
    text is returned to the client and logged."""
    for pattern in _SECRET_PATTERNS:
        text = pattern.sub(
            lambda m: (
                "Bearer ***" if m.group(0).lower().startswith("bearer") else "***"
            ),
            text,
        )
    return text


def detail_from_text(raw: str) -> str:
    """The human message out of an upstream error body (Anthropic, OpenAI and
    LiteLLM all nest it under ``error.message``), else the truncated text."""

    return error_parts(raw)[0][:2000]


def error_parts(raw: str) -> tuple[str, dict[str, Any]]:
    """Extract the message and nested provider error in one decode. Both are untrusted."""
    try:
        parsed = json.loads(raw)
    except (ValueError, RecursionError):
        return raw, {}
    if isinstance(parsed, dict):
        err = parsed.get("error")
        fields = err if isinstance(err, dict) else {}
        if fields.get("message"):
            return str(fields["message"]), fields
        if isinstance(parsed.get("message"), str):
            return parsed["message"], fields
        return raw, fields
    return raw, {}


def transport_error_detail(exc: BaseException) -> str:
    """httpx timeouts/protocol errors often stringify to ''; keep the class."""
    text = str(exc)
    return f"{type(exc).__name__}: {text}" if text else type(exc).__name__


class ConfigurationError(ValueError):
    """An operator-facing diagnostic that contains no configured values."""


class GatewayError(Exception):
    """A failed call, with the status and retry information available to the caller.

    Preserve the HTTP status so clients can distinguish rate limits from
    provider outages. A missing status means we received no usable response.
    The retry policy uses the original Retry-After and rate-limit headers.
    """

    # A request-specific failure says nothing about the health of the model.
    code: str = "upstream_error"
    request_scoped: bool = False
    # An adapter may certify a local refusal only before entering transport.
    # A timeout, an HTTP status or missing provider evidence never suffices.
    definitely_unsent: bool = False
    # A locally rejected 2xx reply may already be billed. Provider errors keep their retry policy.
    reply_rejected: bool = False
    usage: dict[str, Any] | None = None
    # Internal only. Never infer provider liability from arbitrary error usage.
    rejected_provider_model: str | None = None
    rejected_provider_receipt: dict[str, Any] | None = None

    def __init__(
        self,
        status_code: int | None,
        detail: str,
        *,
        retry_after: str | None = None,
        headers: Mapping[str, str] | None = None,
        upstream: bool = False,
        reply_rejected: bool = False,
    ) -> None:
        # Apply any request-local masks in addition to the adapter's own redaction.
        detail = redact(detail) if isinstance(detail, str) else detail
        self.status_code = status_code
        self.detail = detail
        self.retry_after = retry_after
        # Only an error backed by a provider response can affect provider health.
        self.upstream = upstream
        if reply_rejected:
            self.reply_rejected = True
        if status_code is None:
            # A transport failure takes precedence over errors from earlier attempts.
            note_our_failure()
        elif upstream and status_code not in (401, 403):
            # Rejected credentials are a local configuration problem.
            note_provider_failure()
        self.headers: dict[str, str] = {
            k: redact(v) if isinstance(v, str) else v
            for k, v in dict(headers or {}).items()
        }
        origin = (
            f"gateway HTTP {status_code}"
            if status_code is not None
            else "gateway unreachable"
        )
        super().__init__(f"{origin}: {detail}")


class NativeHTTPError(GatewayError):
    """A direct provider HTTP answer. Keep wire fields separate from gateway policy codes."""

    # A 429 with a complete JSON error and no usage report. Anything less is ambiguous.
    unmetered_429: bool = False
    # The provider was too busy to start. It said so in a complete error without usage, so nothing is billed.
    turned_away: bool = False

    def __init__(self, status: int, detail: str, *, headers: Mapping[str, str], fields: dict[str, str]) -> None:
        super().__init__(status, detail, retry_after=headers.get("retry-after"), headers=headers, upstream=True)
        self.provider_fields = fields

    @property
    def refuses_retry(self) -> bool:
        return self.headers.get("x-should-retry") == "false"


class UnusableReply(GatewayError):
    """A successful response that the gateway could not decode."""

    reply_rejected = True

    def __init__(self, detail: str) -> None:
        super().__init__(502, detail, upstream=True)


class RouteUnavailable(GatewayError):
    """A local routing policy rejected the request before provider dispatch."""

    code = "native_route_unavailable"
    request_scoped = True

    def __init__(self, detail: str) -> None:
        super().__init__(422, detail)


class LimitExceeded(GatewayError):
    """A local 429. The code tells SDK users a spent budget from a rate or concurrency limit."""

    def __init__(self, detail: str, *, code: str = "rate_limit_exceeded", retry_after: str | None = None) -> None:
        super().__init__(429, detail, retry_after=retry_after)
        self.code = code


class ManagedProxyDisabled(RouteUnavailable):
    """Keep the existing per-protocol switches' client-visible 422 contract."""

    code = GatewayError.code


_WEEKDAY = r"(?:Mon|Tue|Wed|Thu|Fri|Sat|Sun)"
_LONG_WEEKDAY = r"(?:Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)"
_MONTH = r"(?:Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)"
_CLOCK = r"[0-9]{2}:[0-9]{2}:[0-9]{2}"
_HTTP_DATE = re.compile(
    rf"(?:{_WEEKDAY}, [0-9]{{2}} {_MONTH} [0-9]{{4}} {_CLOCK} GMT"
    rf"|{_LONG_WEEKDAY}, [0-9]{{2}}-{_MONTH}-[0-9]{{2}} {_CLOCK} GMT"
    rf"|{_WEEKDAY} {_MONTH} (?: [0-9]|[0-9]{{2}}) {_CLOCK} [0-9]{{4}})"
)


def public_retry_after(value: str | None, *, seconds_only: bool = False) -> str | None:
    """Validate the already masked Retry-After before copying it to a public response."""
    if not isinstance(value, str):
        return None
    value = value.strip(" \t")
    if value.isascii() and value.isdecimal() and len(value) <= 10:
        return value
    if seconds_only:
        return None
    if _HTTP_DATE.fullmatch(value):
        # The email date parser validates ranges but also accepts non-HTTP forms.
        try:
            parsedate_to_datetime(value)
        except ValueError:
            return None
        return value
    return None


def retry_delay(value: str | None, *, now: float) -> int | None:
    """Convert a provider's HTTP wall-clock deadline to a relative cooldown."""
    value = public_retry_after(value)
    if value is None:
        return None
    if value.isdecimal():
        return int(value)
    date = parsedate_to_datetime(value)
    # The obsolete asctime form has no timezone, but HTTP dates are always UTC.
    if date.tzinfo is None:
        date = date.replace(tzinfo=UTC)
    return max(0, math.ceil(date.timestamp() - now))


def standalone_error(exc: GatewayError) -> tuple[dict, dict]:
    """Format the standalone error body, allowlisted upstream headers and our own retry advice."""
    error = {"message": exc.detail}
    body = {"error": error}
    if not isinstance(exc, NativeHTTPError):
        return body, {"x-should-retry": "false"} if exc.reply_rejected else {}

    error.update({name: exc.provider_fields[name] for name in ("code", "type") if name in exc.provider_fields})
    value = public_retry_after(exc.retry_after)
    headers = {"Retry-After": value} if value is not None else {}
    if exc.headers.get("x-should-retry") == "false":
        headers["x-should-retry"] = "false"  # The provider knows that a repeat can't work.
    return body, headers
