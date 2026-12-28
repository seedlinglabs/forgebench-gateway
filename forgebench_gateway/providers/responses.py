"""OpenAI-compatible Responses for stateless text and local function calls."""

from __future__ import annotations

import json
import re
from dataclasses import dataclass, field
from functools import partial
from typing import Any, Awaitable, Callable

from .. import harness_wire
from ..gateway_core.errors import GatewayError, NativeHTTPError, UnusableReply
from ..gateway_core.results import (
    PATH_RESPONSES,
    PATH_RESPONSES_COMPACT,
    PATH_RESPONSES_INPUT_TOKENS,
    PassthroughResult,
)
from ..gateway_core.wire_fields import RESPONSES_FIELDS
from . import errors, response_compaction, transport
from .request_json import strict_json
from .streams import SseEvents, each_event
from .usage import decode_usage_response
from ..sse_frame import SseFrame

_URL = "https://api.openai.com/v1/responses"
_STATELESS_URLS = {
    "openai": _URL,
    "openrouter": "https://openrouter.ai/api/v1/responses",
    "xai": "https://api.x.ai/v1/responses",
}
_INPUT_TOKENS_URL = "https://api.openai.com" + PATH_RESPONSES_INPUT_TOKENS
_COMPACT_URL = "https://api.openai.com" + PATH_RESPONSES_COMPACT
_INPUT_TOKENS_FIELDS = {"model", "input", "instructions", "truncation"}
_TERMINAL = frozenset({"response.completed", "response.incomplete", "response.failed"})
_ALLOWED = RESPONSES_FIELDS & {
    "model",
    "input",
    "instructions",
    "max_output_tokens",
    "temperature",
    "top_p",
    "stream",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "text",
    "truncation",
    "store",
    "include",
    "user",
    "service_tier",
    "safety_identifier",
    "background",
    "max_tool_calls",
    "stream_options",
    "top_logprobs",
}
_OPENAI_ALLOWED = _ALLOWED | (RESPONSES_FIELDS & {"prompt_cache_key"})
UNSUPPORTED = "Unsupported OpenAI Responses request"
NOT_STORED = (
    "This gateway doesn't store responses. Set store to false in your client "
    "(Vercel AI SDK: providerOptions.openai.store = false)."
)
# Codex describes its installation and session here. OpenAI's API reference has no such
# field, so check it and leave it out of the request.
_CLIENT_ONLY = "client_metadata"
_TOOL_NAME = re.compile(r"[A-Za-z0-9_-]{1,128}")
_FUNCTION_FIELDS = {"type", "name", "description", "parameters", "strict", "output_schema"}
_CUSTOM_FIELDS = {"type", "name", "description", "format"}
_SEARCH_FIELDS = {
    "type", "external_web_access", "filters", "user_location", "search_context_size", "search_content_types",
    "image_settings",
}
# OpenAI charges for each search and for the text it brings in.
_HOSTED_TOOLS = frozenset({"web_search"})
_CUSTOM_ITEMS = ("custom_tool_call", "custom_tool_call_output", "additional_tools", "web_search_call")


def responses_usage(body_or_event: dict[str, Any]) -> dict[str, Any] | None:
    """One cumulative settlement snapshot, including usage on failed or incomplete responses."""
    if "type" in body_or_event and body_or_event["type"] not in _TERMINAL:
        return None
    counts = harness_wire.responses_usage(body_or_event)
    usage: dict[str, Any] | None = harness_wire.usage_for_metering(counts)
    if usage is not None:
        if "cache_read_input_tokens" in counts:
            usage["prompt_tokens_details"] = {
                "cached_tokens": counts["cache_read_input_tokens"]
            }
        if counts.get("reasoning_tokens"):
            usage["completion_tokens_details"] = {
                "reasoning_tokens": counts["reasoning_tokens"]
            }
    return usage


def _text_output_parts(value: Any, *, images: bool = False) -> bool:
    # OpenAI FunctionCallOutput.output also accepts a content list. Keep only
    # plain input_text parts within this adapter's stateless text contract.
    return isinstance(value, list) and bool(value) and all(
        isinstance(part, dict)
        and part.keys() == {"type", "text"}
        and part["type"] == "input_text"
        and isinstance(part["text"], str)
        or images and _image(part)
        for part in value
    )


