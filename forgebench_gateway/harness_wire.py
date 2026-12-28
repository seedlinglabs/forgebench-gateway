"""Read Anthropic Messages and OpenAI Responses payloads and stream events.

The text views feed prompt estimates and policy checks. Always send the
original structured input to the provider. Normalized input tokens exclude
cache reads and writes. Messages already separates these counts, while the
Responses API includes cached tokens in its input count.
"""

from __future__ import annotations

import copy
import json
import math
from collections.abc import Mapping
from typing import Any, Iterable, Optional

from .sse_frame import split_events

_CACHE_USAGE_KEYS = ("cache_read_input_tokens", "cache_creation_input_tokens")
_USAGE_KEYS = (
    "input_tokens",
    "output_tokens",
    "reasoning_tokens",
    *_CACHE_USAGE_KEYS,
)


def _int(value: Any) -> int:
    if type(value) is int:
        return value if value > 0 else 0
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return 0
    return max(0, int(value)) if math.isfinite(value) else 0


def _empty_usage() -> dict[str, int]:
    return {k: 0 for k in _USAGE_KEYS if k not in _CACHE_USAGE_KEYS}


def _text_of(content: Any) -> str:
    """Text out of a content value that is a string or a list of blocks.

    Only ``text``-ish blocks count; images, documents and thinking blocks carry
    no text the guardrails can read, and tool_use inputs are the model's own
    output, not the caller's prompt.
    """
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    parts: list[str] = []
    for block in content:
        if isinstance(block, str):
            parts.append(block)
        elif isinstance(block, dict):
            text = block.get("text")
            if isinstance(text, str) and block.get("type") in (None, "text", "input_text", "output_text"):
                parts.append(text)
    return "\n".join(p for p in parts if p)


# --------------------------------------------------------------------------
# Views: (model, stream, messages_view)
# --------------------------------------------------------------------------


def anthropic_view(body: Mapping[str, Any]) -> tuple[str, bool, list[dict[str, Any]]]:
    """``(model, stream, messages_view)`` for an Anthropic Messages body."""
    model = str(body.get("model") or "").strip()
    stream = bool(body.get("stream"))
    view: list[dict[str, Any]] = []

    system = _text_of(body.get("system"))
    if system:
        view.append({"role": "system", "content": system})

    messages = body.get("messages")
    for msg in messages if isinstance(messages, list) else []:
        if not isinstance(msg, dict) or msg.get("role") != "user":
            continue
        content = msg.get("content")
        if isinstance(content, str):
            if content:
                view.append({"role": "user", "content": content})
            continue
        user_text: list[str] = []
        for block in content if isinstance(content, list) else []:
            if not isinstance(block, dict):
                continue
            kind = block.get("type")
            if kind == "text" and isinstance(block.get("text"), str):
                user_text.append(block["text"])
            elif kind == "tool_result":
                result = _text_of(block.get("content"))
                if result:
                    view.append({"role": "tool", "content": result})
        joined = "\n".join(t for t in user_text if t)
        if joined:
            view.append({"role": "user", "content": joined})
    return model, stream, view


def response_input_reference(item: Any) -> Optional[str]:
    """Identify provider lookups only in Responses input protocol fields."""
    if not isinstance(item, dict):
        return None
    kind = item.get("type")
    # ItemReference requires only id. An inline message or tool call can
    # also carry an id, but supplies its own history.
    if kind == "item_reference" or (kind is None and "id" in item and "role" not in item):
        return "item_reference"
    fields = ("content", "output") if kind in ("function_call_output", "custom_tool_call_output") else ("content",)
    for field in fields:
        parts = item.get(field)
        if isinstance(parts, list) and any(isinstance(part, dict) and part.get("file_id") for part in parts):
            return "file_id"
    return None


def has_response_input_reference(body: Mapping[str, Any]) -> bool:
    items = body.get("input")
    return isinstance(items, list) and any(response_input_reference(item) for item in items)


