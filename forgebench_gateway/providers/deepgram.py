"""Buffered prerecorded transcription via Deepgram's Listen API."""

import math
import re
from collections.abc import Mapping
from itertools import groupby
from typing import Any
from urllib.parse import urlencode

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import transport

# LiteLLM 1.105.1, llms/deepgram/audio_transcription/transformation.py
_FIELDS = {
    "model",
    "file",
    "filename",
    "content_type",
    "language",
    "prompt",
    "response_format",
}


def _seconds(value: Any) -> float:
    if type(value) not in (int, float) or not math.isfinite(value) or value < 0:
        raise ValueError
    return value


def _transcript(data: Any, language: str | None) -> dict[str, Any]:
    if not isinstance(data, dict) or "error" in data or "err_code" in data:
        raise ValueError
    channel = data["results"]["channels"][0]
    alternative = channel["alternatives"][0]
    text = alternative["transcript"]
    detected = channel.get("detected_language") or language or "en"
    if not isinstance(text, str) or not isinstance(detected, str):
        raise TypeError
    result = {
        "text": text,
        "task": "transcribe",
        "language": detected,
        "duration": _seconds(data["metadata"]["duration"]),
    }
    if "words" in alternative:
        words = alternative["words"]
        if not isinstance(words, list):
            raise ValueError
        timings = []
        for item in words:
            word = item["word"]
            start, end = _seconds(item["start"]), _seconds(item["end"])
            if not isinstance(word, str) or end < start:
                raise ValueError
            timings.append({"word": word, "start": start, "end": end})
        result["words"] = timings
        if words and "speaker" in words[0]:
            if "paragraphs" in alternative:
                rendered = alternative["paragraphs"]["transcript"]
                if not isinstance(rendered, str):
                    raise ValueError
            else:
                # Preserve the final speaker block spacing of LiteLLM 1.105.1.
                turns = []
                for speaker, group in groupby(
                    words, key=lambda entry: entry["speaker"]
                ):
                    if type(speaker) is not int or speaker < 0:
                        raise ValueError
                    line = " ".join(
                        entry.get("punctuated_word", entry["word"]) for entry in group
                    )
                    turns.append(f"Speaker {speaker}: {line}")
                turns[-1] = "\n" + turns[-1] + "\n"
                rendered = "\n".join(turns)
            result["text"] = rendered
    return result


async def send_transcription(
    body: Mapping[str, Any], *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Return the parsed transcript. The audio route renders the requested format."""
    if not isinstance(body, Mapping) or not body.keys() <= _FIELDS:
        raise GatewayError(400, "Unsupported transcription request fields")
    for value in (model, body.get("model"), body.get("filename")):
        if not isinstance(value, str) or not value.strip() or not value.isprintable():
            raise GatewayError(400, "Invalid transcription model or filename")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid credential")
    audio = body.get("file")
    if not isinstance(audio, bytes) or not audio:
        raise GatewayError(400, "Invalid transcription file")
    media = body.get("content_type")
    if not isinstance(media, str) or not media.isascii() or not media.isprintable():
        raise GatewayError(400, "Invalid transcription content type")
    # Browser recordings can include codec parameters. Send only the media type.
    media = media.partition(";")[0].strip()
    if not re.fullmatch(
        r"(?i)(?:audio/[a-z0-9.+_-]+|video/(?:mp4|webm)|application/octet-stream)",
        media,
    ):
        raise GatewayError(400, "Invalid transcription content type")
    if body.get("prompt") is not None:
        raise GatewayError(400, "Deepgram does not support prompt")
    if body.get("response_format", "json") not in ("json", "verbose_json"):
        raise GatewayError(400, "Unsupported transcription response_format")
    query = {"model": model}
    language = body.get("language")
    if language is not None:
        if (
            not isinstance(language, str)
            or len(language) > 35
            or not re.fullmatch(r"[A-Za-z]{2,3}(-[A-Za-z0-9]{2,8})*", language)
        ):
            raise GatewayError(400, "Invalid transcription language")
        query["language"] = language

    response = await transport.send(
        f"https://api.deepgram.com/v1/listen?{urlencode(query)}",
        headers={"authorization": f"Token {key}", "content-type": media},
        content=audio,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        result = _transcript(response.json(), language)
    except (
        ValueError,
        KeyError,
        IndexError,
        TypeError,
        OverflowError,
        RecursionError,
    ) as exc:
        raise GatewayError(
            502, "Invalid Deepgram transcription response", upstream=True
        ) from exc
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=result,
        served_model=body["model"],
    )
