"""Vertex Express Gemini chat with a fixed publisher endpoint and API key."""

import re
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import GatewayCompletion, GatewayStream
from . import transport
from .gemini.chat import _decode, _encode
from .gemini.stream import GeminiStream

# LiteLLM 1.105.1 vertex_llm_base.py::_check_custom_proxy, provider gemini.
_BASE = "https://aiplatform.googleapis.com/v1/publishers/google"
# Express twins supported by gemini_request. Gemini 4 is not translated yet.
MODELS = frozenset(
    {
        "gemini-2.5-flash",
        "gemini-2.5-flash-lite",
        "gemini-2.5-pro",
        "gemini-3-flash-preview",
        "gemini-3.1-flash-lite",
        "gemini-3.1-pro-preview",
        "gemini-3.1-pro-preview-customtools",
        "gemini-3.5-flash",
        "gemini-3.5-flash-lite",
        "gemini-3.6-flash",
        "gemini-3.7-flash",
        "gemini-3.8-flash",
        "gemini-3.8-flash-cyber",
        "gemini-robotics-er-2-preview",
    }
)


def _url(model: str, stream: bool) -> str:
    if not isinstance(model, str) or model not in MODELS:
        raise GatewayError(400, "Unsupported Vertex Express Gemini model")
    method = "streamGenerateContent?alt=sse" if stream else "generateContent"
    return f"{_BASE}/models/{model}:{method}"


async def send_chat(
    body: dict[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> GatewayCompletion | GatewayStream:
    """Return a gateway result for an already admitted request. The key travels only in a header."""
    if (
        not isinstance(body, dict)
        or not isinstance(body.get("model"), str)
        or not body["model"].strip()
    ):
        raise GatewayError(400, "Expected Gemini model alias")
    alias = body["model"]
    stream = body.get("stream", False)
    if type(stream) is not bool:
        raise GatewayError(400, "Expected boolean stream flag")
    url = _url(model, stream)
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid Gemini credential")
    headers = {
        "x-goog-api-key": key,
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    content = _encode(body, model, stream, direct=True)
    if stream:
        opened = await transport.open_stream(
            url,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=(key,),
            translate=GeminiStream(model, alias=alias, secrets=(key,)),
        )
        return GatewayStream(
            chunks=opened,
            served_model=alias,
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    return GatewayCompletion(
        body=_decode(response.content, alias, key),
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