def _image(part: Any) -> bool:
    """An inline or linked image. Stored files belong to an account, not to a client."""
    return (
        isinstance(part, dict) and part.get("type") == "input_image"
        and not part.keys() - {"type", "image_url", "detail"} and isinstance(part.get("image_url"), str)
        and part.get("detail", "auto") in ("auto", "low", "high", "original")
    )


def images(body: dict) -> list[dict]:
    """The images of a validated request, as Chat writes them."""
    items = body.get("input")
    return [
        {"url": part["image_url"], "detail": part.get("detail")}
        for item in (items if isinstance(items, list) else ())
        for parts in (item.get("content"), item.get("output")) if isinstance(parts, list)
        for part in parts if isinstance(part, dict) and part.get("type") == "input_image"
    ]


_OUTPUT_ITEM_IDS = {"message": "msg_", "function_call": "fc_", "reasoning": "rs_"}
# Items that only clients make, or that OpenAI alone understands. Codex gives each of them an ID.
_CLIENT_ITEM_IDS = {
    "message": "msg_", "function_call_output": "fco_", "custom_tool_call": "ctc_",
    "custom_tool_call_output": "ctco_", "additional_tools": "at_",
}
_PARSED_FIELDS = {"parsed", "parsed_arguments"}


def _sent_fields(value: dict, *, plain_text: bool = False) -> dict:
    # The SDK also serializes the objects it parsed and, from model_dump(), nulls.
    return {
        k: v for k, v in value.items()
        if v is not None and k not in _PARSED_FIELDS
        and not (plain_text and k in ("annotations", "logprobs") and v == [])
    }


def _replayed_item(item: Any, *, plain: bool) -> Any:
    kind = item.get("type") if isinstance(item, dict) else None
    if (
        not plain and isinstance(kind, str) and kind in _CLIENT_ITEM_IDS and item.get("role") != "assistant"
        and response_compaction.has_item_id(item.get("id"), _CLIENT_ITEM_IDS[kind])
    ):
        # Nothing is stored upstream, so no later request can refer to these.
        sent = {k: v for k, v in item.items() if k != "id"}
        if kind == "custom_tool_call" and sent.get("status") == "completed":
            del sent["status"]
        return sent
    prefix = _OUTPUT_ITEM_IDS.get(kind) if isinstance(kind, str) else None
    if (
        prefix is None
        or (plain and kind == "reasoning")
        or not response_compaction.has_item_id(item.get("id"), prefix)
        or (kind == "message" and item.get("role") != "assistant")
    ):
        return item
    sent = _sent_fields(item)
    if kind == "reasoning":
        if not sent.get("encrypted_content"):
            raise GatewayError(
                400, 'Replayed reasoning requires include=["reasoning.encrypted_content"] on every turn',
            )
        if sent.get("content") == []:
            del sent["content"]
        return sent
    # Nothing is stored upstream, so these items stand on their own text.
    del sent["id"]
    if plain and sent.get("status") == "completed":
        del sent["status"]
    if isinstance(content := sent.get("content"), list):
        sent["content"] = [
            _sent_fields(part, plain_text=plain) if isinstance(part, dict) else part for part in content
        ]
    return sent


def replay_output(value: Any, *, plain: bool = False) -> Any:
    """Copy input, reducing SDK ``response.output`` items to their stateless input form.

    ``plain`` also drops default output fields, for targets that refuse them, and leaves
    reasoning alone. Any other item is returned as is, for the validator to accept or refuse.
    """
    return [_replayed_item(item, plain=plain) for item in value] if isinstance(value, list) else value


def _encrypted_reasoning(item: dict) -> bool:
    summary = item.get("summary")
    return (
        not item.keys() - {"type", "id", "summary", "encrypted_content", "status"}
        and response_compaction.has_item_id(item.get("id"), "rs_")
        and isinstance(item.get("encrypted_content"), str) and bool(item["encrypted_content"].strip())
        and item.get("status", "completed") in ("completed", "incomplete", "in_progress")
        and isinstance(summary, list)
        and all(
            isinstance(part, dict) and part.keys() == {"type", "text"}
            and part["type"] == "summary_text" and isinstance(part["text"], str)
            for part in summary
        )
    )


