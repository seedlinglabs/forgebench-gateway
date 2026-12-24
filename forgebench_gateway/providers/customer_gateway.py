"""Explicit operator-owned OpenAI and Anthropic compatible destinations.

Only for the standalone server. No provider discovery, tenant credential routing
or fallback. The operator owns DNS and TLS for the selected hostname.
"""

import math
import re

import httpx

from .. import harness_wire
from ..gateway_core.budget import current_settlement
from ..gateway_core.errors import ConfigurationError, GatewayError, UnusableReply
from ..gateway_core.results import PATH_RESPONSES, OwnedStream, PassthroughResult
from . import direct_chat, errors, openai_response_contract, responses, transport
from .openai_chat import Family
from .request_json import strict_json
from .streams import NativeUsageEvidence, SseEvents

EMBEDDINGS = "openai_compatible_embeddings"
RESPONSES = "openai_compatible_responses"
MESSAGES = "anthropic_compatible"
ENV_PREFIX = {
    "openai_compatible": "OPENAI_COMPATIBLE",
    EMBEDDINGS: "OPENAI_COMPATIBLE",
    RESPONSES: "OPENAI_COMPATIBLE",
    MESSAGES: "ANTHROPIC_COMPATIBLE",
}
FAMILIES = frozenset(ENV_PREFIX)

_LABEL = r"[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?"
_HOST = re.compile(rf"(?:{_LABEL}\.)+[A-Za-z][A-Za-z0-9-]{{0,61}}[A-Za-z0-9]")


def _validated_host(host: str, family: str = "openai_compatible") -> str:
    if not isinstance(host, str) or len(host) > 253 or not _HOST.fullmatch(host):
        raise ConfigurationError(
            f"Set {ENV_PREFIX[family]}_HOST to a trusted DNS hostname without scheme, port or path"
        )
    return host.lower()


def destination(host: str, family: str = "openai_compatible") -> tuple[tuple[str, str], ...]:
    return (("host", _validated_host(host, family)),)


def build_request(target, body):
    host = dict(target.destination)["host"]
    family = Family(
        target.family,
        f"https://{host}/v1",
        "openai_compatible/",
        "application/json",
        False,
    )
    return family, chat_body(target.model, body)


def chat_body(model, body):
    """Validate the Chat fields forwarded to a custom endpoint."""
    stream = body.get("stream", False)
    direct_chat._validate(body, stream)
    upstream = {**body, "model": model}
    if stream:
        upstream["stream_options"] = {
            **body.get("stream_options", {}),
            "include_usage": True,
        }
    return upstream


_RESPONSE_FIELDS = {
    "model", "input", "instructions", "store", "stream", "max_output_tokens", "temperature", "top_p",
}
_USAGE_FIELDS = {"input_tokens", "output_tokens", "total_tokens", "input_tokens_details", "output_tokens_details"}


def _text_part(part):
    return isinstance(part, dict) and (
        part.get("type") == "output_text" and isinstance(part.get("text"), str)
        or part.get("type") == "refusal" and isinstance(part.get("refusal"), str)
    )


def _text_message(item):
    if (
        not isinstance(item, dict) or item.get("type") != "message"
        or item.get("role") != "assistant" or not isinstance(item.get("content"), list)
    ):
        return False
    return all(map(_text_part, item["content"]))


def _stateless_output(data):
    return (
        isinstance(data, dict) and data.get("object") == "response"
        and not data.keys() & {"type", "response", "meta", "usage_metadata", "usageMetadata"}
        and isinstance(data.get("output"), list) and all(map(_text_message, data["output"]))
        and data.get("store", False) is False and data.get("background", False) is False
        and data.get("previous_response_id") is None and data.get("conversation") is None
        and data.get("service_tier", "default") == "default" and data.get("tools", []) == []
    )


def _verified_text_response(data, limit):
    if (
        not _stateless_output(data) or data.get("status") not in ("completed", "incomplete", "failed")
        or not harness_wire.verified_response_usage(data, "response." + data["status"])
    ):
        return False
    # Check raw counters before normalization can clamp or drop conflicting evidence.
    usage = data["usage"]
    if (
        usage.keys() - _USAGE_FIELDS or "total_tokens" not in usage
        or usage["total_tokens"] > 2**31 - 1
        or limit is not None and usage["output_tokens"] > limit
    ):
        return False
    for side, key in (("input_tokens", "cached_tokens"), ("output_tokens", "reasoning_tokens")):
        details = usage.get(side + "_details", {})
        if not isinstance(details, dict):
            return False
        # Some Responses implementations explicitly report zero cache writes.
        if side == "input_tokens" and "cache_write_tokens" in details:
            writes = details["cache_write_tokens"]
            if type(writes) is not int or writes != 0 or details.keys() - {key, "cache_write_tokens"}:
                return False
        elif details.keys() - {key}:
            return False
        count = details.get(key, 0)
        if type(count) is not int or not 0 <= count <= usage[side]:
            return False
    return True


