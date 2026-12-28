"""Text-only adapters based on LiteLLM 1.105.1 cohere/embed and voyage/embedding."""

import base64
import json
import math
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport

_ENDPOINTS = {
    "cohere": "https://api.cohere.ai/v2/embed",
    "voyage": "https://api.voyageai.com/v1/embeddings",
    "voyageai": "https://api.voyageai.com/v1/embeddings",
}


def _text(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _request(family: str, body: Mapping[str, Any], model: str) -> tuple[dict, int]:
    value = body.get("input")
    texts = [value] if isinstance(value, str) else value
    if not isinstance(texts, list) or not texts or not all(map(_text, texts)):
        raise GatewayError(400, "Expected nonempty text input")
    allowed = {"model", "input", "dimensions", "encoding_format", "input_type"}
    payload: dict[str, Any] = {"model": model}
    size_field = "dimensions"
    if "output_dimension" in body:
        if "dimensions" in body:
            raise GatewayError(400, "Specify only one dimension parameter")
        size_field = "output_dimension"
        allowed.add(size_field)
    if size_field in body:
        size = body[size_field]
        if type(size) is not int or size <= 0:
            raise GatewayError(400, "Invalid dimensions")
        payload["output_dimension"] = size
    encoding = body.get("encoding_format", "float")
    if family == "cohere":
        allowed.add("truncate")
        mode = body.get("input_type", "search_document")
        if mode not in (
            "search_document",
            "search_query",
            "classification",
            "clustering",
        ):
            raise GatewayError(400, "Invalid Cohere input_type")
        payload.update(texts=texts, input_type=mode)
        if "embedding_types" in body:
            allowed.add("embedding_types")
            if "encoding_format" in body:
                raise GatewayError(400, "Specify only one encoding parameter")
            encoding = body["embedding_types"]
            if not isinstance(encoding, list):
                raise GatewayError(400, "Expected a list of embedding types")
        # The gateway returns exactly one vector per input.
        if isinstance(encoding, list):
            if len(encoding) != 1:
                raise GatewayError(400, "Expected one embedding type")
            encoding = encoding[0]
        if encoding not in ("float", "base64", "int8", "uint8", "binary", "ubinary"):
            raise GatewayError(400, "Unsupported Cohere embedding type")
        if "encoding_format" in body or "embedding_types" in body:
            payload["embedding_types"] = [encoding]
        if "truncate" in body:
            if body["truncate"] not in ("NONE", "START", "END"):
                raise GatewayError(400, "Invalid truncate")
            payload["truncate"] = body["truncate"]
    else:
        if encoding not in ("float", "base64"):
            raise GatewayError(400, "Unsupported encoding_format")
        allowed.update(("truncation", "output_dtype"))
        if "output_dtype" in body:
            dtype = body["output_dtype"]
            if dtype not in ("float", "int8", "uint8", "binary", "ubinary"):
                raise GatewayError(400, "Invalid Voyage output_dtype")
            payload["output_dtype"] = dtype
        payload["input"] = value
        if "input_type" in body and body["input_type"] not in ("query", "document"):
            raise GatewayError(400, "Invalid Voyage input_type")
        if "truncation" in body and type(body["truncation"]) is not bool:
            raise GatewayError(400, "Invalid truncation")
        for name in ("input_type", "truncation", "encoding_format"):
            if name in body:
                payload[name] = body[name]
    if not body.keys() <= allowed:
        raise GatewayError(400, "Unsupported embedding request fields")
    return payload, len(texts)


def _normalize(family: str, result: Any, count: int, encoding: str, alias: str) -> dict:
    if not isinstance(result, dict) or "error" in result:
        raise ValueError
    if family == "cohere":
        vectors = result["embeddings"]
        if isinstance(vectors, dict):
            vectors = vectors[encoding]
        elif encoding not in ("float", "base64"):
            raise ValueError
        if not isinstance(vectors, list):
            raise ValueError
        rows = [{"index": i, "embedding": v} for i, v in enumerate(vectors)]
        tokens = result["meta"]["billed_units"]["input_tokens"]
    else:
        rows = result["data"]
        tokens = result["usage"]["total_tokens"]
    if (
        type(tokens) is not int
        or tokens < 0
        or not isinstance(rows, list)
        or len(rows) != count
    ):
        raise ValueError
    data = []
    seen = set()
    for row in rows:
        index, vector = row["index"], row["embedding"]
        if type(index) is not int or not 0 <= index < count or index in seen:
            raise ValueError
        seen.add(index)
        if encoding == "base64":
            if not _text(vector) or not base64.b64decode(vector, validate=True):
                raise ValueError
        elif not isinstance(vector, list) or not vector:
            raise ValueError
        elif encoding in ("int8", "uint8", "binary", "ubinary"):
            low = -128 if encoding in ("int8", "binary") else 0
            if not all(type(x) is int and low <= x <= low + 255 for x in vector):
                raise ValueError
        elif not all(type(x) in (int, float) and math.isfinite(x) for x in vector):
            raise ValueError
        data.append({"object": "embedding", "index": index, "embedding": vector})
    return {
        "object": "list",
        "model": alias,
        "data": data,
        "usage": {"prompt_tokens": tokens, "total_tokens": tokens},
    }


async def send_embeddings(
    family: str,
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> PassthroughResult:
    if family not in _ENDPOINTS:
        raise GatewayError(400, "Unsupported embedding provider")
    if (
        not isinstance(body, Mapping)
        or not _text(body.get("model"))
        or not _text(model)
    ):
        raise GatewayError(400, "Invalid embedding model")
    if not _text(key) or not key.isascii() or not key.isprintable() or " " in key:
        raise GatewayError(400, "Invalid credential")
    payload, count = _request(family, body, model)
    alias = body["model"]
    if family == "cohere":
        encoding = payload.get("embedding_types", ["float"])[0]
    elif payload.get("encoding_format") == "base64":
        encoding = "base64"
    else:
        encoding = payload.get("output_dtype", "float")
    try:
        content = json.dumps(payload, ensure_ascii=False).encode()
    except ValueError as exc:
        raise GatewayError(400, "Invalid embedding request") from exc
    response = await transport.send(
        _ENDPOINTS[family],
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        answer = _normalize(family, response.json(), count, encoding, alias)
    except (ValueError, KeyError, TypeError, OverflowError, RecursionError) as exc:
        raise errors.rejected_reply(response, "Invalid embedding response") from exc
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=answer,
        served_model=alias,
    )