def reasoning_text(value: Any) -> tuple[str, ...]:
    """The ciphertext and summaries of validated reasoning items, for prompt sizing."""
    if not isinstance(value, list):
        return ()
    return tuple(
        text for item in value if item.get("type") == "reasoning"
        for text in (item["encrypted_content"], *(part["text"] for part in item["summary"]))
    )


def _optional(value: dict, field: str, kind: type) -> bool:
    return value.get(field) is None or isinstance(value[field], kind)


def _client_tool(tool: Any) -> bool:
    """A function or custom tool that the client runs itself, with no field that changes who runs it."""
    if not isinstance(tool, dict) or not isinstance(tool.get("name"), str) or not _TOOL_NAME.fullmatch(tool["name"]):
        return False
    if not _optional(tool, "description", str):
        return False
    if tool.get("type") == "function":
        return (
            not tool.keys() - _FUNCTION_FIELDS and _optional(tool, "parameters", dict)
            and _optional(tool, "strict", bool) and _optional(tool, "output_schema", dict)
        )
    if tool.get("type") != "custom" or tool.keys() - _CUSTOM_FIELDS:
        return False
    layout = tool.get("format", {"type": "text"})
    return layout == {"type": "text"} or (
        isinstance(layout, dict) and layout.keys() == {"type", "syntax", "definition"}
        and layout["type"] == "grammar" and all(isinstance(value, str) for value in layout.values())
    )


def _openai_tool(tool: Any) -> bool:
    """A tool that only OpenAI itself accepts, apart from plain functions."""
    kind = tool.get("type") if isinstance(tool, dict) else None
    if kind == "namespace":
        return (
            tool.keys() == {"type", "name", "description", "tools"}
            and isinstance(tool["name"], str) and _TOOL_NAME.fullmatch(tool["name"]) is not None
            and isinstance(tool["description"], str)
            and isinstance(tool["tools"], list) and bool(tool["tools"]) and all(map(_client_tool, tool["tools"]))
        )
    if kind == "web_search":
        return not tool.keys() - _SEARCH_FIELDS
    return _client_tool(tool)


def _openai_item(item: dict) -> bool:
    """The input items of :data:`_CUSTOM_ITEMS`, after :func:`replay_output` took out their IDs."""
    kind = item["type"]
    if kind == "additional_tools":
        return (
            item.keys() == {"type", "role", "tools"} and item["role"] == "developer"
            and isinstance(item["tools"], list) and all(map(_openai_tool, item["tools"]))
        )
    if kind == "web_search_call":
        # An earlier search. It was charged when it ran.
        return (
            not item.keys() - {"type", "id", "status", "action"} and isinstance(item.get("action"), dict)
            and ("id" not in item or response_compaction.has_item_id(item["id"], "ws_"))
            and item.get("status") in ("completed", "failed")
        )
    if not isinstance(item.get("call_id"), str):
        return False
    if kind == "custom_tool_call_output":
        return item.keys() == {"type", "call_id", "output"} and (
            isinstance(item["output"], str) or _text_output_parts(item["output"], images=True)
        )
    return (
        not item.keys() - {"type", "call_id", "name", "input", "namespace"}
        and isinstance(item.get("name"), str) and isinstance(item.get("input"), str)
        and isinstance(item.get("namespace", ""), str)
    )


def _offered_tools(body: dict) -> list[dict]:
    """Every declared tool, wherever the validated request declares it."""
    items = body.get("input")
    added = [
        tool for item in (items if isinstance(items, list) else ())
        if item.get("type") == "additional_tools" for tool in item["tools"]
    ]
    return [*(body.get("tools") or ()), *added]


def has_hosted_tools(body: dict) -> bool:
    """Whether OpenAI may run a tool that it charges for by use."""
    return any(tool.get("type") in _HOSTED_TOOLS for tool in _offered_tools(body))


def _sized_item(item: dict) -> dict:
    kind, space = item.get("type"), item.get("namespace")
    if kind == "web_search_call":
        return {
            "type": "function_call", "call_id": item.get("id", ""), "name": kind,
            "arguments": json.dumps(item["action"], ensure_ascii=False, separators=(",", ":")),
        }
    if kind == "custom_tool_call_output":
        return {**item, "type": "function_call_output"}
    if kind == "custom_tool_call" or (kind == "function_call" and isinstance(space, str)):
        name = f"{space}.{item.get('name')}" if isinstance(space, str) else item.get("name")
        return {
            "type": "function_call", "call_id": item["call_id"], "name": name,
            "arguments": item["input"] if kind == "custom_tool_call" else item["arguments"],
        }
    return item


