"""Text embeddings via Gemini embedContent/batchEmbedContents and Vertex predict.

Wire formats follow LiteLLM 1.105.1 llms/vertex_ai/{gemini,vertex}_embeddings.
"""

import base64
import json
import math
import re
import struct
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport
from .vertex_chat import _PROJECT, _REGION

EMBEDDING_MODEL = re.compile(
    r"(?:gemini-embedding-|text-(?:multilingual-)?embedding-|embedding-|textembedding-gecko@)[a-zA-Z0-9][a-zA-Z0-9_.-]*"
)
_TASKS = (
    "RETRIEVAL_DOCUMENT",
    "RETRIEVAL_QUERY",
    "SEMANTIC_SIMILARITY",
    "CLASSIFICATION",
    "CLUSTERING",
    "QUESTION_ANSWERING",
    "FACT_VERIFICATION",
    "CODE_RETRIEVAL_QUERY",
)

# The title is encoded once per input in both provider protocols. Bound
# repeated copies separately from the caller's own request size.
_MAX_REPEATED_TITLE_BYTES = 4 * 1024 * 1024


def validate_title(title: Any, count: int) -> None:
    if not _text(title) or count <= 0:
        raise GatewayError(400, "Expected a retrieval document title and text inputs")
    if count == 1:
        return
    if len(title) * (count - 1) <= _MAX_REPEATED_TITLE_BYTES:
        try:
            size = len(json.dumps(title, ensure_ascii=False).encode())
        except UnicodeError as exc:
            raise GatewayError(400, "Invalid embedding title") from exc
        if size * (count - 1) <= _MAX_REPEATED_TITLE_BYTES:
            return
    raise GatewayError(400, "Repeated embedding titles exceed the batch byte limit")


def _text(value: Any) -> bool:
    return isinstance(value, str) and bool(value.strip())


def _request(body: Mapping[str, Any], model: str, vertex: bool) -> tuple[dict, int]:
    if body.keys() - {
        "model",
        "input",
        "encoding_format",
        "dimensions",
        "task_type",
        "input_type",
        "title",
    }:
        raise GatewayError(400, "Unsupported embedding request fields")
    if body.get("encoding_format", "float") not in ("float", "base64"):
        raise GatewayError(400, "Unsupported encoding_format")
    value = body.get("input")
    texts = [value] if isinstance(value, str) else value
    if not isinstance(texts, list) or not texts or not all(map(_text, texts)):
        raise GatewayError(400, "Expected nonempty text input")
    if vertex and model.startswith("gemini-embedding-") and len(texts) > 1:
        raise GatewayError(400, "Vertex Gemini embeddings require one text per request")

    params = {}
    if "dimensions" in body:
        size = body["dimensions"]
        if type(size) is not int or size <= 0:
            raise GatewayError(400, "Invalid dimensions")
        params["outputDimensionality"] = size
    options = {}
    task = None
    if "task_type" in body or "input_type" in body:
        task = body.get("task_type", body.get("input_type"))
        if task not in _TASKS or body.get("input_type", task) != task:
            raise GatewayError(400, "Invalid embedding task")
        options["task_type" if vertex else "taskType"] = task
    if "title" in body:
        if task != "RETRIEVAL_DOCUMENT":
            raise GatewayError(400, "Expected a retrieval document title")
        validate_title(body["title"], len(texts))
        options["title"] = body["title"]

    if vertex:
        payload = {"instances": [{"content": t, **options} for t in texts]}
        if params:
            payload["parameters"] = params
        return payload, len(texts)
    requests = [
        {
            "model": f"models/{model}",
            "content": {"parts": [{"text": t}]},
            **options,
            **params,
        }
        for t in texts
    ]
    return (requests[0] if len(texts) == 1 else {"requests": requests}), len(texts)


def _tokens(value: Any) -> int | None:
    if value is None:
        return None
    # Vertex predict can serialize whole token counts as JSON floats.
    if type(value) is float and value.is_integer():
        value = int(value)
    if type(value) is not int or not 0 <= value <= 2**31 - 1:
        raise ValueError
    return value


