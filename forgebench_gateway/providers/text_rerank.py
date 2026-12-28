"""Buffered text reranking based on LiteLLM 1.105.1 llms/{voyage,jina_ai,fireworks_ai}/rerank."""

import json
import math
from collections.abc import Mapping
from typing import Any
from uuid import uuid4

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport

_VOYAGE = "https://api.voyageai.com/v1/rerank"
_JINA = "https://api.jina.ai/v1/rerank"
_FIREWORKS = "https://api.fireworks.ai/inference/v1/rerank"
_ENDPOINTS = {
    "voyage": _VOYAGE,
    "voyageai": _VOYAGE,
    "jina_ai": _JINA,
    "jina": _JINA,
    "fireworks_ai": _FIREWORKS,
}
_FIELDS = {"model", "query", "documents", "top_n", "return_documents"}


def _text(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _request(body: Mapping[str, Any], model: str, voyage: bool) -> dict[str, Any]:
    if not isinstance(body, Mapping) or not body.keys() <= _FIELDS:
        raise GatewayError(400, "Unsupported rerank request fields")
    if not _text(model) or not _text(body.get("model")) or not _text(body.get("query")):
        raise GatewayError(400, "Expected nonempty rerank model and query")
    docs = body.get("documents")
    if not isinstance(docs, list) or not docs or not all(map(_text, docs)):
        raise GatewayError(400, "Expected nonempty text documents")
    payload = dict(body, model=model)
    if "top_n" in body:
        limit = body["top_n"]
        if type(limit) is not int or not 1 <= limit <= len(docs):
            raise GatewayError(400, "Invalid top_n")
        if voyage:
            payload["top_k"] = payload.pop("top_n")
    if "return_documents" in body and type(body["return_documents"]) is not bool:
        raise GatewayError(400, "Invalid return_documents")
    return payload


def _normalize(raw: Any, body: Mapping[str, Any], endpoint: str) -> dict[str, Any]:
    if not isinstance(raw, dict) or "error" in raw:
        raise ValueError
    docs = body["documents"]
    if endpoint == _FIREWORKS:
        rows = raw.get("data") or raw.get("results")
    else:
        rows = raw["data" if endpoint == _VOYAGE else "results"]
    if not isinstance(rows, list) or len(rows) != body.get("top_n", len(docs)):
        raise ValueError
    tokens = raw["usage"]["total_tokens"]
    if type(tokens) is not int or tokens < 0:
        raise ValueError
    billed = {"total_tokens": tokens}
    prompt, completion = tokens, 0
    if endpoint == _FIREWORKS:
        # LiteLLM exposes search_units. Unit settlement also needs total_tokens.
        billed["search_units"] = tokens
        prompt = raw["usage"].get("prompt_tokens", 0)
        completion = raw["usage"].get("completion_tokens", 0)
        if any(type(n) is not int or n < 0 for n in (prompt, completion)):
            raise ValueError
    if "id" in raw and not _text(raw["id"]):
        raise ValueError
    results = []
    seen = set()
    for row in rows:
        index, score = row["index"], row["relevance_score"]
        if type(index) is not int or not 0 <= index < len(docs) or index in seen:
            raise ValueError
        seen.add(index)
        if type(score) not in (int, float) or not math.isfinite(score):
            raise ValueError
        item = {"index": index, "relevance_score": score}
        if "document" in row:
            doc = row["document"]
            if isinstance(doc, dict):
                doc = doc.get("text")
            if not _text(doc):
                raise ValueError
        if body.get("return_documents", "document" in row):
            # Use the original text even if the provider truncated or omitted it.
            item["document"] = {"text": docs[index]}
        results.append(item)
    return {
        "id": raw.get("id") or str(uuid4()),
        "model": body["model"],
        "results": results,
        "meta": {
            "billed_units": billed,
            "tokens": {"input_tokens": prompt, "output_tokens": completion},
        },
    }


async def send_rerank(
    family: str,
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> PassthroughResult:
    if family not in _ENDPOINTS:
        raise GatewayError(400, "Unsupported rerank provider")
    if not _text(key) or not key.isascii() or not key.isprintable() or " " in key:
        raise GatewayError(400, "Invalid credential")
    endpoint = _ENDPOINTS[family]
    payload = _request(body, model, endpoint == _VOYAGE)
    if endpoint == _FIREWORKS:
        name = model.removeprefix("fireworks_ai/").removeprefix("fireworks/")
        if not _text(name):
            raise GatewayError(400, "Invalid Fireworks rerank model")
        payload["model"] = f"fireworks/{name}"
    try:
        content = json.dumps(payload, ensure_ascii=False).encode()
    except ValueError as exc:
        raise GatewayError(400, "Invalid rerank request") from exc
    response = await transport.send(
        endpoint,
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        answer = _normalize(response.json(), body, endpoint)
    except (ValueError, KeyError, TypeError, OverflowError, RecursionError) as exc:
        raise errors.rejected_reply(response, "Invalid rerank response") from exc
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=answer,
        served_model=body["model"],
    )
