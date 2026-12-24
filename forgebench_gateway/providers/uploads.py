"""Bounded multipart parsing shared by standalone audio and image uploads."""

from fastapi import HTTPException, Request
from python_multipart.exceptions import MultipartParseError
from starlette.datastructures import FormData
from starlette.formparsers import MultiPartException, MultiPartParser

from .. import request_limits


async def parse(
    request: Request, *, limit: int, max_files: int, max_fields: int
) -> FormData:
    if (
        request.headers.get("content-type", "").partition(";")[0].strip().lower()
        != "multipart/form-data"
    ):
        raise HTTPException(400, "Expected multipart/form-data")

    async def bounded():
        try:
            async for chunk in request_limits.limited_stream(request, limit):
                yield chunk
        except request_limits.BodyTooLarge as exc:
            # Starlette closes any spooled files on MultiPartException.
            raise MultiPartException("Upload too large") from exc

    try:
        form = await MultiPartParser(
            request.headers, bounded(), max_files=max_files, max_fields=max_fields
        ).parse()
    except (MultiPartException, MultipartParseError) as exc:
        if isinstance(exc.__cause__, request_limits.BodyTooLarge):
            raise HTTPException(413, "Upload too large") from exc
        raise HTTPException(400, "Invalid multipart request") from exc
    return form
