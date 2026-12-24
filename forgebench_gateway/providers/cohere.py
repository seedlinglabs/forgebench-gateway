"""Cohere v2 text chat. Field mappings follow LiteLLM 1.105.1 cohere/chat/v2_transformation."""

import json
import re
import time
from typing import Any

from ..gateway_core.errors import GatewayError, UnusableReply
from ..gateway_core.results import GatewayCompletion, GatewayStream
from . import errors, transport
from .streams import SseEvents
from ..sse_frame import SseFrame

_URL = "https://api.cohere.com/v2/chat"
_NUMERIC = {"temperature", "top_p", "frequency_penalty", "presence_penalty"}
_ALLOWED = _NUMERIC | {
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "stop",
    "seed",
    "n",
}
_REASONS = {"COMPLETE": "stop", "STOP_SEQUENCE": "stop", "MAX_TOKENS": "length"}
_INVALID = (KeyError, TypeError, ValueError, AttributeError, RecursionError)


def _encode(body: dict[str, Any], model: str, stream: bool) -> bytes:
    invalid = GatewayError(400, "Invalid or unsupported Cohere chat request")
    if body.keys() - _ALLOWED or type(stream) is not bool:
        raise invalid
    if type(body.get("n", 1)) is not int or body.get("n", 1) != 1:
        raise invalid
    options = body.get("stream_options")
    if options is not None and (
        not stream
        or not isinstance(options, dict)
        or options.keys() - {"include_usage"}
        or type(options.get("include_usage", True)) is not bool
    ):
        raise invalid
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        raise invalid
    for message in messages:
        if (
            not isinstance(message, dict)
            or message.keys() != {"role", "content"}
            or message["role"] not in ("system", "user", "assistant")
            or not isinstance(message["content"], str)
        ):
            raise invalid
    request = {"model": model, "messages": messages, "stream": stream}
    for field in _NUMERIC & body.keys():
        if type(body[field]) not in (float, int):
            raise invalid
        request["p" if field == "top_p" else field] = body[field]
    if "max_tokens" in body and "max_completion_tokens" in body:
        raise invalid
    for field in ("max_tokens", "max_completion_tokens", "seed"):
        if field in body:
            value = body[field]
            if type(value) is not int or (field != "seed" and value <= 0):
                raise invalid
            request["seed" if field == "seed" else "max_tokens"] = value
    if "stop" in body:
        stops = body["stop"]
        if isinstance(stops, str):
            stops = [stops]
        if (
            not isinstance(stops, list)
            or not 1 <= len(stops) <= 5
            or not all(isinstance(item, str) and item for item in stops)
        ):
            raise invalid
        request["stop_sequences"] = stops
    try:
        return json.dumps(request, allow_nan=False, ensure_ascii=False).encode()
    except (TypeError, ValueError) as exc:
        raise invalid from exc


def _metadata(data, alias):
    identifier = data["id"]
    if not isinstance(identifier, str) or not identifier:
        raise ValueError
    return {"id": identifier, "model": alias, "created": int(time.time())}


def _ending(data):
    tokens = data["usage"]["tokens"]
    prompt, completion = tokens["input_tokens"], tokens["output_tokens"]
    if any(type(count) is not int or count < 0 for count in (prompt, completion)):
        raise ValueError
    return _REASONS[data["finish_reason"]], {
        "prompt_tokens": prompt,
        "completion_tokens": completion,
        "total_tokens": prompt + completion,
    }


def _text(part):
    if part.get("type", "text") != "text" or not isinstance(part["text"], str):
        raise ValueError
    return part["text"]


def _check_message(message):
    if message.get("role", "assistant") != "assistant" or any(
        message.get(field)
        for field in ("tool_calls", "tool_plan", "citations", "thinking")
    ):
        raise ValueError