def sized_body(body: dict) -> dict:
    """``body`` with OpenAI's own tool shapes as plain functions and calls, for estimates only.

    Tools count wherever the request declares them.
    """
    items = body.get("input")
    if not isinstance(items, list) or not any(
        item.get("type") in _CUSTOM_ITEMS or "namespace" in item for item in items
    ):
        return body
    sized = {**body, "input": [_sized_item(item) for item in items if item.get("type") != "additional_tools"]}
    if tools := _offered_tools(body):
        sized["tools"] = tools
    return sized


def _assistant_refusal(item: dict, part: Any) -> bool:
    return (
        item.get("role") == "assistant" and isinstance(part, dict)
        and part.keys() == {"type", "refusal"} and part["type"] == "refusal"
        and isinstance(part["refusal"], str)
    )


def is_text_input(value: Any, *, allow_output_parts: bool, allow_reasoning: bool = False) -> bool:
    if isinstance(value, str):
        return True
    if not isinstance(value, list) or not value:
        return False
    for item in value:
        if allow_reasoning and isinstance(item, dict) and item.get("type") == "reasoning":
            if not _encrypted_reasoning(item):
                return False
            continue
        if not isinstance(item, dict) or ("id" in item and not (
            allow_output_parts and item.get("type") == "web_search_call"
        )):
            return False
        kind = item.get("type", "message")
        if allow_output_parts and isinstance(kind, str) and kind in _CUSTOM_ITEMS:
            if not _openai_item(item):
                return False
        elif kind in ("function_call", "function_call_output"):
            if not isinstance(item.get("call_id"), str):
                return False
            if kind == "function_call":
                if not isinstance(item.get("arguments"), str):
                    return False
            elif not isinstance(item.get("output"), str) and not (
                allow_output_parts and _text_output_parts(item.get("output"), images=True)
            ):
                return False
        elif kind == "message":
            if item.get("role") not in ("developer", "system", "user", "assistant"):
                return False
            content = item.get("content")
            if isinstance(content, str):
                continue
            if (
                not isinstance(content, list)
                or not content
                or any(
                    not isinstance(part, dict)
                    or part.get("type") not in ("input_text", "output_text")
                    or not isinstance(part.get("text"), str)
                    for part in content
                    if not (allow_output_parts and (
                        _assistant_refusal(item, part) or item["role"] == "user" and _image(part)
                    ))
                )
            ):
                return False
        else:
            return False
    return True


def _validate(body: dict, *, direct_openai: bool = False, allow_reasoning: bool = False) -> None:
    _validate_options(body, direct_openai=direct_openai)
    if not is_text_input(
        body.get("input"), allow_output_parts=direct_openai, allow_reasoning=allow_reasoning,
    ):
        raise GatewayError(400, UNSUPPORTED)


def _allowed_tools(choice: Any, tools: list[dict]) -> bool:
    """OpenAI's ToolChoiceAllowedParam, limited to functions declared in the same request."""
    if (
        not isinstance(choice, dict)
        or choice.keys() != {"type", "mode", "tools"}
        or choice["type"] != "allowed_tools"
        or choice["mode"] not in ("auto", "required")
        or not isinstance(choice["tools"], list)
        or not choice["tools"]
    ):
        return False
    declared = {
        name for tool in tools
        if tool["type"] == "function" and isinstance(name := tool.get("name"), str) and name.strip()
    }
    return all(
        isinstance(tool, dict) and tool.keys() == {"type", "name"} and tool["type"] == "function"
        and isinstance(tool["name"], str) and tool["name"] in declared
        for tool in choice["tools"]
    )


def _needs_storage(body: dict) -> bool:
    """Whether the request refers to something that only a stored response could provide."""
    items = body.get("input")
    return (
        body.get("store") is True or body.get("previous_response_id") is not None
        or isinstance(items, list) and any(isinstance(i, dict) and i.get("type") == "item_reference" for i in items)
    )


