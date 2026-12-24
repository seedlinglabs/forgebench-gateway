"""Direct text, image and function chat via Anthropic Messages.

Mappings checked against LiteLLM 1.105.1 llms/anthropic/chat/transformation.py
and litellm_core_utils/core_helpers.py. Use the pinned catalog for default output limits.
Unknown models retain the reference fallback.
"""

import base64
import json
import re
import time
from typing import Any
from urllib.parse import urlsplit

from ..gateway_core.errors import GatewayError, UnusableReply
from ..gateway_core.results import PATH_MESSAGES, GatewayCompletion, GatewayStream
from . import anthropic_messages, transport
from .errors import mask, raise_reported_error, stream_error
from .openai_chat import replay_message
from .streams import NativeUsageEvidence, SseEvents
from .strict_schema import closed_object_schema
from .usage import anthropic_usage

_OUTPUT_LIMITS = {
    "claude-fable-5": 128000,
    "claude-fable-5-1": 128000,
    "claude-haiku-4-5": 64000,
    "claude-haiku-4-5-20251001": 64000,
    "claude-mythos-5": 128000,
    "claude-mythos-5-1": 128000,
    "claude-mythos-preview": 128000,
    "claude-opus-4-5": 64000,
    "claude-opus-4-5-20251101": 64000,
    "claude-opus-4-6": 128000,
    "claude-opus-4-6-20260205": 128000,
    "claude-opus-4-7": 128000,
    "claude-opus-4-7-20260416": 128000,
    "claude-opus-4-8": 128000,
    "claude-opus-5": 128000,
    "claude-opus-5-5": 128000,
    "claude-sonnet-4-5": 64000,
    "claude-sonnet-4-5-20250929": 64000,
    "claude-sonnet-4-6": 128000,
    "claude-sonnet-5": 128000,
    "claude-sonnet-5-5": 128000,
}
# All entries in this pinned catalog also advertise native structured output, a
# capability that Anthropic defines to cover both JSON output and strict tools.
_SCHEMA_MODELS = frozenset(_OUTPUT_LIMITS)


def with_limit(body, model):
    if "max_tokens" in body or "max_completion_tokens" in body:
        return body
    return {**body, "max_tokens": _OUTPUT_LIMITS.get(model, 4096)}


_FIELDS = {
    "model",
    "messages",
    "stream",
    "stream_options",
    "n",
    "temperature",
    "top_p",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
}
_REASONS = {
    "end_turn": "stop",
    "stop_sequence": "stop",
    "max_tokens": "length",
    "model_context_window_exceeded": "length",
    "tool_use": "tool_calls",
    "refusal": "content_filter",
}
_THINKING = ("thinking", "redacted_thinking")
_IMAGE_TYPES = frozenset({"image/jpeg", "image/png", "image/gif", "image/webp"})
_INVALID = (KeyError, TypeError, ValueError, AttributeError, RecursionError)


def _require(condition):
    if not condition:
        raise ValueError


