"""Translate AWS ConverseStream event frames into OpenAI chat SSE."""

import json
import struct
import time
import uuid

from ..gateway_core.errors import GatewayError, UnusableReply
from .bedrock_converse import (
    _INVALID,
    _REASONS,
    _identifier,
    _require,
    _usage,
)
from .errors import mask, stream_error
from .request_json import json_decoder
from .streams import NativeUsageEvidence

_STATUS = {
    "throttlingException": 429,
    "validationException": 400,
    "serviceUnavailableException": 503,
    "internalServerException": 500,
    "modelStreamErrorException": 424,
}


def _unique_object(pairs):
    obj = dict(pairs)
    _require(len(obj) == len(pairs))
    return obj


def _invalid_constant(value):
    raise ValueError


_parse = json_decoder(parse_constant=_invalid_constant, object_pairs_hook=_unique_object)


class BedrockStream:
    def __init__(self, body, key):
        try:
            from botocore.eventstream import EventStreamBuffer, ParserError
        except ImportError:
            raise GatewayError(
                400, "Bedrock streaming requires the bedrock extra (requirements-bedrock.txt)"
            ) from None

        self._parser_error = ParserError
        self.buffer = EventStreamBuffer()
        self.pending = 0
        self.key = key
        self.base = {
            "id": f"chatcmpl-{uuid.uuid4().hex}",
            "object": "chat.completion.chunk",
            "model": body["model"],
            "created": int(time.time()),
        }
        self.include_usage = body.get("stream_options", {}).get("include_usage", True)
        self.names = {tool["function"]["name"] for tool in body.get("tools", [])}
        self.ids = set()
        self.started = False
        self.index = 0
        self.block = None
        self.arguments = []
        self.reason = None
        self.usage = None

    def _emit(self, **fields):
        return b"data: " + json.dumps({**self.base, **fields}).encode() + b"\n\n"

    def _delta(self, reason=None, **delta):
        return self._emit(
            choices=[{"index": 0, "delta": delta, "finish_reason": reason}]
        )

    def _tool_delta(self, fragment):
        self.arguments.append(fragment)
        return self._delta(tool_calls=[{"index": len(self.ids) - 1, "function": {"arguments": fragment}}])

    def _event(self, frame):
        headers = frame.headers
        kind = headers[":message-type"]
        if kind == "error":
            raise stream_error(502, "Bedrock event stream error")
        _require(headers[":content-type"] == "application/json")
        data = _parse(frame.payload.decode())
        _require(isinstance(data, dict))
        if kind == "exception":
            status = _STATUS.get(headers[":exception-type"], 502)
            detail = data.get("message", "Bedrock stream exception")
            _require(isinstance(detail, str))
            raise stream_error(status, mask(detail, (self.key,)))
        _require(kind == "event" and "error" not in data and self.usage is None)
        return self._dispatch(headers[":event-type"], data)

    def _dispatch(self, event, data):
        if not self.started:
            _require(event == "messageStart" and data == {"role": "assistant"})
            self.started = True
            return self._delta(role="assistant")
        if self.reason:
            _require(event == "metadata")
            self.usage = _usage(data["usage"])
            return b""
        if event == "messageStop":
            _require(self.block is None and self.index > 0)
            self.reason = _REASONS[data["stopReason"]]
            _require(bool(self.ids) == (self.reason == "tool_calls"))
            return b""

        index = data["contentBlockIndex"]
        _require(type(index) is int and index == self.index)
        if event == "contentBlockStart":
            _require(data.keys() == {"contentBlockIndex", "start"})
            _require(self.block is None and data["start"].keys() == {"toolUse"})
            use = data["start"]["toolUse"]
            _require(use.keys() == {"name", "toolUseId"})
            name = use["name"]
            call_id = _identifier(use["toolUseId"])
            _require(name in self.names and call_id not in self.ids)
            self.block = "tool"
            self.ids.add(call_id)
            call = {
                "index": len(self.ids) - 1,
                "id": call_id,
                "type": "function",
                "function": {"name": name, "arguments": ""},
            }
            return self._delta(tool_calls=[call])
        if event == "contentBlockDelta":
            _require(data.keys() == {"contentBlockIndex", "delta"})
            delta = data["delta"]
            if self.block == "tool":
                _require(
                    delta.keys() == {"toolUse"} and delta["toolUse"].keys() == {"input"}
                )
                fragment = delta["toolUse"]["input"]
                _require(isinstance(fragment, str))
                return self._tool_delta(fragment)
            # Text blocks begin directly with a delta.
            _require(delta.keys() == {"text"} and isinstance(delta["text"], str))
            self.block = "text"
            return self._delta(content=delta["text"])
        _require(event == "contentBlockStop" and self.block is not None)
        _require(data.keys() == {"contentBlockIndex"})
        if self.block == "tool":
            args = _parse("".join(self.arguments))
            _require(isinstance(args, dict))
            self.arguments.clear()
        self.index += 1
        self.block = None
        return b""

    def feed(self, chunk):
        # Botocore retains incomplete frames without exposing an EOF check.
        self.pending += len(chunk)
        self.buffer.add_data(chunk)
        out = []
        try:
            for frame in self.buffer:
                self.pending -= frame.prelude.total_length
                out.append(self._event(frame))
        except (*_INVALID, self._parser_error, struct.error, IndexError, OverflowError):
            raise UnusableReply("Invalid Bedrock Converse stream") from None
        return b"".join(out)

    def finish(self):
        if self.pending or self.usage is None:
            raise UnusableReply("Incomplete Bedrock Converse stream")
        out = self._delta(self.reason)
        if self.include_usage:
            out += self._emit(choices=[], usage=self.usage)
        return out + b"data: [DONE]\n\n"


class VerifiedBedrockStream(BedrockStream, NativeUsageEvidence):
    """Track final usage evidence for a Bedrock Converse stream."""

    def __init__(self, body, key):
        super().__init__(body, key)
        self._clean = True
        self._final = False

    @property
    def usage_final(self) -> bool:
        return self._final

    @property
    def private_usage(self):
        return self.usage if self._final and not self.include_usage else None

    def _dispatch(self, event, data):
        # messageStop allows extra fields, but a second usage source is ambiguous.
        if event != "metadata" and "usage" in data:
            self._clean = False
        # Claude may end a zero-argument call without sending any input bytes.
        if event == "contentBlockStop" and self.block == "tool" and not any(self.arguments):
            arguments = self._tool_delta("{}")
            return arguments + super()._dispatch(event, data)
        return super()._dispatch(event, data)

    def feed(self, chunk):
        self._final = False
        try:
            return super().feed(chunk)
        except Exception:
            self._clean = False
            raise

    def finish(self):
        # The base parser accepts exactly one metadata after a valid stop,
        # validates raw counts and cache partitions in _usage, and checks EOF.
        try:
            out = super().finish()
        except Exception:
            self._clean = False
            raise
        self._final = self._clean
        return out
