"""Azure OpenAI v1 embeddings using the operator's resource and deployment."""

import base64
import json
import math
import re
import struct
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import cloud_config, json_operations, transport


def _width(vector: Any, encoding: str) -> int:
    if encoding == "base64":
        if not isinstance(vector, str) or not vector:
            raise ValueError
        raw = base64.b64decode(vector, validate=True)
        if len(raw) % 4 or not all(
            math.isfinite(x) for (x,) in struct.iter_unpack("<f", raw)
        ):
            raise ValueError
        return len(raw) // 4
    if (
        not isinstance(vector, list)
        or not vector
        or not all(type(x) in (int, float) and math.isfinite(x) for x in vector)
    ):
        raise ValueError
    return len(vector)


def _normalize(result: Any, request: dict, alias: str) -> dict:
    if not isinstance(result, dict) or "error" in result:
        raise ValueError
    usage = result["usage"]
    tokens = usage["prompt_tokens"]
    if (
        type(tokens) is not int
        or not 0 <= tokens <= 2**31 - 1
        or type(usage["total_tokens"]) is not int
        or usage["total_tokens"] != tokens
    ):
        raise ValueError
    value = request["input"]
    # A flat list of token IDs represents one input.
    count = 1 if isinstance(value, str) or type(value[0]) is int else len(value)
    rows = result["data"]
    if not isinstance(rows, list) or len(rows) != count:
        raise ValueError
    dimensions = request.get("dimensions")
    seen = set()
    data = []
    for row in rows:
        index, vector = row["index"], row["embedding"]
        if type(index) is not int or not 0 <= index < count or index in seen:
            raise ValueError
        seen.add(index)
        width = _width(vector, request.get("encoding_format", "float"))
        if dimensions is not None and width != dimensions:
            raise ValueError
        dimensions = width
        data.append({"object": "embedding", "index": index, "embedding": vector})
    return {
        "object": "list",
        "model": alias,
        "data": data,
        "usage": {"prompt_tokens": tokens, "total_tokens": tokens},
    }


async def send_embeddings(
    body: Mapping[str, Any], *, model: str, key: str, timeout: float, resource: str
) -> PassthroughResult:
    try:
        cloud_config.destination("azure", {"AZURE_OPENAI_RESOURCE": resource})
    except (TypeError, ValueError):
        raise GatewayError(400, "Invalid Azure resource name") from None
    if not isinstance(model, str) or not re.fullmatch(
        r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", model
    ):
        raise GatewayError(400, "Invalid Azure deployment")
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid Azure credential")
    if type(timeout) not in (float, int) or not 0 < timeout < math.inf:
        raise GatewayError(400, "Invalid Azure timeout")
    alias = body.get("model") if isinstance(body, Mapping) else None
    if not isinstance(alias, str) or not alias.strip() or not alias.isprintable():
        raise GatewayError(400, "Expected Azure model alias")
    payload = dict(body, model=model)
    json_operations._embeddings("openai", payload)
    try:
        content = json.dumps(payload, ensure_ascii=False, allow_nan=False).encode()
    except (TypeError, ValueError):
        raise GatewayError(400, "Invalid Azure embedding request") from None

    response = await transport.send(
        f"https://{resource}.openai.azure.com/openai/v1/embeddings",
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        answer = _normalize(response.json(), payload, alias)
    except (ValueError, KeyError, TypeError, OverflowError, RecursionError):
        raise GatewayError(
            502, "Invalid Azure embedding response", upstream=True
        ) from None
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=answer,
        served_model=alias,
    )