def responses_view(body: Mapping[str, Any]) -> tuple[str, bool, list[dict[str, Any]]]:
    """``(model, stream, messages_view)`` for an OpenAI Responses body."""
    model = str(body.get("model") or "").strip()
    stream = bool(body.get("stream"))
    view: list[dict[str, Any]] = []

    instructions = body.get("instructions")
    if isinstance(instructions, str) and instructions:
        view.append({"role": "system", "content": instructions})

    items = body.get("input")
    if isinstance(items, str):
        if items:
            view.append({"role": "user", "content": items})
        return model, stream, view
    for item in items if isinstance(items, list) else []:
        if not isinstance(item, dict):
            continue
        kind = item.get("type") or ("message" if "role" in item else None)
        if kind == "message":
            role = item.get("role")
            if role in ("user", "system", "developer"):
                text = _text_of(item.get("content"))
                if text:
                    view.append({"role": "system" if role == "developer" else role, "content": text})
        elif kind == "function_call_output":
            output = item.get("output")
            text = output if isinstance(output, str) else _text_of(output)
            if text:
                view.append({"role": "tool", "content": text})
    return model, stream, view


# --------------------------------------------------------------------------
# Redaction: map guardrail rewrites of the view back onto the original body
# --------------------------------------------------------------------------
#
# The slot views below carry ONE view message per rewritable text field, in a
# fixed walk order, next to the path of that field in the body. A guardrail
# rewrites view messages in place (same count, same order), so the rewrite
# maps back by index with no guessing. Nothing but those text fields is ever
# assigned, and ``copy.deepcopy`` keeps key order, so the output is a pure
# function of (body, redacted view): the same prompt redacts to the same bytes
# on every call, which keeps the provider's prompt-cache prefix stable.

Path = tuple[Any, ...]
_TEXT_KINDS = (None, "text", "input_text", "output_text")


class RedactionUnsupported(ValueError):
    """The redacted view cannot be mapped back onto the body unambiguously."""


def _text_slots(
    value: Any, path: Path, role: str, out: list[tuple[dict[str, Any], Path]]
) -> None:
    """Slots for a string, or the text blocks of a list of blocks."""
    if isinstance(value, str):
        if value:
            out.append(({"role": role, "content": value}, path))
        return
    if not isinstance(value, list):
        return
    for i, block in enumerate(value):
        if isinstance(block, str):
            if block:
                out.append(({"role": role, "content": block}, (*path, i)))
        elif isinstance(block, dict):
            text = block.get("text")
            if isinstance(text, str) and text and block.get("type") in _TEXT_KINDS:
                out.append(({"role": role, "content": text}, (*path, i, "text")))


def anthropic_slots(
    body: Mapping[str, Any],
) -> tuple[str, bool, list[dict[str, Any]], list[Path]]:
    """Like :func:`anthropic_view`, but one view message per text field.

    Also covers assistant text (history the client resends) and returns the
    body path of each view message for :func:`apply_redactions`.
    """
    model = str(body.get("model") or "").strip()
    stream = bool(body.get("stream"))
    found: list[tuple[dict[str, Any], Path]] = []
    _text_slots(body.get("system"), ("system",), "system", found)
    messages = body.get("messages")
    for mi, msg in enumerate(messages if isinstance(messages, list) else []):
        if not isinstance(msg, dict) or msg.get("role") not in ("user", "assistant"):
            continue
        role = msg["role"]
        content = msg.get("content")
        base: Path = ("messages", mi, "content")
        if isinstance(content, str):
            _text_slots(content, base, role, found)
            continue
        for bi, block in enumerate(content if isinstance(content, list) else []):
            if not isinstance(block, dict):
                continue
            kind = block.get("type")
            if kind == "text":
                _text_slots(block.get("text"), (*base, bi, "text"), role, found)
            elif kind == "thinking" and isinstance(block.get("thinking"), str):
                _text_slots(block["thinking"], (*base, bi, "thinking"), role, found)
            elif kind == "tool_result" and role == "user":
                _text_slots(block.get("content"), (*base, bi, "content"), "tool", found)
    return model, stream, [m for m, _ in found], [p for _, p in found]


