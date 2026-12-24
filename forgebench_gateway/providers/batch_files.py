"""OpenAI Files operations for validated batch inputs and owned file IDs."""

import asyncio
import json
import math
import re
from typing import Literal, overload

import httpx

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import batch_transport, transport
from .batch_limits import DEFAULT_LIMITS

_FILES = batch_transport.ORIGIN + "/v1/files"
_FILE_ID = re.compile(r"file-[a-zA-Z0-9_-]{1,128}")
_DELETE_FILE_ID = re.compile(r"file-[A-Za-z0-9][A-Za-z0-9_-]{0,127}")
_DELETE_PROOF_LIMIT = 4096
_METADATA_LIMIT = batch_transport.METADATA_LIMIT


def _headers(key: str) -> dict[str, str]:
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(503, "Batch file credential unavailable")
    return {"authorization": f"Bearer {key}", "accept-encoding": "identity"}


def _metadata(
    response: httpx.Response, expected_id: str | None = None
) -> PassthroughResult:
    try:
        body = batch_transport.strict_json(response.content)
    except (ValueError, RecursionError) as exc:
        raise GatewayError(502, "Invalid file metadata", upstream=True) from exc
    if (
        not isinstance(body, dict)
        or "error" in body
        or not isinstance(body.get("id"), str)
        or not _FILE_ID.fullmatch(body["id"])
        or (expected_id is not None and body["id"] != expected_id)
        or body.get("object", "file") != "file"
        or (expected_id is None and body.get("purpose", "batch") != "batch")
    ):
        raise GatewayError(502, "Unexpected file metadata", upstream=True)
    return PassthroughResult(
        response.status_code, dict(response.headers), json_body=body
    )


async def upload(data: bytes, *, key: str, timeout: float) -> PassthroughResult:
    headers = _headers(key)
    request = httpx.Request(
        "POST",
        _FILES,
        data={"purpose": "batch"},
        files={"file": ("batch.jsonl", data, "application/jsonl")},
    )
    headers["content-type"] = request.headers["content-type"]
    response = await batch_transport.exchange(
        "POST",
        _FILES,
        headers=headers,
        key=key,
        timeout=timeout,
        max_bytes=_METADATA_LIMIT,
        resource="file",
        payload=request.read(),
    )
    return _metadata(response)


@overload
async def read(
    file_id: str,
    *,
    content: Literal[True],
    key: str,
    timeout: float,
    max_bytes: int = ...,
) -> httpx.Response: ...


@overload
async def read(
    file_id: str,
    *,
    content: Literal[False],
    key: str,
    timeout: float,
    max_bytes: int = ...,
) -> PassthroughResult: ...


async def read(
    file_id: str,
    *,
    content: bool,
    key: str,
    timeout: float,
    max_bytes: int = DEFAULT_LIMITS.file_max_bytes,
) -> httpx.Response | PassthroughResult:
    if not isinstance(file_id, str) or not _FILE_ID.fullmatch(file_id):
        raise GatewayError(400, "Invalid batch file ID")
    url = f"{_FILES}/{file_id}" + ("/content" if content else "")
    headers = _headers(key)
    buffered = await batch_transport.exchange(
        "GET",
        url,
        headers=headers,
        key=key,
        timeout=timeout,
        max_bytes=max_bytes if content else _METADATA_LIMIT,
        resource="file",
    )
    return buffered if content else _metadata(buffered, file_id)


async def _require_delete_proof(response: httpx.Response, file_id: str) -> None:
    from .request_json import unique_members

    if response.headers.get("content-encoding", "identity").lower() != "identity":
        raise ValueError
    length = response.headers.get("content-length")
    if length is not None and (
        "transfer-encoding" in response.headers
        or not re.fullmatch(r"[0-9]{1,20}", length)
        or int(length) > _DELETE_PROOF_LIMIT
    ):
        raise ValueError
    body = bytearray()
    async for chunk in response.stream:
        if len(body) + len(chunk) > _DELETE_PROOF_LIMIT:
            raise ValueError
        body.extend(chunk)
    if length is not None and len(body) != int(length):
        raise ValueError
    proof = json.loads(body.decode("utf-8"), object_pairs_hook=unique_members)
    if (
        not isinstance(proof, dict)
        or proof.keys() != {"id", "object", "deleted"}
        or proof["id"] != file_id
        or proof["object"] != "file"
        or proof["deleted"] is not True
    ):
        raise ValueError


async def _close_delete(
    client: httpx.AsyncBaseTransport, response: httpx.Response | None
) -> None:
    try:
        if response is not None:
            await response.aclose()
    finally:
        await client.aclose()


async def delete(file_id: str, *, key: str, timeout: float) -> PassthroughResult:
    """Delete an already authorized file and return proof for caller ID remapping."""
    if type(file_id) is not str or not _DELETE_FILE_ID.fullmatch(file_id):
        raise GatewayError(400, "Invalid batch file ID")
    headers = _headers(key)
    if key in file_id:
        raise GatewayError(400, "Invalid batch file ID")
    if type(timeout) not in (int, float) or not 0 < timeout < math.inf:
        raise GatewayError(400, "Invalid batch file timeout")

    status = None
    try:
        async with asyncio.timeout(timeout) as deadline:
            connect = min(transport.CONNECT_TIMEOUT_S, timeout)
            deadlines = httpx.Timeout(timeout, connect=connect, pool=connect)
            request = httpx.Request(
                "DELETE",
                f"{_FILES}/{file_id}",
                headers={**headers, "accept": "application/json"},
                extensions={"timeout": deadlines.as_dict()},
            )
            # The raw transport keeps cookies, redirects and HTTPX request logs
            # out of the dispatch path, including when the pooled backend is aiohttp.
            client = httpx.AsyncHTTPTransport(trust_env=False, retries=0)
            response = None
            try:
                response = await client.handle_async_request(request)
                status = response.status_code
                if status != 200:
                    raise ValueError
                await _require_delete_proof(response, file_id)
            finally:
                await transport._drain_close(
                    asyncio.create_task(_close_delete(client, response))
                )
            if asyncio.get_running_loop().time() >= deadline.when():
                raise TimeoutError
            return PassthroughResult(
                200, {}, json_body={"id": file_id, "object": "file", "deleted": True}
            )
    except (TimeoutError, httpx.TimeoutException):
        code = 504
    except Exception:
        code = status if status is None or 400 <= status < 600 else 502
    # Raise outside the handler so provider exceptions and bodies stay private.
    raise GatewayError(code, "Batch file deletion unavailable", upstream=status is not None)