def _normalize(result: Any, vertex: bool, count: int, alias: str) -> dict:
    if not isinstance(result, dict) or "error" in result:
        raise ValueError
    rows = (
        result["predictions"]
        if vertex
        else ([result["embedding"]] if count == 1 else result["embeddings"])
    )
    if not isinstance(rows, list) or len(rows) != count:
        raise ValueError
    data = []
    counts = []
    for index, row in enumerate(rows):
        embedding = row["embeddings"] if vertex else row
        vector = embedding["values"]
        if (
            not isinstance(vector, list)
            or not vector
            or (data and len(vector) != len(data[0]["embedding"]))
            or not all(type(x) in (int, float) and math.isfinite(x) for x in vector)
        ):
            raise ValueError
        data.append({"object": "embedding", "index": index, "embedding": vector})
        if vertex:
            stats = embedding.get("statistics", {})
            if not isinstance(stats, dict):
                raise ValueError
            tokens = _tokens(stats.get("token_count"))
            if tokens is not None:
                counts.append(tokens)

    answer: dict[str, Any] = {"object": "list", "model": alias, "data": data}
    if vertex:
        prompt = total = _tokens(sum(counts)) if len(counts) == count else None
    else:
        usage = result.get("usageMetadata", {})
        if not isinstance(usage, dict):
            raise ValueError
        prompt = _tokens(usage.get("promptTokenCount"))
        total = _tokens(usage.get("totalTokenCount"))
        if prompt is None:
            prompt = total
        if total is None:
            total = prompt
        if total is not None and total < prompt:
            raise ValueError
    if prompt is not None:
        answer["usage"] = {"prompt_tokens": prompt, "total_tokens": total}
    return answer


async def send_embeddings(
    family: str,
    body: Mapping[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
    project: str | None = None,
    location: str | None = None,
) -> PassthroughResult:
    if family not in ("gemini", "vertex"):
        raise GatewayError(400, "Unsupported embedding provider")
    if (
        not isinstance(body, Mapping)
        or not _text(body.get("model"))
        or not _text(model)
        or not EMBEDDING_MODEL.fullmatch(model)
    ):
        raise GatewayError(400, "Invalid embedding model")
    vertex = family == "vertex"
    pattern = r"[A-Za-z0-9._~+/-]+=*" if vertex else r"[!-~]+"
    if not isinstance(key, str) or not re.fullmatch(pattern, key):
        raise GatewayError(400, "Invalid credential")
    payload, count = _request(body, model, vertex)
    headers = {"content-type": "application/json"}
    if vertex:
        if not isinstance(project, str) or not _PROJECT.fullmatch(project):
            raise GatewayError(400, "Invalid Vertex project")
        if (
            not isinstance(location, str)
            or len(location + "-aiplatform") > 63
            or not _REGION.fullmatch(location)
        ):
            raise GatewayError(400, "Invalid Vertex region")
        url = (
            f"https://{location}-aiplatform.googleapis.com/v1/projects/{project}"
            f"/locations/{location}/publishers/google/models/{model}:predict"
        )
        headers["authorization"] = f"Bearer {key}"
    else:
        method = "embedContent" if count == 1 else "batchEmbedContents"
        url = (
            f"https://generativelanguage.googleapis.com/v1beta/models/{model}:{method}"
        )
        headers["x-goog-api-key"] = key
    try:
        content = json.dumps(payload, ensure_ascii=False).encode()
    except ValueError as exc:
        raise GatewayError(400, "Invalid embedding request") from exc
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    try:
        answer = _normalize(response.json(), vertex, count, body["model"])
        if body.get("encoding_format") == "base64":
            # Google returns JSON arrays. OpenAI clients expect little-endian float32.
            for row in answer["data"]:
                vector = row["embedding"]
                row["embedding"] = base64.b64encode(
                    struct.pack(f"<{len(vector)}f", *vector)
                ).decode("ascii")
    except (ValueError, KeyError, TypeError, OverflowError, RecursionError, struct.error) as exc:
        raise errors.rejected_reply(response, "Invalid embedding response") from exc
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=answer,
        served_model=body["model"],
    )
