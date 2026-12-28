"""LiteLLM 1.105.1 llms/jina_ai/embedding and llms/together_ai/embed.

DeepInfra uses the OpenAI-compatible base from llms/deepinfra/chat.
"""

import base64
import json
import math
import re
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import azure_embeddings, customer_gateway, errors, json_operations, transport
from .request_json import strict_json

_ENDPOINTS = {
    "fireworks_ai": "https://api.fireworks.ai/inference/v1/embeddings",
    "deepinfra": "https://api.deepinfra.com/v1/openai/embeddings",
    "jina_ai": "https://api.jina.ai/v1/embeddings",
    "together_ai": "https://api.together.ai/v1/embeddings",
}


def _texts(value: Any, provider: str) -> list[str]:
    items = [value] if isinstance(value, str) else value
    if (
        not isinstance(items, list)
        or not items
        or not all(isinstance(item, str) and item.strip() for item in items)
    ):
        raise GatewayError(400, f"Invalid {provider} input")
    return items


def _jina_input(value: Any) -> list:
    items = _texts(value, "Jina")
    if not any(item.startswith("data:image/") for item in items):
        return items
    parts = []
    for item in items:
        if not item.startswith("data:image/"):
            parts.append({"text": item})
            continue
        prefix, _, image = item.partition(",")
        try:
            raw = base64.b64decode(image, validate=True)
            if (
                not prefix.endswith(";base64")
                or not raw
                or base64.b64encode(raw).decode("ascii") != image
            ):
                raise ValueError
        except ValueError:
            raise GatewayError(400, "Invalid Jina image") from None
        parts.append({"image": image})
    return parts


def _payload(body: Mapping[str, Any], model: str, key: str, timeout: float) -> tuple[str, dict]:
    alias = body.get("model") if isinstance(body, Mapping) else None
    if not all(
        isinstance(s, str) and s.strip() and s.isprintable() for s in (alias, model)
    ):
        raise GatewayError(400, "Invalid embedding model")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid credential")
    if type(timeout) not in (int, float) or not 0 < timeout < math.inf:
        raise GatewayError(400, "Invalid timeout")

    return alias, dict(body, model=model)


def _encode(payload: dict) -> bytes:
    try:
        return json.dumps(payload, ensure_ascii=False, allow_nan=False).encode()
    except (TypeError, ValueError):
        raise GatewayError(400, "Invalid embedding request") from None


def prepare_customer(body: Mapping[str, Any], *, model: str, key: str, timeout: float):
    """Prepare a text-only request for the operator's standalone gateway."""
    alias, payload = _payload(body, model, key, timeout)
    _texts(payload.get("input"), "embedding")
    json_operations._embeddings("openai", payload)
    content = _encode(payload)

    async def send(_body, *, model, key, timeout, host=""):
        try:
            customer_gateway.destination(host)
        except (TypeError, ValueError):
            raise GatewayError(400, "Invalid embedding host") from None
        return await _send(
            customer_gateway.EMBEDDINGS, f"https://{host}/v1/embeddings",
            alias, payload, content, key=key, timeout=timeout,
        )

    return send


def _customer_result(raw: bytes) -> dict:
    result = strict_json(raw)
    # Normalization removes extra counters. Never turn conflicting evidence
    # into apparently verified, input-only usage by dropping those fields.
    usage = result["usage"]
    if (
        not isinstance(usage, dict)
        or usage.keys() - {"prompt_tokens", "total_tokens", "completion_tokens"}
        or type(usage.get("completion_tokens", 0)) is not int
        or usage.get("completion_tokens", 0) != 0
        or "meta" in result
    ):
        raise ValueError
    return result


async def send_embeddings(
    family: str, body: Mapping[str, Any], *, model: str, key: str, timeout: float
) -> PassthroughResult:
    if not isinstance(family, str) or family not in _ENDPOINTS:
        raise GatewayError(400, "Unsupported embedding provider")
    alias, payload = _payload(body, model, key, timeout)
    if family == "jina_ai":
        json_operations._options(payload, fields={"input"}, positive=("dimensions",))
        payload["input"] = _jina_input(payload.get("input"))
    elif family == "fireworks_ai":
        # LiteLLM 1.105.1 llms/fireworks_ai/embed decides from the upstream ID.
        json_operations._options(
            payload,
            fields={"input"},
            positive=("dimensions",) if "nomic-ai" in model else (),
        )
        _texts(payload.get("input"), "Fireworks")
    elif family == "deepinfra":
        json_operations._options(payload, fields={"input", "encoding_format"})
        _texts(payload.get("input"), "DeepInfra")
        if payload.get("encoding_format", "float") != "float":
            raise GatewayError(400, "Invalid DeepInfra encoding")
    else:
        json_operations._embeddings("openai", payload)
    return await _send(family, _ENDPOINTS[family], alias, payload, _encode(payload), key=key, timeout=timeout)


async def _send(
    family: str, url: str, alias: str, payload: dict, content: bytes, *, key: str, timeout: float
) -> PassthroughResult:
    response = await transport.send(
        url,
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        result = (
            _customer_result(response.content)
            if family == customer_gateway.EMBEDDINGS else response.json()
        )
        # Jina may report only total_tokens for the embedded inputs.
        if family == "jina_ai" and isinstance(result, dict):
            usage = result.get("usage")
            if isinstance(usage, dict):
                usage.setdefault("prompt_tokens", usage["total_tokens"])
        answer = azure_embeddings._normalize(result, payload, alias)
    except (ValueError, KeyError, TypeError, OverflowError, RecursionError):
        raise errors.rejected_reply(response, "Invalid embedding response") from None
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=answer,
        served_model=alias,
    )