def responses_slots(
    body: Mapping[str, Any], *, replay: bool = False,
) -> tuple[str, bool, list[dict[str, Any]], list[Path]]:
    """Like :func:`responses_view`, but one view message per text field."""
    model = str(body.get("model") or "").strip()
    stream = bool(body.get("stream"))
    found: list[tuple[dict[str, Any], Path]] = []
    _text_slots(body.get("instructions"), ("instructions",), "system", found)
    items = body.get("input")
    if isinstance(items, str):
        _text_slots(items, ("input",), "user", found)
    for ii, item in enumerate(items if isinstance(items, list) else []):
        if not isinstance(item, dict):
            continue
        kind = item.get("type") or ("message" if "role" in item else None)
        if kind == "message":
            role = item.get("role")
            if role in ("user", "system", "developer", "assistant"):
                view_role = "system" if role == "developer" else role
                _text_slots(item.get("content"), ("input", ii, "content"), view_role, found)
        elif replay and kind == "function_call":
            # Stateless replay sends the assistant's arguments back as prompt
            # text. Include identifiers in sizing but never rewrite linkage.
            for field in ("call_id", "name", "arguments"):
                if isinstance(item.get(field), str):
                    _text_slots(item[field], ("input", ii, field), "assistant", found)
        elif kind == "function_call_output":
            if replay and isinstance(item.get("call_id"), str):
                _text_slots(item["call_id"], ("input", ii, "call_id"), "tool", found)
            _text_slots(item.get("output"), ("input", ii, "output"), "tool", found)
    return model, stream, [m for m, _ in found], [p for _, p in found]


def _set_path(root: Any, path: Path, text: str) -> None:
    node = root
    for key in path[:-1]:
        node = node[key]
    node[path[-1]] = text


def apply_redactions(
    body: Mapping[str, Any],
    slots: list[Path],
    original: list[dict[str, Any]],
    redacted: list[dict[str, Any]],
) -> dict[str, Any]:
    """A copy of ``body`` with each rewritten view message written back.

    ``original`` and ``redacted`` are the slot view before and after the
    guardrails. Raises :class:`RedactionUnsupported` when the rewrite does not
    line up with the slots (count or role changed, non-text content), so the
    caller refuses instead of forwarding text the policy said to remove.
    """
    if len(original) != len(slots) or len(redacted) != len(slots):
        raise RedactionUnsupported("redacted messages do not line up with the request")
    out = copy.deepcopy(dict(body))
    for path, before, after in zip(slots, original, redacted):
        if not isinstance(after, dict) or after.get("role") != before.get("role"):
            raise RedactionUnsupported("a guardrail changed the message structure")
        if path and path[-1] == "thinking" and after.get("content") != before.get("content"):
            parent = body
            for key in path[:-1]:
                parent = parent[key]
            if isinstance(parent, dict) and parent.get("signature"):
                raise RedactionUnsupported("cannot rewrite signed thinking")
        text = after.get("content")
        if not isinstance(text, str):
            raise RedactionUnsupported("redacted content is not text")
        if text == before.get("content"):
            continue
        if path and path[0] == "input" and path[-1] in ("call_id", "name"):
            raise RedactionUnsupported("cannot rewrite function identifiers")
        try:
            _set_path(out, path, text)
        except (KeyError, IndexError, TypeError) as exc:
            raise RedactionUnsupported("redaction target not found in the request") from exc
    return out


# --------------------------------------------------------------------------
# Usage
# --------------------------------------------------------------------------


def verified_response_usage(response: Any, kind: str) -> bool:
    """Check the raw snapshot before normalization fills absent counters with zero."""
    if not isinstance(response, dict):
        return False
    status = response.get("status", "completed")
    error = response.get("error")
    details = response.get("incomplete_details")
    if kind == "response.failed":
        if status != "failed" or not isinstance(error, dict) or details is not None:
            return False
    elif kind == "response.incomplete":
        if status != "incomplete" or error is not None:
            return False
    elif kind != "response.completed" or status != "completed" or error is not None or details is not None:
        return False
    usage = response.get("usage")
    if not isinstance(usage, dict):
        return False
    prompt, output = usage.get("input_tokens"), usage.get("output_tokens")
    if not all(type(n) is int and n >= 0 for n in (prompt, output)):
        return False
    total = usage.get("total_tokens", prompt + output)
    return type(total) is int and total == prompt + output and total > 0