def _decode(raw, alias):
    try:
        data = json.loads(raw)
        errors.raise_reported_error(data, "Invalid Cohere response")
        message = data["message"]
        _check_message(message)
        parts = message["content"]
        if "error" in data or not isinstance(parts, list) or not parts:
            raise ValueError
        text = "".join(_text(part) for part in parts)
        reason, usage = _ending(data)
        return {
            **_metadata(data, alias),
            "object": "chat.completion",
            "usage": usage,
            "choices": [
                {
                    "index": 0,
                    "finish_reason": reason,
                    "message": {"role": "assistant", "content": text},
                }
            ],
        }
    except _INVALID as exc:
        raise UnusableReply("Invalid Cohere response") from exc


class _Stream:
    def __init__(self, alias: str):
        self.events = SseEvents()
        self.alias = alias
        self.meta = {}
        self.ended = False
        self.has_text = False

    def _chunk(self, choices, **extra):
        payload = {
            **self.meta,
            "object": "chat.completion.chunk",
            "choices": choices,
            **extra,
        }
        return b"data: " + json.dumps(payload).encode() + b"\n\n"

    def _event(self, frame: SseFrame) -> bytes:
        if frame.data is None and all(
            not line or line.startswith(b":") for line in frame.raw.splitlines()
        ):
            return b""
        try:
            data = frame.event
            errors.raise_reported_error(data, "Invalid Cohere stream")
            if not data or self.ended or "error" in data:
                raise ValueError
            kind = data["type"]
            if kind == "message-start" and not self.meta:
                self.meta = _metadata(data, self.alias)
                _check_message(data.get("delta", {}).get("message", {}))
                delta = {"role": "assistant"}
            elif not self.meta:
                raise ValueError
            elif kind in ("content-start", "content-delta"):
                message = data["delta"]["message"]
                _check_message(message)
                part = message["content"]
                if (
                    kind == "content-start"
                    and part.get("type") == "text"
                    and "text" not in part
                ):
                    return b""
                text = _text(part)
                if not text:
                    return b""
                self.has_text = True
                delta = {"content": text}
            elif kind == "content-end":
                return b""
            elif kind == "message-end" and self.has_text:
                reason, usage = _ending(data["delta"])
                self.ended = True
                return self._chunk(
                    [{"index": 0, "delta": {}, "finish_reason": reason}]
                ) + self._chunk([], usage=usage)
            else:
                raise ValueError
            return self._chunk([{"index": 0, "delta": delta, "finish_reason": None}])
        except _INVALID as exc:
            raise UnusableReply("Invalid Cohere stream") from exc

    def feed(self, chunk: bytes) -> bytes:
        return b"".join(self._event(frame) for frame in self.events.feed(chunk))

    def finish(self) -> bytes:
        tail = self.events.finish()
        out = self._event(tail) if tail else b""
        if not self.ended:
            raise UnusableReply("Incomplete Cohere stream")
        return out + b"data: [DONE]\n\n"


async def send_chat(
    body: dict[str, Any], *, model: str, key: str, timeout: float
) -> GatewayCompletion | GatewayStream:
    if not isinstance(model, str) or not re.fullmatch(
        r"[a-zA-Z0-9][a-zA-Z0-9_.-]*", model
    ):
        raise GatewayError(400, "Invalid Cohere model ID")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid Cohere credential")
    if (
        not isinstance(body, dict)
        or not isinstance(body.get("model"), str)
        or not body["model"].strip()
    ):
        raise GatewayError(400, "Expected Cohere model alias")
    alias = body["model"]
    stream = body.get("stream", False)
    content = _encode(body, model, stream)
    headers = {
        "authorization": f"Bearer {key}",
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    if stream:
        opened = await transport.open_stream(
            _URL,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=(key,),
            translate=_Stream(alias),
        )
        return GatewayStream(
            chunks=opened,
            served_model=alias,
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    response = await transport.send(
        _URL, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    return GatewayCompletion(
        body=_decode(response.content, alias),
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