def _name(value):
    _require(isinstance(value, str) and re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", value))
    return value


def _id(value):
    _require(isinstance(value, str) and anthropic_messages._valid_tool_use_id(value))
    return value


def _content(content, *, images=False, documents=False):
    if isinstance(content, str):
        content = [{"type": "text", "text": content}]
    _require(isinstance(content, list) and content)
    blocks = []
    for part in content:
        if images and part["type"] == "image_url":
            blocks.append(_image(part))
        elif documents and part["type"] == "file":
            blocks.append(_pdf(part))
        else:
            _require(part.keys() == {"type", "text"} and part["type"] == "text")
            _require(isinstance(part["text"], str) and part["text"].strip())
            blocks.append(part)
    return blocks


def _pdf(part):
    """Translate an inline user document. A filename is client metadata only."""
    _require(part.keys() == {"type", "file"})
    file = part["file"]
    _require(not file.keys() - {"filename", "file_data"})
    if "filename" in file:
        _require(isinstance(file["filename"], str) and file["filename"].strip())
    header, _, data = file["file_data"].partition(",")
    _require(header == "data:application/pdf;base64" and len(data) <= 10 * 1024 * 1024)
    _require(base64.b64decode(data, validate=True).startswith(b"%PDF-"))
    return {"type": "document", "source": {"type": "base64", "media_type": "application/pdf", "data": data}}


def _image(part):
    """Convert an image_url part. Anthropic fetches HTTPS URLs, never the gateway."""
    _require(part.keys() == {"type", "image_url"})
    image = part["image_url"]
    _require(not image.keys() - {"url", "detail"} and image.get("detail", "auto") == "auto")
    url = image["url"]
    if url.startswith("data:"):
        header, _, data = url.partition(",")
        media_type = header.removeprefix("data:").removesuffix(";base64")
        _require(header.endswith(";base64") and media_type in _IMAGE_TYPES)
        _require(len(data) <= 10 * 1024 * 1024 and base64.b64decode(data, validate=True))
        source = {"type": "base64", "media_type": media_type, "data": data}
    else:
        address = urlsplit(url)
        _require(address.scheme == "https" and address.hostname and "@" not in address.netloc)
        _require(url.isprintable() and " " not in url and "\\" not in url)
        _require(not address.netloc.endswith(":") and address.port != 0)
        source = {"type": "url", "url": url}
    return {"type": "image", "source": source}


def _history(messages, *, direct=False):
    _require(isinstance(messages, list))
    system, history, pending = [], [], {}
    for msg in messages:
        role = msg["role"]
        if role == "tool":
            name = pending.pop(msg["tool_call_id"])
            _require(msg.keys() - {"name"} == {"role", "content", "tool_call_id"})
            if "name" in msg:
                _require(direct and msg["name"] == name)
            content = msg["content"]
            blocks = [
                {
                    "type": "tool_result",
                    "tool_use_id": msg["tool_call_id"],
                    "content": content if isinstance(content, str) else _content(content, images=direct),
                }
            ]
            role = "user"
        else:
            _require(not pending)
            if role in ("system", "developer"):
                _require(not history and msg.keys() == {"role", "content"})
                system.extend(_content(msg["content"]))
                continue
            _require(role == "user" or (role == "assistant" and history))
            if direct and role == "assistant":
                msg = replay_message(msg)
            if "tool_calls" in msg:
                _require(
                    role == "assistant"
                    and not msg.keys() - {"role", "content", "tool_calls"}
                )
                blocks = (
                    [] if msg.get("content") in (None, "") else _content(msg["content"])
                )
                calls = msg["tool_calls"]
                _require(isinstance(calls, list) and calls)
                for call in calls:
                    _require(
                        call.keys() == {"type", "id", "function"}
                        and call["type"] == "function"
                    )
                    call_id = _id(call["id"])
                    _require(call_id not in pending)
                    fn = call["function"]
                    _require(
                        fn.keys() == {"name", "arguments"}
                        and isinstance(fn["arguments"], str)
                    )
                    pending[call_id] = _name(fn["name"])
                    args = json.loads(fn["arguments"])
                    _require(isinstance(args, dict))
                    blocks.append(
                        {
                            "type": "tool_use",
                            "id": call_id,
                            "name": pending[call_id],
                            "input": args,
                        }
                    )
            else:
                _require(msg.keys() == {"role", "content"})
                # Only direct user messages can carry images and documents.
                media = direct and role == "user"
                blocks = _content(msg["content"], images=media, documents=media)
        if history and history[-1]["role"] == role:
            history[-1]["content"].extend(blocks)
        else:
            history.append({"role": role, "content": blocks})
    _require(history and not pending)
    return history, system


def _closed_schema(schema, model):
    _require(
        model in _SCHEMA_MODELS
        and schema.get("type") == "object"
        and schema.get("additionalProperties") is False
    )
    return schema


def _tools(body, request, *, allow_strict=False):
    tools = body["tools"]
    _require(isinstance(tools, list) and tools)
    names = set()
    request["tools"] = []
    for tool in tools:
        _require(tool.keys() == {"type", "function"} and tool["type"] == "function")
        fn = tool["function"]
        _require(not fn.keys() - {"name", "parameters", "description", "strict"})
        _require(allow_strict or "strict" not in fn)
        name = _name(fn["name"])
        _require(name not in names)
        names.add(name)
        schema = fn.get("parameters", {"type": "object", "properties": {}})
        _require(
            schema.get("type") == "object"
            and isinstance(schema.get("properties", {}), dict)
        )
        spec = {"type": "custom", "name": name, "input_schema": schema}
        if "description" in fn:
            _require(isinstance(fn["description"], str))
            spec["description"] = fn["description"]
        strict = fn.get("strict")
        _require(strict is None or type(strict) is bool)
        if strict:  # False and null are the default in both APIs.
            _closed_schema(schema, request["model"])
            spec["strict"] = True
        request["tools"].append(spec)
    if "tool_choice" not in body and "parallel_tool_calls" not in body:
        return
    choice = body.get("tool_choice", "auto")
    if choice in ("auto", "none", "required"):
        native = {"type": "any" if choice == "required" else choice}
    else:
        _require(choice.keys() == {"type", "function"} and choice["type"] == "function")
        fn = choice["function"]
        _require(fn.keys() == {"name"} and fn["name"] in names)
        native = {"type": "tool", "name": fn["name"]}
    if "parallel_tool_calls" in body:
        _require(type(body["parallel_tool_calls"]) is bool)
        if choice != "none":
            native["disable_parallel_tool_use"] = not body["parallel_tool_calls"]
    request["tool_choice"] = native


def _request(body, model, *, direct=False):
    _require(isinstance(model, str) and re.fullmatch(r"claude-[a-zA-Z0-9._-]+", model))
    _require(
        not body.keys() - _FIELDS
        and isinstance(body["model"], str)
        and body["model"].strip()
    )
    _require(type(body.get("n", 1)) is int and body.get("n", 1) == 1)
    stream = body.get("stream", False)
    _require(type(stream) is bool)
    if "stream_options" in body:
        opts = body["stream_options"]
        _require(
            stream
            and not opts.keys() - {"include_usage"}
            and type(opts.get("include_usage", True)) is bool
        )
    _require(not {"max_tokens", "max_completion_tokens"} <= body.keys())
    limit = with_limit(body, model).get("max_tokens", body.get("max_completion_tokens"))
    _require(type(limit) is int and limit > 0)
    messages, system = _history(body["messages"], direct=direct)
    request = {"model": model, "messages": messages, "max_tokens": limit}
    if stream:
        request["stream"] = True
    if system:
        request["system"] = system
    if body.keys() & {"tools", "tool_choice", "parallel_tool_calls"}:
        _tools(body, request, allow_strict=direct)
    for field in ("temperature", "top_p"):
        if field in body:
            value = body[field]
            _require(type(value) in (int, float) and 0 <= value <= 1)
            request[field] = value
    if "stop" in body:
        stop = body["stop"]
        stops = [stop] if isinstance(stop, str) else stop
        _require(isinstance(stops, list) and 1 <= len(stops) <= 4)
        _require(all(isinstance(s, str) and s.strip() for s in stops))
        request["stop_sequences"] = stops
    return request


def _output_format(fmt, model):
    if fmt == {"type": "text"}:
        return None
    _require(model in _SCHEMA_MODELS)
    return {"type": "json_schema", "schema": closed_object_schema(fmt)}


def direct_request(body, model):
    """Apply the standalone Chat extensions before encoding a Messages request."""
    if body.get("tool_choice") in ({"type": "required"}, {"type": "any"}):
        body = {**body, "tool_choice": "required"}
    output = None
    if "response_format" in body:
        output = _output_format(body["response_format"], model)
        body = {k: v for k, v in body.items() if k != "response_format"}
    request = _request(body, model, direct=True)
    if output is not None:
        request["output_config"] = {"format": output}
    return request


def _encode(body, model):
    return anthropic_messages._encode(_request(body, model))


def _usage(raw):
    counts = (
        raw["input_tokens"],
        raw["output_tokens"],
        raw.get("cache_read_input_tokens", 0),
        raw.get("cache_creation_input_tokens", 0),
    )
    _require(all(type(count) is int and count >= 0 for count in counts))
    return anthropic_usage({"usage": raw}) or {
        "prompt_tokens": 0,
        "completion_tokens": 0,
        "total_tokens": 0,
    }


def _call(block, arguments):
    return {
        "id": _id(block["id"]),
        "type": "function",
        "function": {"name": _name(block["name"]), "arguments": arguments},
    }


def _check_thinking(block, *, streaming=False):
    """Validate a private reasoning block. Callers discard its contents."""
    if block["type"] == "redacted_thinking":
        _require(isinstance(block["data"], str))
    else:
        _require(isinstance(block["thinking"], str))
        # In a stream the signature can arrive in a separate delta.
        if not streaming or "signature" in block:
            _require(isinstance(block["signature"], str))


def _response(data, alias, *, hide_thinking=False):
    text, calls = [], []
    _require(
        isinstance(data["content"], list) and isinstance(data["id"], str) and data["id"]
    )
    for block in data["content"]:
        if block["type"] == "text":
            _require(isinstance(block["text"], str))
            text.append(block["text"])
        elif hide_thinking and block["type"] in _THINKING:
            _check_thinking(block)
        else:
            _require(block["type"] == "tool_use" and isinstance(block["input"], dict))
            calls.append(_call(block, json.dumps(block["input"], allow_nan=False)))
    reason = _REASONS[data["stop_reason"]]
    _require(reason != "tool_calls" or calls)
    message = {"role": "assistant", "content": "".join(text) if text else None}
    if calls:
        message["tool_calls"] = calls
    return {
        "id": data["id"],
        "object": "chat.completion",
        "created": int(time.time()),
        "model": alias,
        "choices": [{"index": 0, "message": message, "finish_reason": reason}],
        "usage": _usage(data["usage"]),
    }


class _Stream:
    def __init__(self, alias, key, include_usage, *, hide_thinking=False):
        self.key = key
        self.hide_thinking = hide_thinking
        self.include_usage = include_usage
        self.events = SseEvents()
        self.base = {
            "object": "chat.completion.chunk",
            "created": int(time.time()),
            "model": alias,
        }
        self.usage = {}
        self.index = self.calls = 0
        self.block = self.reason = None
        self.stopped = False

    def _emit(self, **fields):
        return b"data: " + anthropic_messages._encode({**self.base, **fields}) + b"\n\n"

    def _delta(self, **delta):
        return self._emit(
            choices=[{"index": 0, "delta": delta, "finish_reason": self.reason}]
        )

    def _event(self, frame):
        if not frame.data:
            return b""
        event = frame.event
        kind = event["type"]
        if kind == "error":
            error = event["error"]
            status = {
                "overloaded_error": 529,
                "rate_limit_error": 429,
                "invalid_request_error": 400,
                "authentication_error": 401,
                "permission_error": 403,
            }.get(error.get("type"), 502)
            raise stream_error(
                status,
                mask(
                    str(error.get("message") or "Anthropic stream error"), (self.key,)
                ),
            )
        if kind == "ping":
            return b""
        _require(not self.stopped)
        if kind == "message_start":
            message = event["message"]
            _require(
                "id" not in self.base
                and isinstance(message["id"], str)
                and message["id"]
            )
            self.base["id"] = message["id"]
            self.usage = message["usage"]
            _require(isinstance(self.usage, dict))
            return self._delta(role="assistant")
        _require("id" in self.base)
        if kind == "message_stop":
            _require(self.reason)
            self.stopped = True
            return b""
        _require(not self.reason)
        if kind == "message_delta":
            _require(self.block is None and isinstance(event.get("usage", {}), dict))
            self.usage.update(event.get("usage", {}))
            self.reason = _REASONS[event["delta"]["stop_reason"]]
            _require(self.reason != "tool_calls" or self.calls)
            return self._delta()
        _require(type(event["index"]) is int and event["index"] == self.index)
        if kind == "content_block_start":
            _require(self.block is None)
            block = event["content_block"]
            self.block = block["type"]
            if self.block == "text":
                _require(isinstance(block["text"], str))
                return self._delta(content=block["text"]) if block["text"] else b""
            if self.hide_thinking and self.block in _THINKING:
                _check_thinking(block, streaming=True)
                return b""
            _require(self.block == "tool_use" and block.get("input", {}) == {})
            self.calls += 1
            self.has_args = False
            return self._delta(
                tool_calls=[{"index": self.calls - 1, **_call(block, "")}]
            )
        _require(self.block)
        if kind == "content_block_stop":
            empty = self.block == "tool_use" and not self.has_args
            self.block = None
            self.index += 1
            return self._arguments("{}") if empty else b""
        _require(kind == "content_block_delta")
        delta = event["delta"]
        if self.block == "text":
            _require(delta["type"] == "text_delta" and isinstance(delta["text"], str))
            return self._delta(content=delta["text"])
        if self.block == "thinking":
            if delta["type"] == "signature_delta":
                _require(isinstance(delta["signature"], str))
                self.block = "signed_thinking"  # The signature is the last delta.
            else:
                _require(
                    delta["type"] == "thinking_delta"
                    and isinstance(delta["thinking"], str)
                )
            return b""
        _require(
            self.block == "tool_use"
            and delta["type"] == "input_json_delta"
            and isinstance(delta["partial_json"], str)
        )
        self.has_args |= bool(delta["partial_json"])
        return self._arguments(delta["partial_json"])

    def _arguments(self, fragment):
        return self._delta(
            tool_calls=[{"index": self.calls - 1, "function": {"arguments": fragment}}]
        )

    def feed(self, chunk):
        try:
            return b"".join(self._event(frame) for frame in self.events.feed(chunk))
        except _INVALID as exc:
            raise UnusableReply("Invalid Anthropic stream") from exc

    def finish(self):
        try:
            tail = self.events.finish()
            out = self._event(tail) if tail else b""
            _require(self.stopped)
            if self.include_usage:
                out += self._emit(choices=[], usage=_usage(self.usage))
            return out + b"data: [DONE]\n\n"
        except _INVALID as exc:
            raise UnusableReply("Invalid or incomplete Anthropic stream") from exc


def _count(value):
    return type(value) is int and value >= 0


def _valid_snapshot(usage):
    if not all(_count(usage.get(name, 0)) for name in (
        "input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens",
        "output_tokens",
    )):
        return False
    if "cache_creation" not in usage:
        return True
    details = usage["cache_creation"]
    if not isinstance(details, dict):
        return False
    short = details.get("ephemeral_5m_input_tokens", 0)
    long = details.get("ephemeral_1h_input_tokens", 0)
    return (
        _count(short) and _count(long)
        and short + long == usage.get("cache_creation_input_tokens", 0)
    )


class _VerifiedClaudeStream(_Stream, NativeUsageEvidence):
    """Verify native snapshots before the public translator merges them."""

    def __init__(self, alias, key, include_usage, *, hide_thinking=False):
        super().__init__(alias, key, include_usage, hide_thinking=hide_thinking)
        self._clean = True
        self._final = False

    @property
    def usage_final(self) -> bool:
        return self._final

    @property
    def private_usage(self):
        # include_usage governs client visibility, independent of accounting.
        if self._final and not self.include_usage:
            return _usage(self.usage)
        return None

    def _event(self, frame):
        if self.stopped and frame.raw.strip():
            self._clean = False
        kind = None
        if frame.data:
            event = frame.event or {}
            kind = event.get("type")
            if "error" in event or ("usage" in event and kind != "message_delta"):
                self._clean = False
            if kind == "message_delta":
                delta = event.get("usage", {})
                self._clean = (
                    self._clean
                    and isinstance(delta, dict)
                    and _valid_snapshot(delta)
                    and _count(delta.get("output_tokens"))
                    and delta["output_tokens"] >= self.usage.get("output_tokens", 0)
                    and all(
                        key not in delta or delta[key] == self.usage.get(key, default)
                        for key, default in (
                            ("input_tokens", None),
                            ("cache_read_input_tokens", 0),
                            ("cache_creation_input_tokens", 0),
                            ("cache_creation", None),
                        )
                    )
                )
        out = super()._event(frame)
        if kind == "message_start":
            self._clean = (
                self._clean and _count(self.usage.get("input_tokens"))
                and _valid_snapshot(self.usage)
            )
        return out

    def feed(self, chunk):
        self._final = False
        try:
            return super().feed(chunk)
        except Exception:
            self._clean = False
            raise

    def finish(self):
        # The public translator accepts an unterminated last event. It cannot
        # establish final usage, even when its JSON happens to be complete.
        complete = self.stopped
        self._final = False
        try:
            out = super().finish()
            self._final = complete and self._clean
            return out
        finally:
            self._clean = False


async def send_chat(
    body: dict[str, Any], *, model: str, key: str, timeout: float
) -> GatewayCompletion | GatewayStream:
    try:
        _require(
            isinstance(key, str)
            and re.fullmatch(r"[!-~]+", key)
            and not key.startswith(anthropic_messages._OAUTH_PREFIX)
        )
        request = direct_request(body, model)
        content = anthropic_messages._encode(request)
    except _INVALID as exc:
        raise GatewayError(
            400, "Invalid or unsupported Anthropic chat request"
        ) from exc

    alias = body["model"]
    url = anthropic_messages.API_BASE + PATH_MESSAGES
    headers = anthropic_messages._headers({}, key, messages_body=request)
    return await _send_messages(
        body, alias, key, timeout, url, headers, content,
        verify_usage=True, hide_thinking=True,
    )


async def _send_messages(
    body, alias, key, timeout, url, headers, content, *,
    verify_usage=False, hide_thinking=False,
):
    if body.get("stream"):
        stream_type = _VerifiedClaudeStream if verify_usage else _Stream
        translator = stream_type(
            alias, key, body.get("stream_options", {}).get("include_usage", True),
            hide_thinking=hide_thinking,
        )
        opened = await transport.open_stream(
            url,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=(key,),
            translate=translator,
        )
        return GatewayStream(
            chunks=opened,
            served_model=alias,
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    try:
        data = response.json()
        raise_reported_error(data, "Invalid Anthropic response")
        result = _response(data, alias, hide_thinking=hide_thinking)
    except _INVALID as exc:
        raise UnusableReply("Invalid Anthropic response") from exc
    return GatewayCompletion(
        body=result,
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
