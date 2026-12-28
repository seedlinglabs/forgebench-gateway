"""Buffered OpenAI image generation with a fixed provider destination."""

import json
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport

# Parameter families from LiteLLM 1.105.1 llms/openai/image_generation.
_GPT = {
    "background": ("auto", "transparent", "opaque"),
    "moderation": ("auto", "low"),
    "output_format": ("png", "jpeg", "webp"),
    "quality": ("auto", "low", "medium", "high"),
    "size": ("auto", "1024x1024", "1536x1024", "1024x1536"),
}
_DALLE = {
    "dall-e-2": {
        "quality": ("standard",),
        "size": ("256x256", "512x512", "1024x1024"),
        "response_format": ("url", "b64_json"),
    },
    "dall-e-3": {
        "quality": ("standard", "hd"),
        "size": ("1024x1024", "1792x1024", "1024x1792"),
        "response_format": ("url", "b64_json"),
        "style": ("natural", "vivid"),
    },
}


def _text(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _validate(body: Mapping[str, Any], model: str, key: str) -> None:
    if (
        not isinstance(body, Mapping)
        or not _text(body.get("model"))
        or not _text(model)
    ):
        raise GatewayError(400, "Invalid image model")
    if not _text(key) or not key.isascii() or not key.isprintable() or " " in key:
        raise GatewayError(400, "Invalid credential")
    if not _text(body.get("prompt")) or ("user" in body and not _text(body["user"])):
        raise GatewayError(400, "Invalid image prompt or user")
    n = body.get("n", 1)
    if type(n) is not int or not 1 <= n <= (1 if model == "dall-e-3" else 10):
        raise GatewayError(400, "Invalid image count")

    allowed = {"model", "prompt", "user", "n", "stream"}
    if model.startswith("gpt-image-") or model == "chatgpt-image-latest":
        options = _GPT
        allowed.add("output_compression")
        if "output_compression" in body:
            compression = body["output_compression"]
            if (
                type(compression) is not int
                or not 0 <= compression <= 100
                or body.get("output_format") not in ("jpeg", "webp")
            ):
                raise GatewayError(400, "Invalid output compression")
        if (
            body.get("background") == "transparent"
            and body.get("output_format") == "jpeg"
        ):
            raise GatewayError(400, "JPEG does not support transparency")
    elif model in _DALLE:
        options = _DALLE[model]
    else:
        raise GatewayError(400, "Unsupported image model")
    if body.get("stream", False) is not False or not body.keys() <= allowed.union(
        options
    ):
        raise GatewayError(400, "Unsupported image generation controls")
    for field, choices in options.items():
        if field in body and body[field] not in choices:
            raise GatewayError(400, f"Invalid image {field}")


def _count(value: Any) -> bool:
    return type(value) is int and value >= 0


def _valid_usage(usage: Any) -> bool:
    if not isinstance(usage, dict):
        return False
    for field in ("input_tokens", "output_tokens"):
        details = usage.get(field + "_details", {})
        if not _count(usage.get(field)) or not isinstance(details, dict):
            return False
        if not all(_count(value) for value in details.values()):
            return False
    total = usage.get("total_tokens")
    return _count(total) and total == usage["input_tokens"] + usage["output_tokens"]


async def send_images(
    body: Mapping[str, Any], *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Send one generation request and expose the caller's alias on the response."""
    _validate(body, model, key)
    alias = body["model"]
    payload = dict(body, model=model)
    payload.pop("stream", None)
    try:
        content = json.dumps(payload, ensure_ascii=False, allow_nan=False).encode()
    except (TypeError, ValueError) as exc:
        raise GatewayError(400, "Invalid image request") from exc
    response = await transport.send(
        "https://api.openai.com/v1/images/generations",
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        result = response.json()
    except ValueError as exc:
        raise errors.rejected_reply(response, "Invalid JSON from provider") from exc
    if not isinstance(result, dict) or "error" in result:
        raise errors.rejected_reply(response, "Unexpected image response")
    data = result.get("data")
    if (
        not isinstance(data, list)
        or not data
        or not all(
            isinstance(item, dict)
            and "error" not in item
            and (_text(item.get("b64_json")) or _text(item.get("url")))
            for item in data
        )
    ):
        raise errors.rejected_reply(response, "Invalid image data")
    if "usage" in result and not _valid_usage(result["usage"]):
        raise errors.rejected_reply(response, "Invalid image usage")
    result["model"] = alias
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=result,
        served_model=alias,
    )