def _validate_options(body: dict, *, direct_openai: bool = False) -> None:
    if _needs_storage(body):
        raise GatewayError(400, NOT_STORED)
    allowed = _OPENAI_ALLOWED if direct_openai else _ALLOWED
    tools = body.get("tools", [])
    choice = body.get("tool_choice", "auto")
    if (
        body.keys() - allowed
        or not isinstance(body.get("prompt_cache_key", ""), str)
        or not isinstance(body.get("model"), str)
        or not body["model"].strip()
        or type(body.get("stream", False)) is not bool
        or body.get("store", False) is not False
        or body.get("background", False) is not False
        or body.get("service_tier", "default") != "default"
        or not isinstance(tools, list)
        or any(
            not isinstance(tool, dict)
            or (tool.get("type") != "function" and not (direct_openai and _openai_tool(tool)))
            for tool in tools
        )
        or not (
            choice in ("auto", "none", "required")
            or (isinstance(choice, dict) and choice.get("type") == "function")
            or (direct_openai and _allowed_tools(choice, tools))
        )
    ):
        raise GatewayError(400, UNSUPPORTED)


def without_client_metadata(body: dict) -> dict:
    """Drop the one top-level field that only Codex and its own service understand."""
    if _CLIENT_ONLY not in body:
        return body
    metadata = body[_CLIENT_ONLY]
    if metadata is not None and not (
        isinstance(metadata, dict) and all(isinstance(value, str) for value in metadata.values())
    ):
        raise GatewayError(400, UNSUPPORTED)
    return {k: v for k, v in body.items() if k != _CLIENT_ONLY}


def _encode(data: dict) -> bytes:
    return json.dumps(
        data, ensure_ascii=False, allow_nan=False, separators=(",", ":")
    ).encode()


def decode_input_tokens_json(raw: bytes) -> Any:
    return strict_json(raw)


def validate_input_tokens(body: dict) -> None:
    """Restrict counting to stateless inline text and its truncation policy."""
    _validate(body)
    error = "Unsupported OpenAI Responses input token count request"
    if (
        body.keys() - _INPUT_TOKENS_FIELDS
        or not isinstance(body.get("instructions", ""), str)
        or body.get("truncation", "disabled") not in ("auto", "disabled")
    ):
        raise GatewayError(400, error)
    if isinstance(body["input"], str):
        return
    for item in body["input"]:
        if item.get("type", "message") != "message" or item.keys() - {"type", "role", "content"}:
            raise GatewayError(400, error)
        content = item["content"]
        # Assistant history can use a plain string. Content arrays are limited
        # to inline input_text, which carries no citations or token annotations.
        if isinstance(content, list) and (
            item["role"] == "assistant" or not _text_output_parts(content)
        ):
            raise GatewayError(400, error)


def _validate_target(model: str, key: str) -> None:
    if not model or not key or not key.isascii() or not key.isprintable() or " " in key:
        raise GatewayError(400, "Invalid OpenAI Responses target")


def prepare_input_tokens(
    body: dict, *, model: str, key: str, timeout: float,
) -> Callable[[], Awaitable[PassthroughResult]]:
    """Validate and encode before admission. The prepared call sends only a count."""
    validate_input_tokens(body)
    _validate_target(model, key)
    try:
        content = _encode({**body, "model": model})
    except (TypeError, ValueError, RecursionError) as exc:
        raise GatewayError(400, "Invalid OpenAI Responses JSON") from exc
    return partial(_send_input_tokens, content, alias=body["model"], key=key, timeout=timeout)


