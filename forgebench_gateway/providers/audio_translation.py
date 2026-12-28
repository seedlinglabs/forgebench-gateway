"""Buffered OpenAI Whisper audio translation."""

import re
from collections.abc import Mapping
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport
from .transcription import _FILENAME, _MEDIA, MAX_FILE_BYTES, _text

_URL = "https://api.openai.com/v1/audio/translations"
_FIELDS = {"model", "file", "filename", "content_type", "prompt", "response_format"}


async def send_translation(
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> PassthroughResult:
    """Translate one audio file into English with Whisper."""
    if not isinstance(body, Mapping) or not body.keys() <= _FIELDS:
        raise GatewayError(400, "Unsupported translation request fields")
    if model != "whisper-1" or not _text(body.get("model"), 256):
        raise GatewayError(400, "Invalid translation model")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid credential")
    audio = body.get("file")
    if not isinstance(audio, bytes) or not audio:
        raise GatewayError(400, "Invalid translation file")
    if len(audio) > MAX_FILE_BYTES:
        raise GatewayError(413, "Translation file too large")
    filename = body.get("filename")
    if (
        not isinstance(filename, str)
        or not _FILENAME.fullmatch(filename)
        or len(filename.encode()) > 255
    ):
        raise GatewayError(400, "Invalid translation filename")
    media = body.get("content_type")
    if not isinstance(media, str) or not _MEDIA.fullmatch(media):
        raise GatewayError(400, "Invalid translation content type")

    # Request duration for metering unless the caller explicitly chooses JSON.
    format_name = body.get("response_format", "verbose_json")
    if format_name not in ("json", "verbose_json"):
        raise GatewayError(400, "Unsupported translation response_format")
    form = {"model": model, "response_format": format_name}
    if "prompt" in body:
        if not _text(body["prompt"], 4000):
            raise GatewayError(400, "Invalid translation prompt")
        form["prompt"] = body["prompt"]

    try:
        request = httpx.Request(
            "POST", _URL, data=form, files={"file": (filename, audio, media)}
        )
        content = request.read()
    except UnicodeError as exc:
        raise GatewayError(400, "Invalid translation request") from exc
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
    if (
        not isinstance(result, dict)
        or "error" in result
        or not isinstance(result.get("text"), str)
    ):
        raise errors.rejected_reply(response, "Unexpected translation response")
    translation = {"text": result["text"]}
    if "duration" in result:
        translation["duration"] = result["duration"]
    if isinstance(result.get("usage"), dict):
        translation["usage"] = result["usage"]
    if format_name == "verbose_json":
        for field in ("segments", "language", "task"):
            if field in result:
                translation[field] = result[field]
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=translation,
        served_model=body["model"],
    )
