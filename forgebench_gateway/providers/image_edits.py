"""Buffered OpenAI image edits using the gateway's shared transport."""

import re
from collections.abc import Mapping
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, images, transport

_URL = "https://api.openai.com/v1/images/edits"
_MEDIA = {
    "png": "image/png",
    "jpg": "image/jpeg",
    "jpeg": "image/jpeg",
    "webp": "image/webp",
}
_FILENAME = re.compile(r"[\w -][\w .-]{0,248}\.(png|jpe?g|webp)", re.IGNORECASE)


def _file(value: Any, *, png_only: bool) -> tuple[str, bytes, str]:
    if not isinstance(value, tuple) or len(value) != 3:
        raise GatewayError(400, "Invalid image upload")
    name, content, media = value
    match = _FILENAME.fullmatch(name) if isinstance(name, str) else None
    if (
        not match
        or len(name.encode()) > 255
        or media != _MEDIA[match[1].lower()]
        or (png_only and media != "image/png")
        or not isinstance(content, bytes)
        or not content
    ):
        raise GatewayError(400, "Invalid image file")
    if len(content) >= (4 if png_only else 50) * 1024 * 1024:
        raise GatewayError(413, "Image file too large")
    return name, content, media


async def send_edits(
    body: Mapping[str, Any], *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Send a single multipart edit and restore the caller's model alias."""
    if not isinstance(body, Mapping) or model == "dall-e-3" or "moderation" in body:
        raise GatewayError(400, "Unsupported image edit request")
    form = {
        k: v for k, v in body.items() if k not in ("image", "mask", "input_fidelity")
    }
    images._validate(form, model, key)
    dalle = model == "dall-e-2"
    if "input_fidelity" in body:
        if (
            dalle
            or model == "gpt-image-1-mini"
            or body["input_fidelity"] not in ("low", "high")
        ):
            raise GatewayError(400, "Invalid input fidelity")
        form["input_fidelity"] = body["input_fidelity"]
    alias = form["model"]
    form["model"] = model
    form.pop("stream", None)

    # LiteLLM 1.105.1 llms/openai/image_edit uses image[] even for one GPT input.
    source = body.get("image")
    uploads = source if isinstance(source, list) else [source]
    if not 1 <= len(uploads) <= (1 if dalle else 16):
        raise GatewayError(400, "Invalid number of input images")
    field = "image" if dalle else "image[]"
    files = [(field, _file(upload, png_only=dalle)) for upload in uploads]
    if "mask" in body:
        files.append(("mask", _file(body["mask"], png_only=True)))
    try:
        request = httpx.Request("POST", _URL, data=form, files=files)
        content = request.read()
    except UnicodeError as exc:
        raise GatewayError(400, "Invalid image edit request") from exc
    response = await transport.send(
        _URL,
        headers={
            "authorization": f"Bearer {key}",
            "content-type": request.headers["content-type"],
        },
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        result = response.json()
    except (ValueError, RecursionError) as exc:
        raise errors.rejected_reply(response, "Invalid JSON from provider") from exc
    if not isinstance(result, dict) or "error" in result:
        raise errors.rejected_reply(response, "Unexpected image edit response")
    data = result.get("data")
    if (
        not isinstance(data, list)
        or not data
        or not all(
            isinstance(item, dict)
            and "error" not in item
            and (images._text(item.get("b64_json")) or images._text(item.get("url")))
            for item in data
        )
    ):
        raise errors.rejected_reply(response, "Invalid edited image data")
    if "usage" in result and not images._valid_usage(result["usage"]):
        raise errors.rejected_reply(response, "Invalid image usage")
    result["model"] = alias
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=result,
        served_model=alias,
    )
