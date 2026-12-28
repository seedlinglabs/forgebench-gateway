"""Wire validation for first-party stateless text compaction and replay."""

import re

from ..gateway_core.errors import NativeHTTPError

_REQUEST_FIELDS = {"model", "input", "instructions", "service_tier"}
_MESSAGE_FIELDS = {"type", "role", "content", "id", "status", "phase"}
_TEXT_FIELDS = {"type", "text"}
_OUTPUT_TEXT_FIELDS = {"annotations", "logprobs"}
_ROLES = ("user", "assistant", "developer", "system")
_TOOL_FIELDS = {"tools", "tool_choice", "parallel_tool_calls", "max_tool_calls"}
# Protocol fields that settlement and stream handling read. They never hold provider prose.
_PROTOCOL_FIELDS = {"type", "status", "object"}
COMPACTION_ERROR = "OpenAI could not continue the compacted window"


def _nonblank_string(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip())


def has_item_id(value: object, prefix: str) -> bool:
    return (
        isinstance(value, str)
        and re.fullmatch(prefix + r"[A-Za-z0-9_-]+", value) is not None
    )


def _copy_text_part(part: dict, *, assistant: bool) -> dict:
    error = "Invalid text content for OpenAI compaction"
    if not isinstance(part, dict) or not isinstance(part.get("text"), str):
        raise ValueError(error)
    if part.get("type") == "input_text" and part.keys() == _TEXT_FIELDS:
        return dict(part)
    if (
        assistant
        and part.get("type") == "output_text"
        and not part.keys() - (_TEXT_FIELDS | _OUTPUT_TEXT_FIELDS)
        and all(part.get(field, []) == [] for field in _OUTPUT_TEXT_FIELDS)
    ):
        return {
            field: [] if field in _OUTPUT_TEXT_FIELDS else value
            for field, value in part.items()
        }
    raise ValueError(error)


def _copy_message(item: dict, *, full: bool = False) -> dict:
    error = "Invalid text message for OpenAI compaction"
    if (
        not isinstance(item, dict)
        or item.keys() - _MESSAGE_FIELDS
        or item.get("type", "message") != "message"
        or item.get("role") not in _ROLES
        or item.get("status", "completed") != "completed"
    ):
        raise ValueError(error)

    content = item.get("content")
    if (full or "id" in item) and not has_item_id(item.get("id"), "msg_"):
        raise ValueError(error)
    if full and (
        item.get("type") != "message"
        or item.get("status") != "completed"
        or not isinstance(content, list)
    ):
        raise ValueError(error)

    assistant = item["role"] == "assistant"
    phase = item.get("phase")
    if phase is not None and (not assistant or phase not in ("commentary", "final_answer")):
        raise ValueError(error)

    copy = dict(item)
    copy.pop("id", None)
    if phase is None:
        copy.pop("phase", None)
    if isinstance(content, str):
        return copy
    if not isinstance(content, list) or not content:
        raise ValueError(error)
    copy["content"] = [_copy_text_part(part, assistant=assistant) for part in content]
    return copy


def _copy_compaction(item: dict) -> dict:
    encrypted = item.get("encrypted_content")
    created_by = item.get("created_by")
    if (
        item.keys() - {"type", "id", "encrypted_content", "created_by"}
        or not isinstance(encrypted, str)
        or not encrypted
        or ("id" in item and not has_item_id(item["id"], "cmp_"))
        or (created_by is not None and not _nonblank_string(created_by))
    ):
        raise ValueError("Invalid OpenAI compaction item")
    # OpenAI returns created_by but does not define it on input items.
    return {field: value for field, value in item.items() if field != "created_by"}


def _copy_items(items: list, *, full_messages: bool = False) -> list:
    if not isinstance(items, list):
        raise ValueError("Invalid OpenAI compaction window")
    return [
        _copy_compaction(item)
        if isinstance(item, dict) and item.get("type") == "compaction"
        else _copy_message(item, full=full_messages)
        for item in items
    ]