async def _send_input_tokens(
    content: bytes, *, alias: str, key: str, timeout: float,
) -> PassthroughResult:
    response = await transport.send(
        _INPUT_TOKENS_URL,
        headers={
            "authorization": f"Bearer {key}",
            "content-type": "application/json",
            "accept": "application/json",
        },
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        data = decode_input_tokens_json(response.content)
    except (ValueError, RecursionError) as exc:
        raise GatewayError(502, "Invalid OpenAI input token count JSON", upstream=True) from exc
    if (
        not isinstance(data, dict)
        or data.keys() != {"object", "input_tokens"}
        or data["object"] != "response.input_tokens"
        or type(data["input_tokens"]) is not int
        or data["input_tokens"] < 0
    ):
        raise GatewayError(502, "Invalid OpenAI input token count", upstream=True)
    return PassthroughResult(
        status_code=response.status_code,
        headers=dict(response.headers),
        json_body=data,
        served_model=alias,
    )


@dataclass(frozen=True, slots=True)
class PreparedWindow:
    """A validated compaction or continuation, with the wire request and opaque text to size."""

    request: dict = field(repr=False)
    encrypted: tuple[str, ...] = field(repr=False)
    send: Callable[[], Awaitable[PassthroughResult]] = field(repr=False)


def prepare_compact(body: dict, *, model: str, key: str, timeout: float) -> PreparedWindow:
    """Validate and encode one stateless compaction before admission."""
    _validate_target(model, key)
    try:
        request = response_compaction.prepare_body(body, model=model)
        content = _encode(request)
    except (TypeError, ValueError, RecursionError):
        raise GatewayError(400, "Unsupported OpenAI compaction request") from None
    encrypted = response_compaction.encrypted_values(request["input"])
    return PreparedWindow(request, encrypted, partial(
        _send_compact, content, alias=body["model"], key=key, timeout=timeout, encrypted=encrypted,
    ))


async def _send_compact(
    content: bytes, *, alias: str, key: str, timeout: float, encrypted: tuple[str, ...],
) -> PassthroughResult:
    try:
        response = await transport.send(
            _COMPACT_URL,
            headers={
                "authorization": f"Bearer {key}",
                "content-type": "application/json",
                "accept": "application/json",
            },
            content=content,
            timeout=timeout,
            secrets=(key,),
        )
    except NativeHTTPError as exc:
        if not encrypted:
            raise
        raise response_compaction.withhold_http_error(exc, encrypted) from None
    try:
        data = strict_json(response.content)
        response_compaction.validate_output(data)
        if data.get("error") is not None:
            raise ValueError
    except (ValueError, RecursionError):
        # Decoder errors retain the document. Never chain one that holds the window.
        raise UnusableReply("Invalid OpenAI compaction response") from None
    if "model" in data:
        data["model"] = alias
    return PassthroughResult(
        status_code=response.status_code,
        headers=dict(response.headers),
        json_body=data,
        served_model=alias,
    )


def prepare_continuation(body: dict, *, model: str, key: str, timeout: float) -> PreparedWindow:
    """Validate and encode one text turn that replays a compacted window."""
    _validate_options(body)
    try:
        request = {**response_compaction.prepare_continuation(body), "model": model}
        content = _encode(request)
    except (TypeError, ValueError, RecursionError):
        raise GatewayError(400, "Unsupported OpenAI compaction continuation") from None
    encrypted = response_compaction.encrypted_values(request["input"])
    return PreparedWindow(request, encrypted, partial(
        _send_continuation, content, body["model"], body.get("stream", False), model=model, key=key,
        timeout=timeout, encrypted=encrypted,
    ))


async def _send_continuation(
    content: bytes, alias: str, stream: bool, *, model: str, key: str, timeout: float,
    encrypted: tuple[str, ...], message: str = response_compaction.COMPACTION_ERROR,
) -> PassthroughResult:
    try:
        result = await _send_encoded(
            _URL, content, alias, stream, model=model, key=key, timeout=timeout,
            stream_type=partial(_ContinuationStream, encrypted=encrypted, message=message),
        )
    except NativeHTTPError as exc:
        raise response_compaction.withhold_http_error(exc, encrypted, message) from None
    if result.chunks is None and _failed(result.json_body):
        response_compaction.withhold_diagnostics(result.json_body, encrypted, message)
    return result


def _failed(response: dict) -> bool:
    return response.get("status") == "failed" or response.get("error") is not None


def _failed_event(event: dict) -> bool:
    return (
        event.get("type") in ("error", "response.error", "response.failed")
        or event.get("error") is not None
    )


def _mask_error(value, secrets):
    if isinstance(value, dict):
        return {k: _mask_error(v, secrets) for k, v in value.items()}
    if isinstance(value, list):
        return [_mask_error(v, secrets) for v in value]
    return errors.mask(value, secrets) if isinstance(value, str) else value


def _rewrite(
    response: dict, alias: str, secrets: tuple[str, ...], *, failed_event: bool = False,
) -> None:
    if "model" in response:
        response["model"] = alias
    if failed_event or _failed(response):
        # Failed replies can put diagnostics next to the error (including in
        # response.metadata). Keep only validated protocol strings and the
        # rewritten alias exempt from redaction.
        for field, value in response.items():
            if field == "model" or (field == "object" and value == "response"):
                continue
            if field == "status" and value in ("failed", "completed", "incomplete", "in_progress"):
                continue
            response[field] = _mask_error(value, secrets)


class _ResponsesStream:
    """Preserve non-data SSE fields, comments and unmodified deltas across network splits."""

    def __init__(self, alias: str, secrets: tuple[str, ...]):
        self.events = SseEvents()
        self.alias = alias
        self.secrets = secrets

    def feed(self, chunk: bytes) -> bytes:
        return each_event(self.events.feed(chunk), self._frame)

    def finish(self) -> bytes:
        tail = self.events.finish()
        return self._frame(tail) if tail else b""

    def _frame(self, frame: SseFrame) -> bytes:
        if frame.done or not frame.data:
            return frame.raw
        event = frame.event
        if event is None:
            raise UnusableReply("Invalid OpenAI Responses stream event")
        kind = event.get("type")
        response = event.get("response")
        failed = _failed_event(event)
        if isinstance(response, dict):
            _rewrite(response, self.alias, self.secrets, failed_event=failed)
        elif kind in _TERMINAL:
            raise UnusableReply("Missing terminal OpenAI response")
        if failed:
            # A short deployment name can also be part of "response.failed".
            # Preserve protocol fields and the public alias on terminal frames.
            event = {
                k: v if k == "type" or (k == "response" and isinstance(v, dict))
                else _mask_error(v, self.secrets)
                for k, v in event.items()
            }
        elif not isinstance(response, dict):
            return frame.raw
        lines = []
        replaced = False
        for line in frame.raw.splitlines(keepends=True):
            if not line.startswith(b"data:"):
                lines.append(line)
            elif not replaced:
                ending = line[len(line.rstrip(b"\r\n")) :]
                lines.append(b"data: " + _encode(event) + ending)
                replaced = True
        return b"".join(lines)


class _ContinuationStream(_ResponsesStream):
    """Withhold provider diagnostics that could quote encrypted input."""

    def __init__(self, alias: str, secrets: tuple[str, ...], *, encrypted: tuple[str, ...], message: str):
        super().__init__(alias, secrets)
        self.encrypted = encrypted
        self.message = message

    def _frame(self, frame: SseFrame) -> bytes:
        event = None if frame.done or not frame.data else frame.event
        if event is not None:
            response = event.get("response")
            if _failed_event(event) or (isinstance(response, dict) and _failed(response)):
                # The base class serializes this same decoded event.
                response_compaction.withhold_diagnostics(event, self.encrypted, self.message)
        return super()._frame(frame)


# Unprefixed Responses entries with use_openai_responses_path in LiteLLM 1.105.1.
MANTLE_MODELS = frozenset(
    {
        "openai.gpt-5.6-sol",
        "openai.gpt-5.6-terra",
        "openai.gpt-5.6-cyber",
        "openai.gpt-daybreak-blue-5.6-sol",
        "openai.gpt-5.6-luna",
        "openai.gpt-6-astra",
        "openai.gpt-6-sol",
        "openai.gpt-6-luna",
        "openai.gpt-5.5",
        "openai.gpt-5.4",
        "openai.gpt-6.1-sol",
    }
)


def _mantle_url(model: str, region: str) -> str:
    if model not in MANTLE_MODELS or not re.fullmatch(
        r"[a-z]{2}(?:-[a-z]+){1,3}-[0-9]+", region
    ):
        raise GatewayError(400, "Invalid Mantle target")
    return f"https://bedrock-mantle.{region}.api.aws/openai/v1/responses"


async def send_mantle(
    body: dict, *, model: str, key: str, timeout: float, region: str
) -> PassthroughResult:
    return await _send(_mantle_url(model, region), body, model=model, key=key, timeout=timeout)


async def send_openrouter(
    body: dict, *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Use the resolved OpenRouter model ID and the shared stateless allowlist."""
    # LiteLLM 1.105.1 llms/openrouter/responses inherits the OpenAI wire format.
    return await _send(
        _STATELESS_URLS["openrouter"],
        body,
        model=model,
        key=key,
        timeout=timeout,
    )


async def send_xai(
    body: dict, *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Use xAI's OpenAI-compatible wire format for text and local functions."""
    # LiteLLM 1.105.1 llms/xai/responses adapts hosted tools and drops metadata.
    # The shared stateless validator rejects both before sending the request.
    return await _send(
        _STATELESS_URLS["xai"], body, model=model, key=key, timeout=timeout
    )


async def send_responses(
    body: dict, *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Send a stateless Responses request. The caller supplies the resolved upstream model and key."""
    return await _send(_URL, body, model=model, key=key, timeout=timeout)


def _encode_request(
    body: dict, model: str, *, direct_openai: bool, allow_reasoning: bool = False,
) -> bytes:
    _validate(body, direct_openai=direct_openai, allow_reasoning=allow_reasoning)
    try:
        return _encode({**body, "model": model, "store": False})
    except (TypeError, ValueError, RecursionError) as exc:
        raise GatewayError(400, "Invalid OpenAI Responses JSON") from exc


def prepare_stateless(body: dict, *, family: str, model: str, allow_reasoning: bool = False):
    """Validate and encode once, then bind credentials and region at dispatch."""
    direct = family == "openai"
    content = _encode_request(body, model, direct_openai=direct, allow_reasoning=direct and allow_reasoning)
    alias, stream = body["model"], body.get("stream", False)
    encrypted = ()
    if direct and allow_reasoning and isinstance(body["input"], list):
        encrypted = tuple(item["encrypted_content"] for item in body["input"] if item.get("type") == "reasoning")

    def send(selected):
        if encrypted:
            return _send_continuation(
                content, alias, stream, model=model, key=selected.key, timeout=selected.timeout,
                encrypted=encrypted, message="OpenAI could not continue the conversation",
            )
        url = (
            _mantle_url(model, dict(selected.destination)["region"])
            if family == "bedrock_mantle" else _STATELESS_URLS[family]
        )
        return _send_encoded(url, content, alias, stream, model=model, key=selected.key, timeout=selected.timeout)

    return send


async def _send(
    url: str,
    body: dict,
    *,
    model: str,
    key: str,
    timeout: float,
    api_key_header: str = "authorization",
    stream_type: type[_ResponsesStream] = _ResponsesStream,
    private_target: tuple[str, ...] = (),
) -> PassthroughResult:
    content = _encode_request(body, model, direct_openai=url == _URL)
    return await _send_encoded(
        url, content, body["model"], body.get("stream", False), model=model, key=key, timeout=timeout,
        api_key_header=api_key_header, stream_type=stream_type, private_target=private_target,
    )


async def _send_encoded(
    url: str,
    content: bytes,
    alias: str,
    stream: bool,
    *,
    model: str,
    key: str,
    timeout: float,
    api_key_header: str = "authorization",
    stream_type: Callable[[str, tuple[str, ...]], _ResponsesStream] = _ResponsesStream,
    private_target: tuple[str, ...] = (),
) -> PassthroughResult:
    _validate_target(model, key)
    headers = {
        api_key_header: f"Bearer {key}" if api_key_header == "authorization" else key,
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    secrets = (key, *private_target)
    if stream:
        opened = await transport.open_stream(
            url,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=secrets,
            translate=stream_type(alias, secrets),
        )
        return PassthroughResult(
            status_code=opened.response.status_code,
            headers=dict(opened.response.headers),
            chunks=opened,
            native_openai_responses=url == _URL,
            admission_limit_bytes=65536 + len(content),
            served_model=alias,
        )
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=secrets
    )
    try:
        data = decode_usage_response(response, PATH_RESPONSES)
    except ValueError as exc:
        raise errors.rejected_reply(response, "Invalid OpenAI Responses JSON") from exc
    if not isinstance(data, dict) or data.get("object") != "response":
        raise errors.rejected_reply(response, "Invalid OpenAI Responses object")
    _rewrite(data, alias, secrets)
    return PassthroughResult(
        status_code=response.status_code,
        headers=dict(response.headers),
        json_body=data,
        served_model=alias,
    )
