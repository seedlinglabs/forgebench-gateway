"""One stateless, text-only Messages POST to an operator's compatible server."""

import math
import re

import httpx

from ..gateway_core.errors import GatewayError, UnusableReply
from ..gateway_core.results import PATH_MESSAGES, OwnedStream, PassthroughResult
from . import anthropic_messages, customer_gateway, errors, execution, transport
from .request_json import encode_request, strict_json
from .streams import SseEvents

_REQUEST = {
    "model", "messages", "system", "max_tokens", "stream", "stop_sequences", "temperature", "top_p", "top_k",
}
_MESSAGE = {"type", "id", "model", "role", "content", "stop_reason", "stop_sequence", "usage"}
_INPUTS = ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
_MAX = 2**31 - 1
_INVALID = (KeyError, TypeError, ValueError, RecursionError, OverflowError)


def _require(valid):
    if not valid:
        raise ValueError


def _text(value):
    return isinstance(value, str) and value.strip()


def _inline(content):
    if isinstance(content, str):
        return _text(content)
    return isinstance(content, list) and content and all(
        isinstance(part, dict) and part.keys() == {"type", "text"}
        and part["type"] == "text" and _text(part["text"])
        for part in content
    )


def _request(body, target):
    _require(
        target.family == customer_gateway.MESSAGES and not target.replicas and len(target.destination) == 1
        and _text(target.model) and target.model.isprintable() and target.model == target.model.strip()
        and re.fullmatch(r"[!-~]+", target.key)
        and type(target.timeout) in (int, float) and 0 < target.timeout < math.inf
    )
    host = customer_gateway._validated_host(dict(target.destination)["host"], target.family)
    _require(
        not body.keys() - _REQUEST and _text(body["model"]) and body["model"].isprintable()
        and type(body.get("stream", False)) is bool
        and isinstance(body["messages"], list) and body["messages"]
        and all(
            isinstance(message, dict) and message.keys() == {"role", "content"}
            and message["role"] in ("user", "assistant") and _inline(message["content"])
            for message in body["messages"]
        )
        and ("system" not in body or _inline(body["system"]))
        and ("stop_sequences" not in body or (
            isinstance(body["stop_sequences"], list)
            and all(isinstance(stop, str) and stop for stop in body["stop_sequences"])
        ))
    )
    for field in ("max_tokens", "top_k"):
        if field == "max_tokens" or field in body:
            _require(type(body[field]) is int and 0 < body[field] <= _MAX)
    for field in ("temperature", "top_p"):
        if field in body:
            _require(type(body[field]) in (int, float) and 0 <= body[field] <= 1)
    return host, encode_request({**body, "model": target.model})


def _usage(raw, limit, *, opening=None, start=False):
    """Check raw snapshots before the shared meter can discard unknown charges."""
    _require(isinstance(raw, dict) and not raw.keys() - {
        *_INPUTS, "output_tokens", "cache_creation", "service_tier",
    })
    _require(raw.get("service_tier", "standard") == "standard")
    if opening is not None:
        for field in (*_INPUTS, "cache_creation"):
            if field in raw:
                _require(raw[field] == opening.get(field, 0))
        _require(raw["output_tokens"] >= opening.get("output_tokens", 0))
        raw = {**opening, **raw}
    _require("input_tokens" in raw and (start or "output_tokens" in raw))
    for field in (*_INPUTS, "output_tokens"):
        value = raw.get(field, 0)
        _require(type(value) is int and 0 <= value <= _MAX)
    _require(raw.get("output_tokens", 0) <= limit and execution._cache_evidence(raw) is not None)
    _require(sum(raw.get(field, 0) for field in (*_INPUTS, "output_tokens")) <= _MAX)


def _stop(data, key):
    _require(data["stop_reason"] in ("end_turn", "max_tokens", "stop_sequence", "refusal", "model_context_window_exceeded"))
    sequence = data.get("stop_sequence")
    _require(sequence is None or isinstance(sequence, str) and key not in sequence)


def _block(block):
    _require(
        isinstance(block, dict) and not block.keys() - {"type", "text", "citations"}
        and block["type"] == "text" and isinstance(block["text"], str)
        and block.get("citations") in (None, [])
    )


def _message(data, alias, limit, key, *, start=False):
    _require(
        isinstance(data, dict) and not data.keys() - _MESSAGE
        and data["type"] == "message" and data["role"] == "assistant"
        and _text(data["id"]) and key not in data["id"] and _text(data["model"]) and isinstance(data["content"], list)
    )
    if start:
        _require(data["content"] == [] and data.get("stop_reason") is None and data.get("stop_sequence") is None)
    else:
        _stop(data, key)
        for block in data["content"]:
            _block(block)
        _require(key not in "".join(block["text"] for block in data["content"]))
    _usage(data["usage"], limit, start=start)
    data["model"] = alias