def reported_usage_parts(event_or_body: Any) -> tuple[bool, bool]:
    """Presence of valid provider counts, before normalization fills missing zeros."""
    if not isinstance(event_or_body, Mapping):
        return False, False
    kind = event_or_body.get("type")
    inner = event_or_body.get("message") if kind == "message_start" else event_or_body.get("response")
    body = inner if isinstance(inner, Mapping) else event_or_body
    if kind == "response.incomplete" or (kind is None and body.get("status") in ("incomplete", "failed")):
        verified = verified_response_usage(body, kind or "response." + body["status"])
        return verified, verified
    usage = body.get("usage")
    if not isinstance(usage, Mapping):
        return False, False
    prompt, completion = usage.get("input_tokens"), usage.get("output_tokens")
    final = not isinstance(kind, str) or not kind.startswith("response.") or kind == "response.completed"
    return (final and type(prompt) is int and prompt >= 0,
            final and kind != "message_start" and type(completion) is int and completion >= 0)


def anthropic_usage(event_or_body: Any) -> dict[str, int]:
    """Usage from an Anthropic buffered body, ``message_start`` or ``message_delta``.

    Missing cache counters stay absent. An explicit zero is evidence that
    the provider observed no cache reads or writes for that counter.
    """
    out = _empty_usage()
    if not isinstance(event_or_body, Mapping):
        return out
    kind = event_or_body.get("type")
    if kind == "message_start":
        message = event_or_body.get("message")
        usage = message.get("usage") if isinstance(message, Mapping) else None
    else:
        usage = event_or_body.get("usage")
    if not isinstance(usage, Mapping):
        return out
    out["input_tokens"] = _int(usage.get("input_tokens"))
    out["output_tokens"] = _int(usage.get("output_tokens"))
    for key in _CACHE_USAGE_KEYS:
        count = usage.get(key)
        if type(count) is int and count >= 0:
            out[key] = count
    details = usage.get("output_tokens_details")
    if isinstance(details, Mapping):
        out["reasoning_tokens"] = _int(details.get("thinking_tokens") or details.get("reasoning_tokens"))
    return out


def responses_usage(event_or_body: Any) -> dict[str, int]:
    """Usage from a Responses buffered body or a terminal Responses event.

    The Responses API counts cached tokens INSIDE ``input_tokens``; they are
    split back out here so ``input_tokens`` is uncached (see module docstring).
    """
    out = _empty_usage()
    if not isinstance(event_or_body, Mapping):
        return out
    usage = event_or_body.get("usage")
    inner = event_or_body.get("response")
    if isinstance(inner, Mapping) and isinstance(inner.get("usage"), Mapping):
        usage = inner["usage"]
    if not isinstance(usage, Mapping):
        return out
    total_in = _int(usage.get("input_tokens"))
    cached = 0
    details = usage.get("input_tokens_details")
    if isinstance(details, Mapping):
        count = details.get("cached_tokens")
        if type(count) is int and count >= 0:
            cached = min(count, total_in)
            out["cache_read_input_tokens"] = cached
    out["input_tokens"] = total_in - cached
    out["output_tokens"] = _int(usage.get("output_tokens"))
    out_details = usage.get("output_tokens_details")
    if isinstance(out_details, Mapping):
        out["reasoning_tokens"] = _int(out_details.get("reasoning_tokens"))
    return out