def _inline_text(value):
    if not openai_response_contract._text_input(value, replay=False):
        return False
    if isinstance(value, str):
        return bool(value.strip())
    for item in value:
        content = item["content"]
        if isinstance(content, str):
            if not content.strip():
                return False
        elif not all(part["text"].strip() for part in content):
            return False
    return True


def prepare_responses(body: dict, *, target):
    """Freeze exactly one stateless text POST before reserving a budget."""
    try:
        if len(target.destination) != 1:
            raise ValueError
        host = _validated_host(dict(target.destination)["host"])
    except (KeyError, TypeError, ValueError):
        raise GatewayError(400, "Invalid customer Responses host") from None
    if (
        target.family != RESPONSES or target.replicas
        or not isinstance(target.model, str) or not target.model.isprintable()
        or target.model != target.model.strip() or not isinstance(target.key, str)
        or type(target.timeout) not in (int, float) or not 0 < target.timeout < math.inf
    ):
        raise GatewayError(400, "Invalid customer Responses target")
    responses._validate_target(target.model, target.key)
    responses._validate(body)
    limit = body.get("max_output_tokens")
    if (
        body.keys() - _RESPONSE_FIELDS or body.get("store") is not False
        or not body["model"].isprintable() or not isinstance(body.get("instructions", ""), str)
        or not _inline_text(body["input"])
        or "max_output_tokens" in body and (type(limit) is not int or not 0 < limit <= 2**31 - 1)
        or any(
            type(body[name]) not in (float, int) or not 0 <= body[name] <= maximum
            for name, maximum in (("temperature", 2), ("top_p", 1)) if name in body
        )
    ):
        raise GatewayError(400, "Unsupported customer Responses request")
    alias = body["model"]
    try:
        content = responses._encode({**body, "model": target.model, "store": False})
    except (TypeError, ValueError, RecursionError) as exc:
        raise GatewayError(400, "Invalid customer Responses JSON") from exc

    stream = body.get("stream", False)
    url = f"https://{host}{PATH_RESPONSES}"
    secrets = tuple(sorted((target.key, host, target.model), key=len, reverse=True))
    options = {
        "headers": {
            "authorization": f"Bearer {target.key}",
            "content-type": "application/json",
            "accept": "text/event-stream" if stream else "application/json",
        },
        "content": content, "timeout": target.timeout, "secrets": secrets,
    }

    async def send():
        with transport.native_attempts(1, stream_idle=transport._stream_idle.get()):
            if stream:
                translator = _TextStream(alias, secrets, limit, target.key)
                opened = await transport.open_stream(url, translate=translator, **options)
                mime = opened.response.headers.get("content-type", "").partition(";")[0].strip().lower()
                if opened.response.status_code != 200 or mime != "text/event-stream":
                    await opened.aclose()
                    raise UnusableReply("Expected customer Responses event stream")
                return PassthroughResult(
                    200, {}, chunks=_ResponseChunks(_chunks(opened), opened), served_model=alias,
                )
            reply = await transport.send(url, **options)
        try:
            data = strict_json(reply.content)
            if not _verified_text_response(data, limit):
                errors.raise_reported_error(data, "Invalid customer Responses reply")
                raise ValueError
            data.setdefault("model", alias)
            responses._rewrite(data, alias, secrets)
            # Reject unpaired surrogates before completing settlement.
            responses._encode(data)
        except (ValueError, RecursionError):
            raise UnusableReply("Invalid customer Responses reply") from None
        receipt = current_settlement()
        if receipt is not None and data["status"] == "completed":
            receipt.customer_responses_verified = True
        return PassthroughResult(reply.status_code, {}, json_body=data, served_model=alias)

    return send


_EVENT_FIELDS = {"type", "model", "sequence_number", "obfuscation"}
_TEXT_FIELDS = _EVENT_FIELDS | {"item_id", "output_index", "content_index"}
_STREAM_ERROR = (
    b'event: error\ndata: {"type":"error","code":"server_error","message":"Invalid customer Responses stream",'
    b'"error":{"type":"server_error","message":"Invalid customer Responses stream"}}\n\n'
)


def _text_event(kind, event):
    if kind in ("response.output_item.added", "response.output_item.done"):
        return not event.keys() - (_TEXT_FIELDS | {"item"}) and _text_message(event.get("item"))
    if kind in ("response.content_part.added", "response.content_part.done"):
        return not event.keys() - (_TEXT_FIELDS | {"part"}) and _text_part(event.get("part"))
    if kind in ("response.output_text.delta", "response.output_text.done"):
        field = "delta" if kind.endswith(".delta") else "text"
        return not event.keys() - (_TEXT_FIELDS | {field, "logprobs"}) and isinstance(event.get(field), str)
    if kind in ("response.refusal.delta", "response.refusal.done"):
        field = "delta" if kind.endswith(".delta") else "refusal"
        return not event.keys() - (_TEXT_FIELDS | {field}) and isinstance(event.get(field), str)
    return False


