"""Standalone multipart image edits with an aggregate upload bound."""

from fastapi import HTTPException, Request
from starlette.datastructures import UploadFile

from .uploads import parse

MAX_BYTES = 64 * 1024 * 1024


async def read_upload(request: Request) -> dict:
    form = await parse(request, limit=MAX_BYTES, max_files=17, max_fields=16)
    try:
        body = {}
        images = []
        if "image" in form and "image[]" in form:
            raise HTTPException(400, "Use only one image field spelling")
        for name, value in form.multi_items():
            if name in body:
                raise HTTPException(400, "Duplicate edit parameter")
            if name in ("image", "image[]", "mask"):
                if (
                    not isinstance(value, UploadFile)
                    or not value.filename
                    or not value.size
                ):
                    raise HTTPException(400, "Expected an uploaded image")
                file = (value.filename, await value.read(), value.content_type)
                if name == "mask":
                    body[name] = file
                else:
                    images.append(file)
            elif isinstance(value, UploadFile):
                raise HTTPException(400, "Unexpected file field")
            elif name in ("n", "output_compression"):
                if not value.isascii() or not value.isdecimal() or len(value) > 3:
                    raise HTTPException(400, "Invalid numeric edit parameter")
                body[name] = int(value)
            else:
                body[name] = value
        if not 1 <= len(images) <= 16:
            raise HTTPException(400, "Expected 1 to 16 images")
        body["image"] = images[0] if len(images) == 1 else images
        return body
    finally:
        await form.close()