def merge_usage(
    base: Mapping[str, int], new: Mapping[str, int], *, input_includes_cache: bool = False,
) -> dict[str, int]:
    """Fold a later usage reading into an earlier one.

    Stream counters are cumulative and monotonic (``message_start`` carries the
    input side, ``message_delta`` the final output count), so taking the larger
    value per key keeps whichever event knew more.
    """
    merged = {
        k: max(_int(base.get(k)), _int(new.get(k)))
        for k in _USAGE_KEYS if k not in _CACHE_USAGE_KEYS or k in base or k in new
    }
    if input_includes_cache:
        # Responses can report the cache breakdown after the inclusive total.
        # Uncached input can then decrease even though the total never does.
        total = max(prompt_tokens_of(base), prompt_tokens_of(new))
        merged["input_tokens"] = total - merged.get("cache_read_input_tokens", 0)
    return merged


def prompt_tokens_of(usage: Mapping[str, int]) -> int:
    """Everything the model read: uncached input plus both cache counters."""
    return (
        _int(usage.get("input_tokens"))
        + _int(usage.get("cache_read_input_tokens"))
        + _int(usage.get("cache_creation_input_tokens"))
    )


def usage_for_metering(usage: Mapping[str, int]) -> Optional[dict[str, int]]:
    """Return total input and output counts, including cache reads and writes.

    Preserve explicit zero cache counters. Return None when the provider
    reported no usable totals so the caller can fall back to an estimate.
    """
    prompt = prompt_tokens_of(usage)
    completion = _int(usage.get("output_tokens"))
    if not prompt and not completion:
        return None
    out = {
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion,
    }
    for key in _CACHE_USAGE_KEYS:
        if key in usage:
            out[key] = _int(usage.get(key))
    return out


# --------------------------------------------------------------------------
# Text (audit preview and completion metering fallback)
# --------------------------------------------------------------------------


def anthropic_text(body: Any) -> str:
    """The assistant text of a buffered Anthropic response."""
    if not isinstance(body, Mapping):
        return ""
    return _text_of(body.get("content"))


def responses_text(body: Any) -> str:
    """The assistant text of a buffered Responses response."""
    if not isinstance(body, Mapping):
        return ""
    direct = body.get("output_text")
    if isinstance(direct, str) and direct:
        return direct
    parts: list[str] = []
    output = body.get("output")
    for item in output if isinstance(output, list) else []:
        if isinstance(item, Mapping) and item.get("type") == "message":
            text = _text_of(item.get("content"))
            if text:
                parts.append(text)
    return "\n".join(parts)


def event_text(event: Any) -> str:
    """The text delta carried by one stream event, on either wire."""
    if not isinstance(event, Mapping):
        return ""
    kind = event.get("type")
    if kind == "content_block_delta":
        delta = event.get("delta")
        if isinstance(delta, Mapping) and delta.get("type") == "text_delta":
            text = delta.get("text")
            return text if isinstance(text, str) else ""
    elif kind == "response.output_text.delta":
        delta = event.get("delta")
        return delta if isinstance(delta, str) else ""
    return ""


def observation_event_text(event: Any) -> str:
    """Include initial text for observation without changing accounting deltas."""
    if isinstance(event, Mapping) and event.get("type") == "content_block_start":
        block = event.get("content_block")
        if isinstance(block, Mapping) and block.get("type") == "text":
            text = block.get("text")
            return text if isinstance(text, str) else ""
    return event_text(event)


def _may_have_stream_error(text: str) -> bool:
    # _stream_error sees an "error" key or a type of "error" or "response.failed".
    # Escaped spellings still need full JSON parsing.
    return '"error"' in text or '"response.failed"' in text or "\\u" in text