def _copy_window(items: list, *, full_messages: bool = False) -> list:
    window = _copy_items(items, full_messages=full_messages)
    if not encrypted_values(window):
        raise ValueError("OpenAI compaction window requires a compaction item")
    return window


def prepare_body(body: dict, *, model: str) -> dict:
    """Build a compact request from inline text or an earlier window and the resolved model."""
    if (
        not isinstance(body, dict)
        or body.keys() - _REQUEST_FIELDS
        or not _nonblank_string(body.get("model"))
        or not _nonblank_string(model)
        or not isinstance(body.get("instructions", ""), str)
        or body.get("service_tier", "default") != "default"
    ):
        raise ValueError("Unsupported OpenAI compaction request")

    content = body.get("input")
    if isinstance(content, list) and content:
        content = _copy_items(content)
    elif not isinstance(content, str):
        raise ValueError("OpenAI compaction requires inline text input")
    return {**body, "model": model, "input": content}


def validate_output(body: dict) -> None:
    """Check the compaction response identity and its self-contained text window."""
    if (
        not isinstance(body, dict)
        or body.get("object") != "response.compaction"
        or body.get("status", "completed") != "completed"
        or not _nonblank_string(body.get("id"))
        or type(body.get("created_at")) is not int
        or body["created_at"] < 0
    ):
        raise ValueError("Invalid OpenAI compaction response")
    _copy_window(body.get("output"), full_messages=True)


def normalize_input(items: list) -> list:
    """Copy a compacted window for stateless replay, dropping message IDs."""
    return _copy_window(items)


def is_continuation(body: dict) -> bool:
    items = body.get("input")
    return isinstance(items, list) and any(
        isinstance(item, dict) and item.get("type") == "compaction" for item in items
    )


def prepare_continuation(body: dict) -> dict:
    """Copy a stateless text request that replays a compacted window."""
    if (
        body.get("store") is not False
        or body.keys() & _TOOL_FIELDS
        or not isinstance(body.get("instructions", ""), str)
    ):
        raise ValueError("Unsupported OpenAI compaction continuation")
    return {**body, "input": normalize_input(body["input"])}


def encrypted_values(items: str | list) -> tuple[str, ...]:
    """The opaque payloads of validated Responses input or output."""
    if isinstance(items, str):
        return ()
    return tuple(item["encrypted_content"] for item in items if item.get("type") == "compaction")


def withhold_diagnostics(value, encrypted: tuple[str, ...], message: str = COMPACTION_ERROR):
    """Strip provider diagnostics while preserving terminal events and usage."""
    if isinstance(value, dict):
        for field, item in value.items():
            if field == "metadata":
                value[field] = {}
            elif field == "message" and isinstance(item, str):
                value[field] = message
            elif field not in _PROTOCOL_FIELDS:
                value[field] = withhold_diagnostics(item, encrypted, message)
    elif isinstance(value, list):
        value[:] = [withhold_diagnostics(item, encrypted, message) for item in value]
    elif isinstance(value, str):
        for secret in encrypted:
            if value and value in secret:
                return "***"
            value = value.replace(secret, "***")
    return value


def withhold_http_error(
    error: NativeHTTPError, encrypted: tuple[str, ...], message: str = COMPACTION_ERROR,
) -> NativeHTTPError:
    """Keep the provider's status, retry delay and error identifiers without its message."""
    withheld = NativeHTTPError(
        error.status_code, message,
        headers={
            name: value for name, value in (
                ("retry-after", error.retry_after), ("x-should-retry", error.headers.get("x-should-retry")),
            ) if value is not None
        },
        fields={
            name: value for name, value in error.provider_fields.items()
            if not any(value in secret or secret in value for secret in encrypted)
        },
    )
    withheld.turned_away = error.turned_away
    return withheld
