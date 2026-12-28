"""Buffered speech synthesis for the OpenAI-compatible audio route."""

import json
import re
from collections.abc import Mapping
from typing import Any, TypeGuard

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.media_sizing import MAX_SPEECH_CHARACTERS
from . import errors, transport

# LiteLLM 1.105.1, llms/elevenlabs/text_to_speech/transformation.py
_VOICES = {
    "alloy": "21m00Tcm4TlvDq8ikWAM",
    "amber": "5Q0t7uMcjvnagumLfvZi",
    "ash": "AZnzlk1XvdvUeBnXmlld",
    "august": "D38z5RcWu1voky8WS1ja",
    "blue": "2EiwWnXFnvU5JabPnv8n",
    "coral": "9BWtsMINqrJLrRacOk9x",
    "lily": "EXAVITQu4vr4xnSDxMaL",
    "onyx": "29vD33N1CtxCmqQRPOHJ",
    "sage": "CwhRBWXzGAHq8TQ4Fs17",
    "verse": "CYw3kZ02Hs0563khs1Fj",
}
_FORMATS = {"mp3": "mp3_44100_128", "pcm": "pcm_44100", "opus": "opus_48000_128"}


def _text(value: Any) -> TypeGuard[str]:
    return isinstance(value, str) and bool(value.strip())


def prepare_speech(
    family: str,
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
) -> tuple[str, dict[str, str], bytes]:
    """Validate and encode the complete speech request before reserving funds."""
    if family not in ("openai", "elevenlabs"):
        raise GatewayError(400, "Unsupported speech provider")
    if not isinstance(body, Mapping) or not body.keys() <= {
        "model",
        "input",
        "voice",
        "response_format",
        "speed",
    }:
        raise GatewayError(400, "Unsupported speech request fields")
    if not _text(model) or not _text(body.get("model")):
        raise GatewayError(400, "Invalid speech model")
    if not _text(key) or not key.isascii() or not key.isprintable() or " " in key:
        raise GatewayError(400, "Invalid credential")
    text = body.get("input")
    voice = body.get("voice")
    if not _text(text) or len(text) > MAX_SPEECH_CHARACTERS:
        raise GatewayError(400, "Invalid speech input")
    if not _text(voice) or len(voice) > 128:
        raise GatewayError(400, "Invalid speech voice")
    speed = body.get("speed")
    if "speed" in body and (type(speed) not in (int, float) or not 0 < speed <= 4):
        raise GatewayError(400, "Invalid speech speed")
    fmt = body.get("response_format", "mp3")
    if fmt not in ("mp3", "pcm", "opus", "wav", "flac", "aac"):
        raise GatewayError(400, "Invalid speech response_format")

    headers = {"content-type": "application/json"}
    if family == "openai":
        url = "https://api.openai.com/v1/audio/speech"
        headers["authorization"] = f"Bearer {key}"
        payload = dict(body, model=model)
    else:
        if fmt not in _FORMATS:
            raise GatewayError(400, "Unsupported ElevenLabs response_format")
        voice = voice.strip()
        if not re.fullmatch(r"[A-Za-z0-9_-]+", voice):
            raise GatewayError(400, "Invalid ElevenLabs voice ID")
        voice_id = _VOICES.get(voice.lower(), voice)
        url = f"https://api.elevenlabs.io/v1/text-to-speech/{voice_id}"
        if "response_format" in body:
            url += f"?output_format={_FORMATS[fmt]}"
        headers["xi-api-key"] = key
        payload = {"text": text, "model_id": model}
        if speed is not None:
            payload["voice_settings"] = {"speed": speed}

    try:
        content = json.dumps(payload, ensure_ascii=False, allow_nan=False).encode()
    except (TypeError, ValueError) as exc:
        raise GatewayError(400, "Invalid speech request") from exc
    return url, headers, content


async def send_prepared(
    request: tuple[str, dict[str, str], bytes], *, key: str, timeout: float, allow_missing_type: bool = False
) -> httpx.Response:
    url, headers, content = request
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    media = response.headers.get("content-type", "").split(";")[0].strip().lower()
    if not response.content or not (
        media == "application/octet-stream" or media.startswith("audio/") or (allow_missing_type and not media)
    ):
        raise errors.rejected_reply(response, "Unexpected speech provider response")
    return response


async def send_speech(
    family: str, body: Mapping[str, Any], *, model: str, key: str, timeout: float,
) -> httpx.Response:
    """Allow callers to infer a missing media type from the requested format."""
    request = prepare_speech(family, body, model=model, key=key)
    return await send_prepared(request, key=key, timeout=timeout, allow_missing_type=True)
