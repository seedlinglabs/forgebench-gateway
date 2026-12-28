"""Buffered JSON operations with provider-owned, fixed destinations."""

import json
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport
from .request_json import strict_json

# LiteLLM 1.105.1: llms/openai/openai.py, llms/openrouter/embedding/transformation.py,
# llms/mistral/{common_utils,embedding}.py and llms/cohere/rerank_v2/transformation.py.
_MODERATE = "/v1/moderations"
_EMBED = "/v1/embeddings"
_OCR = "/v1/ocr"
_RERANK = "/v1/rerank"
ENDPOINTS: dict[tuple[str, str], str] = {
    ("openai", _MODERATE): "https://api.openai.com/v1/moderations",
    ("openai", _EMBED): "https://api.openai.com/v1/embeddings",
    ("openrouter", _EMBED): "https://openrouter.ai/api/v1/embeddings",
    ("mistral", _EMBED): "https://api.mistral.ai/v1/embeddings",
    ("mistral", _OCR): "https://api.mistral.ai/v1/ocr",
    ("cohere", _RERANK): "https://api.cohere.ai/v2/rerank",
}

# In the OpenAI SDK, the illicit category flags are nullable and some categories
# only accept the text input type. Category names themselves can grow over time.
_NULLABLE_CATEGORY_FLAGS = {"illicit", "illicit/violent"}
_TEXT_ONLY_CATEGORIES = {
    "harassment",
    "harassment/threatening",
    "hate",
    "hate/threatening",
    "illicit",
    "illicit/violent",
    "sexual/minors",
}
_CATEGORY_FIELDS = ("categories", "category_scores", "category_applied_input_types")


def _require(ok: bool, field: str) -> None:
    if not ok:
        raise GatewayError(400, f"Invalid or unsupported {field}")


def _text(value: Any) -> bool:
    return isinstance(value, str) and bool(value)


def _strings(value: Any) -> bool:
    return isinstance(value, list) and bool(value) and all(map(_text, value))


def _indexes(value: Any) -> bool:
    return (
        isinstance(value, list)
        and bool(value)
        and all(type(i) is int and i >= 0 for i in value)
    )


def _options(
    body: dict[str, Any],
    *,
    fields: set[str],
    positive: tuple[str, ...] = (),
    flags: tuple[str, ...] = (),
) -> None:
    _require(body.keys() <= fields.union({"model"}, positive, flags), "request fields")
    for field in positive:
        if field in body:
            _require(type(body[field]) is int and body[field] > 0, field)
    for field in flags:
        if field in body:
            _require(type(body[field]) is bool, field)


def _embeddings(family: str, body: dict[str, Any]) -> None:
    value = body.get("input")
    if family == "mistral":
        _options(body, fields={"input", "encoding_format"})
        _require(_text(value) or _strings(value), "input")
    else:
        _options(
            body, fields={"input", "encoding_format", "user"}, positive=("dimensions",)
        )
        _require(
            _text(value)
            or _strings(value)
            or _indexes(value)
            or (isinstance(value, list) and bool(value) and all(map(_indexes, value))),
            "input",
        )
        if "user" in body:
            _require(_text(body["user"]), "user")
    _require(
        body.get("encoding_format", "float") in ("float", "base64"), "encoding_format"
    )
    if family == "openrouter" and isinstance(value, str):
        body["input"] = [value]


def _ocr(body: dict[str, Any]) -> None:
    _options(
        body,
        fields={"document", "pages"},
        positive=("image_limit", "image_min_size"),
        flags=("include_image_base64",),
    )
    doc = body.get("document")
    if not isinstance(doc, dict):
        raise GatewayError(400, "Invalid document")
    kind = doc.get("type")
    _require(kind in ("document_url", "image_url"), "document type")
    _require(doc.keys() == {"type", kind}, "document fields")
    url = doc[kind]
    _require(_text(url) and url.startswith(("https://", "data:")), "document URL")
    if "pages" in body:
        _require(_indexes(body["pages"]), "pages")


