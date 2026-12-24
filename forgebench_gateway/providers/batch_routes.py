"""Optional standalone OpenAI batch routes. One isolated project per operator."""

import json
import re
from collections.abc import Awaitable, Callable, Mapping
from functools import partial

import anyio
import httpx
from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse, Response
from starlette.datastructures import UploadFile

from .. import request_limits
from ..gateway_core.errors import GatewayError
from . import batch_files, batch_input, batch_operations, uploads
from .batch_limits import BatchLimits

_FILES = "/v1/files"
_BATCHES = "/v1/batches"
_TIMEOUT = 300
ROUTES = {
    _FILES: ("POST",),
    _FILES + "/{file_id}": ("GET",),
    _FILES + "/{file_id}/content": ("GET",),
    _BATCHES: ("GET", "POST"),
    _BATCHES + "/{batch_id}": ("GET",),
    _BATCHES + "/{batch_id}/cancel": ("POST",),
}


async def _upload(
    request: Request, models: dict[str, str], key: str, limits: BatchLimits
):
    form = await uploads.parse(
        request, limit=limits.file_max_bytes + 65536, max_files=1, max_fields=1
    )
    try:
        file = form.get("file")
        if not isinstance(file, UploadFile) or form.get("purpose") != "batch":
            raise HTTPException(400, "Expected one file with purpose=batch")
        data = await file.read()
    finally:
        await form.close()
    validated = await anyio.to_thread.run_sync(
        partial(batch_input.validate, data, models, limits=limits)
    )
    return await batch_files.upload(validated, key=key, timeout=_TIMEOUT)


async def _parameters(request: Request, path: str) -> dict:
    query = request.query_params
    if query and (
        path != _BATCHES
        or request.method != "GET"
        or len(query.multi_items()) != len(query)
    ):
        raise HTTPException(400, "Invalid batch query")
    try:
        raw = await request_limits.read_limited(request, 65536)
        if request.method == "POST" and path == _BATCHES:
            body = json.loads(raw)
            if not isinstance(body, dict):
                raise HTTPException(400, "Expected a batch object")
            return body
        if raw and (request.method != "POST" or json.loads(raw) != {}):
            raise HTTPException(400, "Unexpected batch body")
    except request_limits.BodyTooLarge as exc:
        raise HTTPException(413, "Batch request too large") from exc
    except (ValueError, RecursionError) as exc:
        raise HTTPException(400, "Invalid batch request") from exc
    params = dict(query)
    if "limit" in params:
        if not re.fullmatch("[0-9]{1,3}", params["limit"]):
            raise HTTPException(400, "Invalid batch limit")
        return {**params, "limit": int(params["limit"])}
    return params


def install(
    app: FastAPI,
    authenticate: Callable[[Request], Awaitable[object]],
    key: str,
    models: dict[str, str],
    *, environ: Mapping[str, str] | None = None,
) -> None:
    limits = BatchLimits.from_env(environ)
    upstream = {m: m for m in models.values()}
    # Bound the number of buffered files held per worker during validation and transfer.
    slots = anyio.CapacityLimiter(2)

    async def dispatch(request: Request):
        path = request.scope["route"].path
        if path == _FILES:
            if request.query_params:
                raise HTTPException(400, "Unexpected upload query")
            return await _upload(request, models, key, limits)
        params = await _parameters(request, path)
        if "file_id" in request.path_params:
            return await batch_files.read(
                request.path_params["file_id"],
                content=path.endswith("/content"),
                key=key,
                timeout=_TIMEOUT,
                max_bytes=limits.file_max_bytes,
            )
        if path == _BATCHES and request.method == "POST":
            batch_operations.validate_create(params)
            # Recheck provider bytes against the current allowlist even after a restart.
            source = await batch_files.read(
                params["input_file_id"],
                content=True,
                key=key,
                timeout=_TIMEOUT,
                max_bytes=limits.file_max_bytes,
            )
            await anyio.to_thread.run_sync(
                partial(
                    batch_input.validate,
                    source.content,
                    upstream,
                    endpoint=params["endpoint"],
                    limits=limits,
                )
            )
        return await batch_operations.send_batch(
            request.method,
            path.format(**request.path_params),
            params,
            key=key,
            timeout=_TIMEOUT,
        )

    async def invoke(request: Request):
        await authenticate(request)
        try:
            async with slots:
                result = await dispatch(request)
            if isinstance(result, httpx.Response):
                return Response(
                    result.content,
                    media_type="application/octet-stream",
                    status_code=result.status_code,
                )
            return JSONResponse(result.json_body, status_code=result.status_code)
        except GatewayError as exc:
            return JSONResponse(
                {"error": {"message": exc.detail}}, status_code=exc.status_code or 502
            )

    for path, methods in ROUTES.items():
        app.add_api_route(path, invoke, methods=list(methods))
