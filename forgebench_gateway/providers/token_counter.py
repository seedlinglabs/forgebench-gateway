"""Optional local Chat token estimates shared by both HTTP entry points."""

import os
from collections.abc import Mapping
from pathlib import Path
from threading import BoundedSemaphore

import anyio
from fastapi import HTTPException, Request
from fastapi.responses import JSONResponse

from ..gateway_core import offline_tokenizer
from ..gateway_core.token_count import InvalidTokenInput, count_tokens
from .request_json import strict_json

PATH = "/v1/utils/token_counter"
_DIRECTORY = "FORGEBENCH_GATEWAY_TOKENIZER_DIR"
_MAX_BYTES = 1 << 20


def configured(environ: Mapping[str, str] | None = None) -> bool:
    return _DIRECTORY in (os.environ if environ is None else environ)


def from_environment(environ: Mapping[str, str] | None = None) -> "TokenCounter":
    directory = (os.environ if environ is None else environ)[_DIRECTORY]
    if not Path(directory).is_absolute():
        raise ValueError(f"{_DIRECTORY} must be an absolute path")
    return TokenCounter(offline_tokenizer.load_tokenizers(directory))


class TokenCounter:
    """One pair of encodings per application. Never used to authorize or bill a call."""

    def __init__(self, tokenizers: offline_tokenizer.OfflineTokenizers):
        self._tokenizers = tokenizers
        self._workers = BoundedSemaphore(4)

    @staticmethod
    async def read(request: Request) -> dict:
        if request.scope.get("query_string"):
            raise HTTPException(400, "Token counting does not accept query parameters")
        raw = bytearray()
        async for chunk in request.stream():
            if len(chunk) > _MAX_BYTES - len(raw):
                raise HTTPException(413, "Token count input exceeds 1 MiB")
            raw.extend(chunk)
        try:
            # Large arrays of small messages can take longer to decode than a
            # normal Chat request. Keep that work off the inference loop.
            if len(raw) > 32 * 1024:
                body = await anyio.to_thread.run_sync(strict_json, bytes(raw))
            else:
                body = strict_json(bytes(raw))
        except (ValueError, RecursionError, OverflowError):
            raise HTTPException(400, "Invalid token count JSON") from None
        if not isinstance(body, dict):
            raise HTTPException(400, "Expected a token count object")
        model = body.get("model")
        if not isinstance(model, str) or not model.strip() or len(model) > 512 or not model.isprintable():
            raise HTTPException(400, "Expected a model alias")
        if body.pop("call_endpoint", False) is not False:
            raise HTTPException(400, "Only local token counting is supported")
        return body

    def _count(self, body: dict, model: str) -> int:
        # Hold the permit in the worker itself so caller cancellation cannot
        # create capacity while an abandoned encode is still running.
        if not self._workers.acquire(blocking=False):
            raise HTTPException(429, "Token counter is busy", headers={"Retry-After": "1"})
        try:
            return count_tokens(body, self._tokenizers.for_model(model))
        except InvalidTokenInput as exc:
            raise HTTPException(400, str(exc)) from None
        finally:
            self._workers.release()

    async def count(self, body: dict, model: str) -> int:
        return await anyio.to_thread.run_sync(self._count, body, model)

    @staticmethod
    def response(alias: str, total: int) -> JSONResponse:
        return JSONResponse({
            "total_tokens": total, "request_model": alias, "model_used": alias,
            "tokenizer_type": "openai_tokenizer", "original_response": None,
            "error": False, "error_message": None, "status_code": None,
        }, headers={"Cache-Control": "private, no-store"})