def _rerank(body: dict[str, Any]) -> None:
    _options(
        body,
        fields={"query", "documents", "rank_fields"},
        positive=("top_n", "max_tokens_per_doc"),
        flags=("return_documents",),
    )
    _require(_text(body.get("query")) and bool(body["query"].strip()), "query")
    docs = body.get("documents")
    _require(
        isinstance(docs, list)
        and bool(docs)
        and all(
            _text(d) or (isinstance(d, dict) and _text(d.get("text"))) for d in docs
        ),
        "documents",
    )
    if "rank_fields" in body:
        _require(_strings(body["rank_fields"]), "rank_fields")


def _nonblank_text(value: Any) -> bool:
    return isinstance(value, str) and value.isprintable() and bool(value.strip())


def _valid_category_map(field: str, entries: Any) -> bool:
    if (
        not isinstance(entries, dict)
        or not entries
        or not all(map(_nonblank_text, entries))
    ):
        return False
    if field == "categories":
        return all(
            type(flag) is bool or (flag is None and name in _NULLABLE_CATEGORY_FLAGS)
            for name, flag in entries.items()
        )
    if field == "category_scores":
        return all(
            type(score) in (int, float) and 0 <= score <= 1
            for score in entries.values()
        )
    return all(
        isinstance(types, list)
        and all(
            kind == "text" or (kind == "image" and name not in _TEXT_ONLY_CATEGORIES)
            for kind in types
        )
        for name, types in entries.items()
    )


async def send_json(
    family: str,
    path: str,
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> PassthroughResult:
    """Use the resolved upstream model on the wire and the caller's alias on the way back."""
    url = ENDPOINTS.get((family, path))
    if not url:
        raise GatewayError(400, "Unsupported provider operation")
    _require(
        isinstance(body, Mapping) and _text(body.get("model")) and _text(model), "model"
    )
    _require(
        _text(key)
        and key.isascii()
        and key.isprintable()
        and not any(c.isspace() for c in key),
        "credential",
    )
    alias = body["model"]
    upstream = dict(body, model=model)
    if path == _MODERATE:
        _options(upstream, fields={"input"})
        value = upstream.get("input")
        _require(_text(value) or _strings(value), "moderation input")
    elif path == _EMBED:
        _embeddings(family, upstream)
    elif path == _OCR:
        _ocr(upstream)
    else:
        _rerank(upstream)
    try:
        content = json.dumps(
            upstream, ensure_ascii=False, allow_nan=False, separators=(",", ":")
        ).encode()
    except (TypeError, ValueError) as exc:
        raise GatewayError(400, "Invalid JSON request") from exc
    response = await transport.send(
        url,
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=content,
        timeout=timeout,
        secrets=(key,),
    )
    try:
        # A duplicate usage field must never decide billing or populate a cache.
        result = strict_json(response.content) if path in (_MODERATE, _EMBED) else response.json()
    except (ValueError, RecursionError) as exc:
        raise errors.rejected_reply(response, "Invalid JSON from provider") from exc
    field = {_MODERATE: "results", _EMBED: "data", _OCR: "pages", _RERANK: "results"}[
        path
    ]
    if (
        not isinstance(result, dict)
        or not isinstance(result.get(field), list)
        or "error" in result
    ):
        raise errors.rejected_reply(response, "Unexpected provider response")
    if path == _MODERATE:
        items = result["results"]
        count = 1 if isinstance(value, str) else len(value)
        if len(items) != count or any(
            not isinstance(item, dict) or type(item.get("flagged")) is not bool
            for item in items
        ):
            raise errors.rejected_reply(response, "Incomplete moderation response")
        if any(
            field in result and not _nonblank_text(result[field])
            for field in ("id", "model")
        ) or any(
            field in item and not _valid_category_map(field, item[field])
            for item in items
            for field in _CATEGORY_FIELDS
        ):
            raise errors.rejected_reply(response, "Invalid moderation response")
    verified = family == "openai" and path == _EMBED and result.get("model") == model
    result["model"] = alias
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=result,
        served_model=alias,
        embedding_model_verified=verified,
    )
