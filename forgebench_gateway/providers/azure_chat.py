"""Standalone Azure OpenAI v1 chat. Only the operator selects the resource and deployment."""

import math
import re
from typing import Any

from ..gateway_core.errors import GatewayError, UnusableReply
from ..gateway_core.results import GatewayCompletion, GatewayStream, OwnedStream
from . import (
    direct_chat,
    errors,
    streams,
    transport,
)
from . import openai_chat as oa
from ..sse_frame import SseFrame


def _encode(body: dict[str, Any], deployment: str, stream: bool) -> bytes:
    invalid = GatewayError(400, "Invalid or unsupported Azure chat request")
    try:
        direct_chat._validate(body, stream)
        if {
            "verbosity",
            "safety_identifier",
            "service_tier",
            "reasoning_effort",
        } & body.keys():
            raise invalid
        if "max_tokens" in body and "max_completion_tokens" in body:
            raise invalid
        for field in ("max_tokens", "max_completion_tokens"):
            if field in body and (type(body[field]) is not int or body[field] <= 0):
                raise invalid
        if (
            "parallel_tool_calls" in body
            and type(body["parallel_tool_calls"]) is not bool
        ):
            raise invalid
        for message in body["messages"]:
            if message["role"] == "tool":
                call_id = message.get("tool_call_id")
                if not isinstance(call_id, str) or not call_id.strip():
                    raise invalid
            if "tool_calls" in message:
                calls = message["tool_calls"]
                if (
                    message["role"] != "assistant"
                    or not isinstance(calls, list)
                    or not calls
                ):
                    raise invalid
                for call in calls:
                    if (
                        not isinstance(call, dict)
                        or call.get("type") != "function"
                        or not isinstance(call.get("id"), str)
                        or not call["id"].strip()
                        or not isinstance(call.get("function"), dict)
                        or not isinstance(call["function"].get("name"), str)
                        or not isinstance(call["function"].get("arguments"), str)
                    ):
                        raise invalid
        tools = oa._clean_tools(body.get("tools", []), openai_host=True)
        names = set()
        for tool in tools:
            function = tool["function"]
            name = function.get("name")
            if not isinstance(name, str) or not re.fullmatch(
                r"[a-zA-Z0-9_-]{1,64}", name
            ):
                raise invalid
            if not isinstance(function.get("parameters", {}), dict) or name in names:
                raise invalid
            names.add(name)
        if not tools and ("tool_choice" in body or "parallel_tool_calls" in body):
            raise invalid
        choice = body.get("tool_choice", "auto")
        if choice not in ("auto", "none", "required") and not any(
            choice == {"type": "function", "function": {"name": name}} for name in names
        ):
            raise invalid
        # Deployment names are opaque. Never infer model-specific rewrites from them.
        out = {
            k: v for k, v in body.items() if v is not None and k != "stream_options"
        }
        out["model"] = deployment
        out["messages"] = oa._strip_key(
            [oa._message(m) for m in body["messages"]], "cache_control"
        )
        if tools:
            out["tools"] = oa._strip_key(tools, "cache_control")
        if stream:
            # Unlike LiteLLM, always request stream usage for gateway accounting.
            out["stream_options"] = {
                **body.get("stream_options", {}),
                "include_usage": True,
            }
        return oa._encode(out)
    except (oa.HandBack, TypeError, ValueError, RecursionError, OverflowError):
        raise invalid from None


_INVALID_REPLY = "Invalid Azure chat response"


def _translate(event: Any, alias: str, key: str, *, stream: bool, secrets=()) -> None:
    if not isinstance(event, dict):
        raise UnusableReply(_INVALID_REPLY)
    if "error" in event:
        status, message = oa._provider_error(event)
        raise GatewayError(status, errors.mask(message, secrets or (key,)), upstream=True)
    choices = event.get("choices")
    if not isinstance(choices, list) or (not stream and not choices):
        raise UnusableReply(_INVALID_REPLY)
    event["model"] = alias
    for choice in choices:
        if not isinstance(choice, dict):
            raise UnusableReply(_INVALID_REPLY)
        part = choice.get("delta" if stream else "message")
        # Azure can send filter annotations without a delta.
        if not isinstance(part, dict) and not (stream and part is None):
            raise UnusableReply(_INVALID_REPLY)
        oa._with_reasoning_content(part)