class SSEParser:
    """Inspect complete provider events without modifying the bytes sent to the caller.

    A nonblank event ends the opening check even when it is a comment or its
    payload is not JSON. Keep incomplete UTF-8 and delimiters in the byte buffer.
    """

    def __init__(self, *, include_array_errors: bool = False) -> None:
        self._pending = bytearray()
        self._include_array_errors = include_array_errors
        self.saw_event = False

    def feed(self, chunk: bytes, *, errors_only: bool = False) -> list[dict[str, Any]]:
        # Most committed reads contain a complete delta. A run of three
        # newlines, including a CRLF, can leave one newline in the next event.
        if (
            errors_only and not self._pending and chunk.endswith(b"\n\n")
            and not chunk.endswith((b"\n\n\n", b"\n\r\n\n"))
            and b'"error"' not in chunk and b'"response.failed"' not in chunk and b"\\u" not in chunk
        ):
            if not self.saw_event:
                self.saw_event = not chunk.isspace()
            return []
        events: list[dict[str, Any]] = []
        for frame in split_events(self._pending, chunk):
            if not self.saw_event and not frame.raw.isspace():
                self.saw_event = True
            raw = frame.raw.decode("utf-8", errors="replace").replace("\r\n", "\n")
            data = "\n".join(
                line[5:].lstrip() for line in raw.split("\n") if line.startswith("data:")
            )
            if not data or data == "[DONE]":
                continue
            # Apply the same filter to complete payloads before a partial tail.
            # A normal Messages delta has a "type" key on every event.
            if errors_only and not _may_have_stream_error(data):
                continue
            try:
                parsed = json.loads(data)
            except ValueError:
                continue
            if isinstance(parsed, dict):
                events.append(parsed)
            elif self._include_array_errors and isinstance(parsed, list):
                # Some providers wrap an opening error in a single-element array.
                events.extend(item for item in parsed if isinstance(item, dict) and "error" in item)
        return events


# --------------------------------------------------------------------------
# Errors in the caller's own format
# --------------------------------------------------------------------------

_ANTHROPIC_ERROR_TYPES = {
    400: "invalid_request_error",
    401: "authentication_error",
    402: "billing_error",
    403: "permission_error",
    404: "not_found_error",
    413: "request_too_large",
    429: "rate_limit_error",
    529: "overloaded_error",
}

_OPENAI_ERROR_TYPES = {
    400: "invalid_request_error",
    401: "authentication_error",
    402: "insufficient_quota",
    403: "permission_error",
    404: "not_found_error",
    413: "invalid_request_error",
    429: "rate_limit_error",
}


def error_body_anthropic(status: int, type_: Optional[str], message: str) -> dict[str, Any]:
    """Anthropic's error envelope. ``type_`` defaults from the status."""
    return {
        "type": "error",
        "error": {
            "type": type_ or _ANTHROPIC_ERROR_TYPES.get(status, "api_error"),
            "message": message,
        },
    }


def error_body_openai(
    status: int, type_: Optional[str], message: str, code: Optional[str] = None
) -> dict[str, Any]:
    """OpenAI's error envelope. ``type_`` defaults from the status."""
    return {
        "error": {
            "message": message,
            "type": type_ or _OPENAI_ERROR_TYPES.get(status, "server_error"),
            "code": code,
        }
    }


def _detail_parts(detail: Any) -> tuple[str, Optional[str]]:
    """``(message, code)`` out of a FastAPI ``HTTPException.detail``."""
    if isinstance(detail, Mapping):
        message = detail.get("message") or detail.get("error") or detail.get("detail")
        code = detail.get("code")
        # These envelopes carry one message string, so a guardrail's reason
        # (which check, and what to do) would be lost without it.
        if message and detail.get("reason") and str(code or "").startswith("guardrail_"):
            message = f"{message}: {detail['reason']}"
        return (
            str(message) if message else json.dumps(detail, default=str)[:500],
            str(code) if code else None,
        )
    return (str(detail) if detail else "request failed", None)


def error_body(kind: str, status: int, detail: Any) -> dict[str, Any]:
    """The error body for ``kind`` (``"anthropic"`` or ``"openai"``) from any
    refusal detail the chokepoint raises, so every refusal reads the same on the
    wire whatever gate produced it."""
    message, code = _detail_parts(detail)
    if kind == "anthropic":
        return error_body_anthropic(status, None, message)
    return error_body_openai(status, None, message, code)


def iter_sse_frames(events: Iterable[Mapping[str, Any]], kind: str) -> Iterable[bytes]:
    """Re-frame decoded events as SSE bytes (used for the in-stream error frame)."""
    for event in events:
        name = event.get("type")
        head = f"event: {name}\n" if kind == "anthropic" and isinstance(name, str) else ""
        yield f"{head}data: {json.dumps(event)}\n\n".encode()