class _TextStream:
    """Rebuild typed SSE events. Release final counters only after clean EOF."""

    def __init__(self, alias, limit, key):
        self.alias, self.limit, self.key = alias, limit, key
        self.events = SseEvents()
        self.opening = None
        self.index = 0
        self.in_block = False
        self.terminal = b""
        self.stopped = False
        self.suffix = ""

    def _text_fragment(self, text):
        # Check decoded text across event boundaries, including escaped JSON.
        combined = self.suffix + text
        _require(self.key not in combined)
        self.suffix = combined[-len(self.key):]

    def _event(self, frame):
        if frame.data is None and all(
            not line or line.startswith(b":") for line in frame.raw.splitlines()
        ):
            return b""
        event = strict_json(frame.data or b"")
        errors.raise_reported_error(event, "Invalid customer Messages stream")
        _require(isinstance(event, dict) and not self.stopped)
        kind = event["type"]
        names = [line[6:].strip() for line in frame.raw.splitlines() if line.startswith(b"event:")]
        _require(isinstance(kind, str) and names in ([], [kind.encode()]))
        if kind == "ping":
            _require(event.keys() == {"type"})
            return b""
        if kind == "message_start":
            _require(self.opening is None and event.keys() == {"type", "message"})
            _message(event["message"], self.alias, self.limit, self.key, start=True)
            self.opening = event["message"]["usage"]
        elif self.opening is None:
            raise ValueError
        elif kind == "message_stop":
            _require(self.terminal and event.keys() == {"type"})
            self.stopped = True
        elif self.terminal:
            raise ValueError
        elif kind == "message_delta":
            _require(not self.in_block and event.keys() == {"type", "delta", "usage"})
            delta = event["delta"]
            _require(isinstance(delta, dict) and not delta.keys() - {"stop_reason", "stop_sequence"})
            _stop(delta, self.key)
            _usage(event["usage"], self.limit, opening=self.opening)
        else:
            _require(type(event["index"]) is int and event["index"] == self.index)
            if kind == "content_block_start":
                _require(not self.in_block and event.keys() == {"type", "index", "content_block"})
                _block(event["content_block"])
                self._text_fragment(event["content_block"]["text"])
                self.in_block = True
            elif kind == "content_block_delta":
                _require(self.in_block and event.keys() == {"type", "index", "delta"})
                delta = event["delta"]
                _require(
                    isinstance(delta, dict) and delta.keys() == {"type", "text"}
                    and delta["type"] == "text_delta" and isinstance(delta["text"], str)
                )
                self._text_fragment(delta["text"])
            else:
                _require(self.in_block and kind == "content_block_stop" and event.keys() == {"type", "index"})
                self.index += 1
                self.in_block = False
        out = b"event: " + kind.encode() + b"\ndata: " + encode_request(event) + b"\n\n"
        if kind in ("message_delta", "message_stop"):
            self.terminal += out
            return b""
        return out

    def feed(self, chunk):
        try:
            return b"".join(self._event(frame) for frame in self.events.feed(chunk))
        except _INVALID:
            raise UnusableReply("Invalid customer Messages stream") from None

    def finish(self):
        if not self.stopped or self.events.finish() is not None:
            raise UnusableReply("Incomplete customer Messages stream")
        return self.terminal


async def _chunks(opened):
    try:
        async for chunk in opened:
            yield chunk
    except (GatewayError, httpx.HTTPError, TimeoutError):
        # After response.start the SDK needs an in-band failure. Do not expose
        # provider diagnostics or let a truncated stream appear successful.
        yield (b'event: error\ndata: {"type":"error","error":{"type":"api_error",'
               b'"message":"Incomplete customer Messages stream"}}\n\n')


def prepare(body, *, target):
    """Freeze validated request bytes before the admission callback runs."""
    try:
        host, content = _request(body, target)
    except _INVALID:
        raise GatewayError(400, "Unsupported customer Messages request") from None
    alias, limit, stream = body["model"], body["max_tokens"], body.get("stream", False)
    url = f"https://{host}{PATH_MESSAGES}"
    options = {
        "headers": anthropic_messages._headers({}, target.key),
        "content": content, "timeout": target.timeout,
        "secrets": tuple(sorted((target.key, host, target.model), key=len, reverse=True)),
    }

    async def send():
        if stream:
            opened = await transport.open_stream(url, translate=_TextStream(alias, limit, target.key), **options)
            if opened.response.status_code != 200:
                await opened.aclose()
                raise UnusableReply("Invalid customer Messages status")
            return PassthroughResult(
                opened.response.status_code, {}, chunks=OwnedStream(_chunks(opened), opened), served_model=alias,
            )
        reply = await transport.send(url, **options)
        try:
            _require(reply.status_code == 200)
            data = strict_json(reply.content)
            errors.raise_reported_error(data, "Invalid customer Messages reply")
            _message(data, alias, limit, target.key)
            encode_request(data)  # Reject unpaired surrogates before settlement.
        except _INVALID:
            raise UnusableReply("Invalid customer Messages reply") from None
        return PassthroughResult(reply.status_code, {}, json_body=data, served_model=alias)

    return send