def _valid_usage(usage: Any) -> bool:
    if not isinstance(usage, dict):
        return False
    fields = ("prompt_tokens", "completion_tokens", "total_tokens")
    return (
        all(type(usage.get(k)) is int and usage[k] >= 0 for k in fields)
        and usage["total_tokens"] == usage["prompt_tokens"] + usage["completion_tokens"]
    )


class _Stream:
    def __init__(
        self, alias: str, key: str, *, require_usage: bool = False,
        require_final_usage: bool = False, secrets=(),
    ):
        self.require_usage = require_usage or require_final_usage
        self.require_final_usage = require_final_usage
        self.saw_usage = False
        self.alias = alias
        self.key = key
        self.secrets = secrets
        self.events = streams.SseEvents()
        self.started = self.ended = False

    def _event(self, frame: SseFrame) -> bytes:
        if self.ended or frame.data is None:
            return b""
        try:
            if frame.done:
                if self.require_usage and not self.saw_usage:
                    raise UnusableReply("Missing Azure stream usage")
                self.ended = True
                return b"data: [DONE]\n\n"
            event = frame.event
            _translate(event, self.alias, self.key, stream=True, secrets=self.secrets)
            # Keep valid snapshots on the wire for partial settlement. Only the
            # last data event can satisfy Vertex global OpenAPI's usage contract.
            if self.require_final_usage:
                self.saw_usage = False
            if event.get("usage") is None:
                event.pop("usage", None)
            elif self.require_usage:
                if not _valid_usage(event["usage"]):
                    raise UnusableReply("Invalid Azure stream usage")
                self.saw_usage = not self.require_final_usage or not event["choices"]
            chunk = oa._encode(event)
        except GatewayError as exc:
            if not self.started:
                raise
            self.ended = True
            return oa._error_event(exc.detail, exc.status_code)
        except (ValueError, RecursionError):
            raise UnusableReply("Invalid Azure stream") from None
        self.started = True
        return b"data: " + chunk + b"\n\n"

    def feed(self, chunk: bytes) -> bytes:
        return b"".join(self._event(frame) for frame in self.events.feed(chunk))

    def finish(self) -> bytes:
        tail = self.events.finish()
        out = self._event(tail) if tail else b""
        if not self.ended:
            raise UnusableReply("Incomplete Azure stream")
        return out


async def send_chat(
    body: dict[str, Any], *, model: str, key: str, timeout: float, resource: str, replicas=()
) -> GatewayCompletion | GatewayStream:
    if not isinstance(resource, str) or not re.fullmatch(
        r"[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]", resource
    ):
        raise GatewayError(400, "Invalid Azure resource name")
    if not isinstance(model, str) or not re.fullmatch(
        r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", model
    ):
        raise GatewayError(400, "Invalid Azure deployment")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid Azure credential")
    if type(timeout) not in (float, int) or timeout <= 0 or not math.isfinite(timeout):
        raise GatewayError(400, "Invalid Azure timeout")
    alias = body.get("model") if isinstance(body, dict) else None
    if not isinstance(alias, str) or not alias.strip() or not alias.isprintable():
        raise GatewayError(400, "Expected Azure model alias")
    stream = body.get("stream", False)
    content = _encode(body, model, stream)
    url = f"https://{resource}.openai.azure.com/openai/v1/chat/completions"
    # LiteLLM 1.105.1's Azure v1 branch uses AsyncOpenAI with the API key.
    headers = {
        "authorization": f"Bearer {key}",
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    secrets = (key, *(t.key for t in replicas))
    options = {}
    if replicas:
        options["alternates"] = tuple(
            (
                f"https://{dict(t.destination)['resource']}.openai.azure.com/openai/v1/chat/completions",
                {**headers, "authorization": f"Bearer {t.key}"},
            )
            for t in replicas
        )
    if stream:
        opened = await transport.open_stream(
            url,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=secrets,
            translate=_Stream(alias, key, secrets=secrets),
            **options,
        )
        return GatewayStream(
            chunks=OwnedStream(oa._relay_chunks(opened, alias, secrets), opened),
            served_model=alias,
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=secrets, **options
    )
    try:
        result = response.json()
    except (ValueError, RecursionError):
        raise UnusableReply(_INVALID_REPLY) from None
    _translate(result, alias, key, stream=False, secrets=secrets)
    return GatewayCompletion(
        body=result,
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
