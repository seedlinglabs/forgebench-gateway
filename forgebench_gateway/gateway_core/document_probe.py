"""Inspect inline media to estimate usage before sending a request."""

import base64
import binascii
import re
from typing import Any, Optional

_DATA_URI = re.compile(r"^data:([\w.+-]+/[\w.+-]+)?(?:;[^,]*)?;base64,", re.I)
_PDF_PAGE = re.compile(rb"/Type\s*/Page(?![\w])")


def inline_bytes(data: Any, limit: Optional[int] = None) -> tuple[Optional[str], Optional[bytes]]:
    """(mime, decoded bytes) of a ``data:<mime>;base64,...`` URI, else (None, None)."""
    if not isinstance(data, str):
        return None, None
    m = _DATA_URI.match(data)
    if m is None:
        return None, None
    payload = data[m.end():]
    if limit is not None:
        payload = payload[: (limit // 3) * 4]
    try:
        return (m.group(1) or "").lower(), base64.b64decode(payload + "=" * (-len(payload) % 4))
    except (ValueError, binascii.Error):
        return None, None


def pdf_pages(raw: bytes) -> Optional[int]:
    """Page count of an inline PDF by counting its ``/Type /Page`` objects, or None when it cannot be
    trusted: page objects packed into object streams (``/ObjStm``) are invisible to a byte scan."""
    if b"/ObjStm" in raw:
        return None
    return sum(1 for _ in _PDF_PAGE.finditer(raw)) or None
