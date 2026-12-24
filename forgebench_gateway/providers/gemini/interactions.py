"""Gemini Developer Interactions create requests and stateless standalone transport.

Wire contract from LiteLLM 1.105.1 llms/gemini/interactions/transformation.py
and types/interactions/generated.py (see LICENSE.litellm).
"""

import json
from dataclasses import dataclass, field

from ...gateway_core.errors import GatewayError
from ...gateway_core.results import PassthroughResult
from .. import transport
from ..streams import SseEvents

PATH = "/v1beta/interactions"
_URL = "https://generativelanguage.googleapis.com" + PATH
# Explicit supported_endpoints in the pinned Gemini catalog.
_MODELS = ("gemini-omni-1.1-flash", "gemini-omni-flash-preview")
# Only this ID is demonstrated as an agent in pinned interactions/main.py.
_AGENT = "deep-research-pro-preview-12-2025"
_COMMON = {
    "input",
    "stream",
    "store",
    "background",
    "previous_interaction_id",
    "tools",
    "system_instruction",
    "response_format",
    "response_modalities",
}


@dataclass(frozen=True)
class InteractionRequest:
    url: str
    headers: dict[str, str] = field(repr=False)
    content: bytes = field(repr=False)
    method: str = field(default="POST", init=False)


def interaction_request(
    body: dict, *, api_key: str, action: str = "create"
) -> InteractionRequest:
    """Accept the current revision only. Nested native content is provider-validated."""
    if action != "create":
        raise ValueError("Unsupported Gemini interaction action")
    if not isinstance(body, dict) or ("model" in body) == ("agent" in body):
        raise ValueError("Specify exactly one Gemini model or agent")
    if (
        not isinstance(api_key, str)
        or not api_key.isascii()
        or not api_key.isprintable()
        or not api_key
        or " " in api_key
    ):
        raise ValueError("Invalid Gemini API key")
    for key in ("stream", "background", "store"):
        if key in body and not isinstance(body[key], bool):
            raise ValueError(f"{key} must be boolean")
    if body.get("background") and body.get("store") is False:
        raise ValueError("Background interactions require storage")

    if "agent" in body:
        if body["agent"] != _AGENT:
            raise ValueError("Unsupported Gemini agent")
        if not body.get("background"):
            raise ValueError("Deep Research requires explicit background=true")
        if "agent_config" in body:
            config = body["agent_config"]
            if (
                not isinstance(config, dict)
                or config.get("type") != "deep-research"
                or config.keys() - {"type", "thinking_summaries"}
                or config.get("thinking_summaries", "auto") not in ("auto", "none")
            ):
                raise ValueError("Unsupported Deep Research configuration")
        allowed = _COMMON | {"agent", "agent_config"}
    else:
        if body["model"] not in _MODELS:
            raise ValueError("Unsupported Gemini interaction model")
        if "generation_config" in body:
            config = body["generation_config"]
            if not isinstance(config, dict) or "image_config" in config:
                raise ValueError("Use native generation_config and response_format")
        allowed = _COMMON | {"model", "generation_config", "environment"}
    if body.keys() - allowed:
        raise ValueError("Unsupported Gemini interaction fields")

    value = body.get("input")
    if not (
        isinstance(value, str)
        and value.strip()
        or isinstance(value, dict)
        and value
        or isinstance(value, list)
        and value
        and all(isinstance(v, dict) and v for v in value)
    ):
        raise ValueError("Expected native interaction input")
    try:
        payload = {k: v for k, v in body.items() if v is not None}
        if payload.get("generation_config") == {}:
            del payload["generation_config"]
        content = json.dumps(payload, allow_nan=False).encode()
    except (ValueError, TypeError, RecursionError):
        raise ValueError("Invalid interaction JSON") from None
    return InteractionRequest(
        url=_URL + ("?alt=sse" if body.get("stream") else ""),
        headers={
            "Content-Type": "application/json",
            "Api-Revision": "2026-05-20",
            "x-goog-api-key": api_key,
        },
        content=content,
    )


class _InteractionStream:
    """Inspect whole frames so credentials split across network reads stay private."""

    def __init__(self, key: str):
        self.events = SseEvents()
        self.secret = key.encode()

    def _frame(self, frame):
        if self.secret in frame.raw:
            return b'event: error\ndata: {"event_type":"error","error":{"message":"Invalid upstream event"}}\n\n'
        return frame.raw

    def feed(self, chunk: bytes) -> bytes:
        return b"".join(self._frame(frame) for frame in self.events.feed(chunk))

    def finish(self) -> bytes:
        tail = self.events.finish()
        return self._frame(tail) if tail else b""


async def send_stateless(
    body: dict, *, model: str, key: str, timeout: float
) -> PassthroughResult:
    """Keep stored jobs, references to prior provider state and paid tools off this route."""
    if (
        model not in _MODELS
        or body.keys()
        - {
            "model",
            "input",
            "stream",
            "store",
            "system_instruction",
            "response_format",
            "response_modalities",
            "generation_config",
        }
        or body.get("store", False) is not False
        or not isinstance(body.get("input"), str)
    ):
        raise GatewayError(400, "Expected a stateless Gemini Omni text request")
    try:
        req = interaction_request({**body, "model": model, "store": False}, api_key=key)
    except ValueError as exc:
        raise GatewayError(400, str(exc)) from exc
    kwargs = {
        "headers": req.headers,
        "content": req.content,
        "timeout": timeout,
        "secrets": (key,),
    }
    if body.get("stream"):
        opened = await transport.open_stream(
            req.url, **kwargs, translate=_InteractionStream(key)
        )
        return PassthroughResult(
            status_code=opened.response.status_code,
            headers={},
            chunks=opened,
            served_model=body["model"],
        )
    response = await transport.send(req.url, **kwargs)
    try:
        data = response.json()
    except (ValueError, RecursionError) as exc:
        raise GatewayError(
            502, "Invalid Gemini interaction JSON", upstream=True
        ) from exc
    if (
        not isinstance(data, dict)
        or not isinstance(data.get("id"), str)
        or not data["id"]
        or not isinstance(data.get("status"), str)
        or not data["status"]
        or key.encode() in response.content
    ):
        raise GatewayError(502, "Invalid Gemini interaction", upstream=True)
    return PassthroughResult(
        status_code=response.status_code,
        headers={},
        json_body=data,
        served_model=body["model"],
    )
