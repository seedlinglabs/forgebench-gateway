"""Buffered Voxtral transcription based on LiteLLM 1.105.1's Mistral adapter."""

import math
import re
from collections.abc import Mapping
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import transport
from .transcription import _FILENAME, _MEDIA, MAX_FILE_BYTES, _text

_URL = "https://api.mistral.ai/v1/audio/transcriptions"
_FIELDS = {
    "model",
    "file",
    "filename",
    "content_type",
    "language",
    "response_format",
    "diarize",
    "timestamp_granularities",
}


def _transcript(data: Any) -> dict[str, Any]:
    if (
        not isinstance(data, dict)
        or "error" in data
        or not isinstance(data.get("text"), str)
    ):
        raise ValueError
    result = {"text": data["text"]}
    if "language" in data:
        if data["language"] is not None and not _text(data["language"], 64):
            raise ValueError
        result["language"] = data["language"]
    usage = data.get("usage")
    if isinstance(usage, dict) and usage.get("prompt_audio_seconds") is not None:
        seconds = usage["prompt_audio_seconds"]
        if (
            type(seconds) not in (int, float)
            or not math.isfinite(seconds)
            or seconds < 0
        ):
            raise ValueError
        result["duration"] = seconds
    if "segments" in data:
        segments = data["segments"]
        if not isinstance(segments, list):
            raise ValueError
        for segment in segments:
            if not isinstance(segment, dict) or not isinstance(
                segment.get("text"), str
            ):
                raise TypeError
            start, end = segment.get("start"), segment.get("end")
            for value in (start, end):
                if type(value) not in (int, float) or not math.isfinite(value):
                    raise ValueError
            if start < 0 or end < start:
                raise ValueError
        result["segments"] = segments
    return result


async def send_transcription(
    body: Mapping[str, Any], *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Upload one file using only the resolved model and credential."""
    if not isinstance(body, Mapping) or not body.keys() <= _FIELDS:
        raise GatewayError(400, "Unsupported transcription request fields")
    for value in (model, body.get("model")):
        if not _text(value, 256) or not value.isprintable():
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

    form = {"model": model}
    if "timestamp_granularities" in body:
        if body["timestamp_granularities"] not in ("segment", ["segment"]):
            raise GatewayError(400, "Expected segment timestamps")
        form["timestamp_granularities"] = "segment"
    if "diarize" in body:
        flag = body["diarize"]
        if type(flag) is bool:
            flag = str(flag).lower()
        if flag not in ("true", "false"):
            raise GatewayError(400, "Invalid diarize option")
        if flag == "true" and "timestamp_granularities" not in form:
            raise GatewayError(400, "Diarization requires segment timestamps")
        form["diarize"] = flag
    if "language" in body:
        language = body["language"]
        if not isinstance(language, str) or not re.fullmatch("[A-Za-z]{2}", language):
            raise GatewayError(400, "Invalid transcription language")
        form["language"] = language
    if "response_format" in body:
        if body["response_format"] not in ("json", "verbose_json"):
            raise GatewayError(400, "Unsupported transcription response_format")
        form["response_format"] = body["response_format"]

    request = httpx.Request(
        "POST", _URL, data=form, files={"file": (filename, audio, media)}
    )
    response = await transport.send(
        _URL,
        headers={
            "authorization": f"Bearer {key}",
            "accept": "application/json",
            "content-type": request.headers["content-type"],
        },
        content=request.read(),
        timeout=timeout,
        secrets=(key,),
    )
    try:
        transcript = _transcript(response.json())
    except (TypeError, ValueError, OverflowError, RecursionError) as exc:
        raise GatewayError(
            502, "Invalid Mistral transcription response", upstream=True
        ) from exc
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=transcript,
        served_model=body["model"],
    )