class _TextStream(NativeUsageEvidence):
    """Relay complete text events, withholding the single terminal until clean EOF."""

    def __init__(self, alias, secrets, limit, key):
        self.alias, self.secrets, self.limit = alias, secrets, limit
        self.key = key
        self.suffix = ""
        self.sequence = -1
        self.started = False
        self.events = SseEvents()
        self.terminal = b""
        self.done = False
        self.response_id = None

    @property
    def usage_final(self):
        return bool(self.terminal)

    def _response(self, kind, reply):
        if kind in responses._TERMINAL:
            if not _verified_text_response(reply, self.limit) or kind != "response." + reply["status"]:
                errors.raise_reported_error(reply, "Invalid customer Responses stream")
                raise ValueError
            if self.response_id is not None and "id" not in reply:
                raise ValueError
        elif (
            not _stateless_output(reply) or reply.get("status") != "in_progress"
            or reply.get("usage") is not None or reply.get("error") is not None
            or reply.get("incomplete_details") is not None
        ):
            raise ValueError
        if "id" in reply:
            if not isinstance(reply["id"], str) or not reply["id"] or self.response_id not in (None, reply["id"]):
                raise ValueError
            self.response_id = reply["id"]
        reply.setdefault("model", self.alias)
        responses._rewrite(reply, self.alias, self.secrets)

    def _public_fields(self, event):
        # Compatible servers sometimes attach a model to the item or part.
        # Never pass that private identity through alongside the public alias.
        pending = [event]
        while pending:
            value = pending.pop()
            if isinstance(value, dict):
                if any(self.key in name for name in value):
                    raise ValueError
                if "model" in value:
                    value["model"] = self.alias
                if value.keys() & {"tool_calls", "function_call", "usage_metadata", "usageMetadata"}:
                    raise ValueError
                if "usage" in value and value is not event.get("response"):
                    raise ValueError
                pending.extend(value.values())
            elif isinstance(value, list):
                pending.extend(value)
            elif isinstance(value, str) and self.key in value:
                raise ValueError
        if "delta" in event:
            # Decoded deltas may split the upstream key across several events.
            text = self.suffix + event["delta"]
            if self.key in text:
                raise ValueError
            self.suffix = text[-len(self.key):]

    def _event(self, frame):
        # Rebuild SSE instead of forwarding untrusted comments, IDs or event names.
        if b"\r" in frame.raw.replace(b"\r\n", b""):
            raise ValueError
        lines = frame.raw.splitlines()
        if not all(line.startswith((b":", b"event:", b"data:", b"id:", b"retry:")) or not line for line in lines):
            raise ValueError
        if frame.data is None and all(not line or line.startswith(b":") for line in lines):
            return b""
        names = [line[6:].strip() for line in lines if line.startswith(b"event:")]
        if frame.done and self.terminal and not self.done and not names:
            self.done = True
            return b""
        if self.terminal:
            raise ValueError
        event = strict_json(frame.data or b"")
        errors.raise_reported_error(event, "Invalid customer Responses stream")
        if not isinstance(event, dict) or not isinstance(kind := event.get("type"), str):
            raise ValueError
        if names not in ([], [kind.encode()]):
            raise ValueError
        if "item_id" in event and (not isinstance(event["item_id"], str) or not event["item_id"]):
            raise ValueError
        if "obfuscation" in event and not isinstance(event["obfuscation"], str):
            raise ValueError
        if event.get("logprobs") is not None and not isinstance(event["logprobs"], list):
            raise ValueError
        for name in ("sequence_number", "output_index", "content_index"):
            if name in event and (type(event[name]) is not int or event[name] < 0):
                raise ValueError
        if "sequence_number" in event:
            if event["sequence_number"] <= self.sequence:
                raise ValueError
            self.sequence = event["sequence_number"]
        if kind == "response.created" and self.started:
            raise ValueError
        self.started = True
        if kind in responses._TERMINAL or kind in ("response.created", "response.in_progress"):
            if event.keys() - (_EVENT_FIELDS | {"response"}):
                raise ValueError
            self._response(kind, event.get("response"))
        elif not _text_event(kind, event):
            raise ValueError
        self._public_fields(event)
        out = b"event: " + kind.encode() + b"\ndata: " + responses._encode(event) + b"\n\n"
        if kind in responses._TERMINAL:
            self.terminal = out
            return b""
        return out

    def feed(self, chunk):
        try:
            return b"".join(self._event(frame) for frame in self.events.feed(chunk))
        except (ValueError, RecursionError):
            raise UnusableReply("Invalid customer Responses stream") from None

    def finish(self):
        if not self.terminal or self.events.finish() is not None:
            raise UnusableReply("Incomplete customer Responses stream")
        return self.terminal + (b"data: [DONE]\n\n" if self.done else b"")


async def _chunks(opened):
    try:
        async for chunk in opened:
            yield chunk
    except (GatewayError, httpx.HTTPError, TimeoutError):
        # HTTP status is already committed. Signal failure to the SDK without
        # forwarding untrusted provider diagnostics or synthesizing a terminal.
        yield _STREAM_ERROR


class _ResponseChunks(OwnedStream):
    @property
    def usage_final(self):
        return self.opened.usage_final
