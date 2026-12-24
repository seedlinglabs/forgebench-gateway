"""Bounded multipart ingress for the single-operator transcription endpoint."""

import os

from fastapi import HTTPException, Request
from starlette.datastructures import UploadFile

from .uploads import parse

TRANSLATIONS = "/v1/audio/translations"
PATH = "/v1/audio/transcriptions"
MAX_BYTES = 26_214_400
_FIELDS = {
    "model",
    "file",
    "language",
    "prompt",
    "response_format",
    "diarize",
    "timestamp_granularities",
}


async def read_upload(request: Request) -> dict:
    form = await parse(
        request,
        limit=int(os.getenv("VOICE_MAX_UPLOAD_BYTES", MAX_BYTES)),
        max_files=1,
        max_fields=len(_FIELDS) - 1,
    )
    try:
        if len(form.multi_items()) != len(form) or set(form) - _FIELDS:
            raise HTTPException(400, "Duplicate or unsupported fields")
        upload = form.get("file")
        if not isinstance(upload, UploadFile) or not upload.filename or not upload.size:
            raise HTTPException(400, "Expected a nonempty audio file")
        return {
            **form,
            "filename": upload.filename,
            "content_type": upload.content_type or "application/octet-stream",
            "file": await upload.read(),
        }
    finally:
        await form.close()
