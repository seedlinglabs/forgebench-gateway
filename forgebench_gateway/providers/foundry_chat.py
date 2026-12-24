"""Azure AI Foundry model inference for operator-selected resources."""

import math
import re
from typing import Any

from ..gateway_core.errors import GatewayError, UnusableReply
from ..gateway_core.results import GatewayCompletion, GatewayStream, OwnedStream
from . import azure_chat, transport
from . import openai_chat as oa

_RANGES = {
    "temperature": (0, 2),
    "top_p": (0, 1),
    "presence_penalty": (-2, 2),
    "frequency_penalty": (-2, 2),
}
_ALLOWED = {
    "model",
    "messages",
    "stream",
    "stream_options",
    "max_tokens",
    "max_completion_tokens",
    "seed",
    "stop",
    *_RANGES,
}


def _validate_sampling_and_stream_options(body, stream):
    invalid = GatewayError(400, "Invalid or unsupported text chat request")
    if "stream_options" in body:
        options = body["stream_options"]
        if (
            not stream
            or not isinstance(options, dict)
            or options.keys() - {"include_usage"}
            or type(options.get("include_usage", True)) is not bool
        ):
            raise invalid
    for name, (low, high) in _RANGES.items():
        value = body.get(name, 0)
        if type(value) not in (int, float) or not low <= value <= high:
            raise invalid


def _encode(
    body: dict[str, Any], model: str, stream: bool, *, request_usage: bool = True
) -> bytes:
    invalid = GatewayError(400, "Invalid or unsupported text chat request")
    if body.keys() - _ALLOWED or type(stream) is not bool:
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
    _validate_sampling_and_stream_options(body, stream)
    if type(body.get("seed", 0)) is not int:
        raise invalid
    if "stop" in body:
        stop = body["stop"]
        if isinstance(stop, str):
            stop = [stop]
        if (
            not isinstance(stop, list)
            or not 1 <= len(stop) <= 4
            or not all(isinstance(item, str) and item for item in stop)
        ):
            raise invalid
    out = dict(body, model=model)
    if "max_tokens" in out and "max_completion_tokens" in out:
        raise invalid
    for field in ("max_tokens", "max_completion_tokens"):
        if field in out and (type(out[field]) is not int or out[field] <= 0):
            raise invalid
    if stream and not request_usage:
        out.pop("stream_options", None)
    elif stream:
        # Unlike LiteLLM, always request stream usage for gateway accounting.
        out["stream_options"] = {"include_usage": True}
    try:
        return oa._encode(out)
    except (ValueError, TypeError, OverflowError):
        raise invalid from None


async def send_chat(
    body: dict[str, Any], *, model: str, key: str, timeout: float, resource: str
) -> GatewayCompletion | GatewayStream:
    if not isinstance(resource, str) or not re.fullmatch(
        r"[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]", resource
    ):
        raise GatewayError(400, "Invalid Foundry resource name")
    if not isinstance(model, str) or not re.fullmatch(
        r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", model
    ):
        raise GatewayError(400, "Invalid Foundry deployment")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid Foundry credential")
    if type(timeout) not in (float, int) or timeout <= 0 or not math.isfinite(timeout):
        raise GatewayError(400, "Invalid Foundry timeout")
    alias = body.get("model") if isinstance(body, dict) else None
    if not isinstance(alias, str) or not alias.strip() or not alias.isprintable():
        raise GatewayError(400, "Expected Foundry model alias")
    stream = body.get("stream", False)
    content = _encode(body, model, stream)
    # LiteLLM 1.105.1 azure_ai/chat/transformation.py example and common_utils.py host rule.
    url = (
        f"https://{resource}.services.ai.azure.com/models/chat/completions"
        "?api-version=2024-05-01-preview"
    )
    headers = {
        "api-key": key,
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    if stream:
        return await _send_stream(alias, key, timeout, url, headers, content)
    return await _send_buffered(alias, key, timeout, url, headers, content)


async def _send_stream(
    alias, key, timeout, url, headers, content, *, require_usage=False, require_final_usage=False, metrics=None,
):
    opened = await transport.open_stream(
        url,
        headers=headers,
        content=content,
        timeout=timeout,
        secrets=(key,),
        translate=azure_chat._Stream(
            alias, key, require_usage=require_usage, require_final_usage=require_final_usage
        ),
    )
    return GatewayStream(
        chunks=OwnedStream(oa._relay_chunks(opened, alias, (key,), metrics=metrics), opened),
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(opened.response.headers),
    )


async def _send_buffered(alias, key, timeout, url, headers, content):
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    try:
        result = response.json()
    except (ValueError, RecursionError):
        raise UnusableReply("Invalid chat response") from None
    azure_chat._translate(result, alias, key, stream=False)
    return GatewayCompletion(
        body=result,
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
