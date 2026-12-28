"""Bounded HTTP replies for OpenAI Batch and Files requests."""

import asyncio
import re
from collections.abc import Mapping

import httpx

from ..gateway_core.errors import GatewayError
from . import errors, transport
from .request_json import strict_json as strict_json

ORIGIN = "https://api.openai.com"
METADATA_LIMIT = 1024 * 1024


async def exchange(
    method: str,
    url: str,
    *,
    headers: dict[str, str],
    key: str,
    timeout: float,
    max_bytes: int,
    resource: str,
    payload: bytes | None = None,
    params: Mapping[str, str | int] | None = None,
) -> httpx.Response:
    """Read one reply within the deadline and byte limit, then close its stream."""
    connect = min(transport.CONNECT_TIMEOUT_S, timeout)
    deadlines = httpx.Timeout(timeout, connect=connect, pool=connect)
    pool = transport.client(ORIGIN)
    try:
        async with asyncio.timeout(timeout):
            async with pool.stream(
                method,
                url,
                headers={**headers, "accept-encoding": "identity"},
                content=payload,
                params=params,
                timeout=deadlines,
                follow_redirects=False,
            ) as response:
                transport.note_answer(response, (key,))
                body = await _read_body(response, max_bytes, resource, key)
                return httpx.Response(
                    response.status_code, headers=response.headers, content=body
                )
    except (httpx.HTTPError, TimeoutError) as exc:
        raise errors.transport_error(exc, secrets=(key,)) from exc


async def _read_body(
    response: httpx.Response, max_bytes: int, resource: str, key: str
) -> bytes:
    limit = max_bytes if response.is_success else METADATA_LIMIT
    if response.headers.get("content-encoding", "identity").lower() != "identity":
        raise GatewayError(502, f"Unexpected {resource} encoding", upstream=True)

    length = response.headers.get("content-length")
    transfer = response.headers.get("transfer-encoding")
    invalid_transfer = transfer is not None and (
        transfer.lower() != "chunked" or length is not None
    )
    invalid_length = (
        length is not None
        and (not re.fullmatch(r"[0-9]{1,20}", length) or int(length) > limit)
    )
    if invalid_transfer or invalid_length:
        # Only pass complete diagnostics to the masker. A fragment can split a key.
        if not response.is_success:
            raise errors.http_error(response, b"", secrets=(key,))
        raise GatewayError(
            502, f"Invalid or excessive {resource} response length", upstream=True
        )
    declared = int(length) if length is not None else None
    cap = limit if declared is None else declared
    body = bytearray()
    chunks = (
        response.aiter_bytes() if response.is_stream_consumed else response.aiter_raw()
    )
    try:
        async for chunk in chunks:
            if len(body) + len(chunk) > cap:
                if not response.is_success:
                    raise errors.http_error(response, b"", secrets=(key,))
                if declared is not None:
                    raise GatewayError(
                        502, f"Invalid {resource} response length", upstream=True
                    )
                label = "Batch file" if resource == "file" else "Batch"
                raise GatewayError(502, f"{label} response too large", upstream=True)
            body.extend(chunk)
    except httpx.RemoteProtocolError:
        if not response.is_success:
            raise errors.http_error(response, b"", secrets=(key,)) from None
        raise GatewayError(
            502, f"Incomplete {resource} response", upstream=True
        ) from None

    if declared is not None and len(body) != declared:
        if not response.is_success:
            raise errors.http_error(response, b"", secrets=(key,))
        raise GatewayError(502, f"Incomplete {resource} response", upstream=True)
    if not response.is_success:
        raise errors.http_error(response, bytes(body), secrets=(key,))
    return bytes(body)
