"""Buffered OpenAI and Groq file transcription."""

import re
from collections.abc import Mapping
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport

MAX_FILE_BYTES = 25 * 1024 * 1024
_FIELDS = {
    "model",
    "file",
    "filename",
    "content_type",
    "language",
    "prompt",
    "response_format",
}
_FILENAME = re.compile(
    r"[\w -][\w .-]{0,248}\.(?:flac|m4a|mp3|mp4|mpeg|mpga|ogg|wav|webm)", re.IGNORECASE
)
_MEDIA = re.compile(
    r"audio/[a-z0-9][a-z0-9.+-]{0,63}|video/(?:mp4|webm)|application/octet-stream",
    re.IGNORECASE | re.ASCII,
)


def _text(value: Any, limit: int) -> bool:
    return (
        isinstance(value, str)
        and len(value) <= limit
        and bool(value.strip())
        and "\x00" not in value
    )


async def send_transcription(
    family: str,
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> PassthroughResult:
    """Upload one file to the resolved provider and return its JSON transcript."""
    if family == "openai":
        url = "https://api.openai.com/v1/audio/transcriptions"
    elif family == "groq":
        url = "https://api.groq.com/openai/v1/audio/transcriptions"
    else:
        raise GatewayError(400, "Unsupported transcription provider")
    if not isinstance(body, Mapping) or not body.keys() <= _FIELDS:
        raise GatewayError(400, "Unsupported transcription request fields")
    if not _text(model, 256) or not _text(body.get("model"), 256):
        raise GatewayError(400, "Invalid transcription model")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid credential")
    audio = body.get("file")
    if not isinstance(audio, bytes) or not audio:
        raise GatewayError(400, "Invalid transcription file")
    if len(audio) > MAX_FILE_BYTES:
        raise GatewayError(413, "Transcription file too large")
    filename = body.get("filename")
    if (
        not isinstance(filename, str)
        or not _FILENAME.fullmatch(filename)
        or len(filename.encode()) > 255
    ):
        raise GatewayError(400, "Invalid transcription filename")
    media = body.get("content_type")
    if not isinstance(media, str) or not _MEDIA.fullmatch(media):
        raise GatewayError(400, "Invalid transcription content type")

    # The pinned Whisper adapter requests duration for metering. Groq
    # keeps the provider default unless the caller specifies a format.
    form = {"model": model}
    if "response_format" in body:
        if body["response_format"] not in ("json", "verbose_json"):
            raise GatewayError(400, "Unsupported transcription response_format")
        form["response_format"] = body["response_format"]
    elif family == "openai" and model == "whisper-1":
        form["response_format"] = "verbose_json"
    if "language" in body:
        language = body["language"]
        if not isinstance(language, str) or not re.fullmatch(r"[a-zA-Z]{2}", language):
            raise GatewayError(400, "Invalid transcription language")
        form["language"] = language
    if "prompt" in body:
        if not _text(body["prompt"], 4000):
            raise GatewayError(400, "Invalid transcription prompt")
        form["prompt"] = body["prompt"]

    try:
        request = httpx.Request(
            "POST", url, data=form, files={"file": (filename, audio, media)}
        )
        content = request.read()
    except UnicodeError as exc:
        raise GatewayError(400, "Invalid transcription request") from exc
    response = await transport.send(
        url,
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
        raise errors.rejected_reply(response, "Unexpected transcription response")
    transcript = {"text": result["text"]}
    if isinstance(result.get("usage"), dict):
        transcript["usage"] = result["usage"]
    if form.get("response_format") == "verbose_json":
        for field in ("duration", "segments", "words", "language", "task"):
            if field in result:
                transcript[field] = result[field]
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=transcript,
        served_model=body["model"],
    )
