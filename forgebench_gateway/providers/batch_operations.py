"""OpenAI Batches for the single-operator preview. The caller supplies the dedicated key."""

import asyncio
import json
import re
from typing import Any

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import batch_transport, errors, transport

# LiteLLM 1.105.1 batches/main.py and llms/openai/openai.py, restricted preview subset.
_ORIGIN = batch_transport.ORIGIN
_COLLECTION = "/v1/batches"
_BATCH_ID = r"batch_[A-Za-z0-9][A-Za-z0-9_-]{0,127}"
_ITEM = re.compile(rf"/v1/batches/({_BATCH_ID})(/cancel)?")
_ENDPOINTS = (
    "/v1/chat/completions",
    "/v1/completions",
    "/v1/embeddings",
    "/v1/responses",
)


def _require(valid: bool) -> None:
    if not valid:
        raise GatewayError(400, "Invalid or unsupported batch request")


def validate_create(body: dict[str, Any]) -> None:
    _require(
        body.keys() <= {"input_file_id", "endpoint", "completion_window", "metadata"}
    )
    file_id = body.get("input_file_id")
    _require(
        isinstance(file_id, str)
        and bool(re.fullmatch(r"file-[A-Za-z0-9][A-Za-z0-9_-]{0,127}", file_id))
    )
    _require(
        body.get("endpoint") in _ENDPOINTS and body.get("completion_window") == "24h"
    )
    metadata = body.get("metadata")
    if metadata is None:
        return
    _require(
        isinstance(metadata, dict)
        and len(metadata) <= 16
        and all(
            isinstance(k, str)
            and 0 < len(k) <= 64
            and isinstance(v, str)
            and len(v) <= 512
            for k, v in metadata.items()
        )
    )


def _create(body: dict[str, Any]) -> bytes:
    validate_create(body)
    return json.dumps({"metadata": None, **body}, separators=(",", ":")).encode()


async def _get(
    path: str, query: dict[str, Any], key: str, timeout: float
) -> httpx.Response:
    limit = min(transport.CONNECT_TIMEOUT_S, timeout)
    try:
        async with asyncio.timeout(timeout):
            response = await transport.client(_ORIGIN).get(
                _ORIGIN + path,
                params=query,
                headers={"authorization": f"Bearer {key}"},
                timeout=httpx.Timeout(timeout, connect=limit, pool=limit),
                follow_redirects=False,
            )
    except (httpx.HTTPError, TimeoutError) as exc:
        raise errors.transport_error(exc, secrets=(key,)) from exc
    transport.note_answer(response, (key,))
    if not 200 <= response.status_code < 300:
        raise errors.http_error(response, response.content, secrets=(key,))
    return response


def _batch(value: Any) -> bool:
    return (
        isinstance(value, dict)
        and value.get("object") == "batch"
        and isinstance(value.get("id"), str)
        and bool(re.fullmatch(_BATCH_ID, value["id"]))
        and "error" not in value
    )


async def send_batch(
    method: str,
    path: str,
    body: dict[str, Any],
    *,
    key: str,
    timeout: float,
    unique_fields: bool = False,
) -> PassthroughResult:
    """Send exactly one create, retrieve, cancel or list request without model rewriting."""
    _require(isinstance(key, str) and bool(re.fullmatch(r"[!-~]+", key)))
    _require(isinstance(body, dict) and isinstance(path, str))
    item = _ITEM.fullmatch(path)
    if item:
        _require(not body and method == ("POST" if item[2] else "GET"))
    else:
        _require(path == _COLLECTION and method in ("GET", "POST"))

    headers = {"authorization": f"Bearer {key}"}
    payload = b""
    if method == "GET":
        _require(body.keys() <= {"after", "limit"})
        if "after" in body:
            after = body["after"]
            _require(isinstance(after, str) and bool(re.fullmatch(_BATCH_ID, after)))
        limit = body.get("limit", 20)
        _require(type(limit) is int and 1 <= limit <= 100)
    else:
        headers["content-type"] = "application/json"
        payload = b"" if item else _create(body)

    if unique_fields:
        response = await batch_transport.exchange(
            method,
            _ORIGIN + path,
            headers=headers,
            key=key,
            timeout=timeout,
            max_bytes=batch_transport.METADATA_LIMIT,
            resource="batch",
            payload=payload,
            params=body if method == "GET" else None,
        )
    elif method == "GET":
        response = await _get(path, body, key, timeout)
    else:
        response = await transport.send(
            _ORIGIN + path,
            headers=headers,
            content=payload,
            timeout=timeout,
            secrets=(key,),
        )

    try:
        if unique_fields:
            # An ambiguous marker, identity or count is not evidence of a match.
            result = batch_transport.strict_json(response.content)
        else:
            result = response.json()
    except (ValueError, RecursionError) as exc:
        raise GatewayError(502, "Invalid JSON from provider", upstream=True) from exc
    if method == "GET" and not item:
        valid = (
            isinstance(result, dict)
            and result.get("object") == "list"
            and "error" not in result
            and isinstance(result.get("data"), list)
            and all(map(_batch, result["data"]))
        )
    else:
        valid = _batch(result) and (not item or result["id"] == item[1])
    if not valid:
        raise GatewayError(502, "Unexpected batch response", upstream=True)
    return PassthroughResult(
        response.status_code, dict(response.headers), json_body=result
    )
