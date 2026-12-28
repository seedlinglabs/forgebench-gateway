"""Pure media sizing for chat admission and reservation tier selection."""

import base64
import binascii
import math
import re
import struct
from typing import Any, Optional

from .audio_duration import looks_like_audio
from .document_probe import inline_bytes, pdf_pages

Dims = Optional[tuple[int, int]]
MAX_SPEECH_CHARACTERS = 40_000
CLAUDE_IMAGE_TOKENS = 4784


# A clip whose length cannot be read from its header (mp3, or a WAV whose fmt chunk is not plain
# PCM/float at a speech-plausible rate) is estimated at 32 kbps, a typical compressed-speech
# bitrate. An estimate, not a bound: a lower-bitrate clip is under-held and settlement bills the
# provider's reported audio tokens.
_ASSUMED_AUDIO_BYTES_PER_SECOND = 4000
# Enough base64 to hold a WAV's RIFF header and fmt chunk; the rest of the clip is never decoded.
_WAV_HEAD_B64_CHARS = 4096


_GEMINI_VERSION = re.compile(r"gemini-(\d+)")
_OPENAI_MODEL = re.compile(r"(^|[-/.])(gpt|o[1-9])(-|\d|$)")


def _gemini_major(m: str) -> int:
    v = _GEMINI_VERSION.search(m)
    return int(v.group(1)) if v else 0


def gemini_tiles(dims: Dims) -> float:
    """Gemini API (AI Studio) image tokens: 258 if both sides <= 384 px, else 258 per tile with
    crop = floor(min(w, h) / 1.5) and tiles = ceil(w / crop) * ceil(h / crop) -- the documented
    960x540 example is 3 * 2 = 6 tiles. ai.google.dev/gemini-api/docs/image-understanding
    "Token calculation". No tile-count cap is published, so unknown dimensions are unbounded."""
    if dims is None:
        return math.inf
    w, h = dims
    if w <= 384 and h <= 384:
        return 258
    crop = max(1, int(min(w, h) / 1.5))
    return 258 * math.ceil(w / crop) * math.ceil(h / crop)


def openai_image_tokens(dims: Dims) -> int:
    """The dearest of OpenAI's two size rules, for an image whose size is known. Images are only made
    smaller. Patches of 32 px cost up to 2.46 tokens each. Tile models take at most 8 tiles, 1,445 tokens."""
    if dims is None:
        return 73_800
    patches = min(30_000, math.ceil(dims[0] / 32) * math.ceil(dims[1] / 32))
    return max(1445, math.ceil(patches * 246 / 100))


def billed_image_tokens(family: str, model: str, images: int, low: int, dims: tuple[Dims, ...]) -> float:
    """The most tokens that all images of a request are billed as. math.inf if no rule is published.

    The family decides where it can, because the operator chooses Azure's deployment names."""
    if family in ("openai", "azure"):
        if "gpt-4o-mini" in model or family == "azure":
            return images * 73_800
        return sum(map(openai_image_tokens, dims + (None,) * (images - len(dims))))
    return image_tokens_bound("claude" if family == "anthropic" else model, images, low, dims, None)


def image_token_bound(model: Optional[str], low_detail: bool, dims: Dims = None) -> float:
    """Documented maximum tokens ONE image can cost on ``model``'s provider, math.inf if none is
    published. ``model=None`` = the dearest bound across the providers below. ``dims`` (pixels,
    parsed from an inline image) tightens the Gemini API tile rule only.
    * Anthropic: 4,784 visual tokens (Claude 4.7+ high-res; 1,568 on older) --
      platform.claude.com/docs/en/build-with-claude/vision "Resolution and token cost".
    * OpenAI: low detail <= 2,833 (gpt-4o-mini base tokens); otherwise <= 30,000 patches per image
      x the dearest patch multiplier 2.46 = 73,800 (gpt-4o-mini tiles: 48,169) --
      platform.openai.com/docs/guides/images-vision "Image token calculation".
    * Vertex AI Gemini (``vertex-gemini-*``, NOT ``vertex-express-*``): 258 tokens/image before
      Gemini 3, <= 2,000 (4K) on Gemini 3+ --
      cloud.google.com/vertex-ai/generative-ai/docs/multimodal/image-understanding.
    * Gemini API (AI Studio: ``gemini-*`` and ``vertex-express-gemini-*``, whose express routes are
      AI Studio endpoints): 258 per 768 px tile before Gemini 3 (``gemini_tiles``; 4K = 6 tiles =
      1,548); Gemini 3+ <= 2,000 as on Vertex (media_resolution max is 1,120,
      ai.google.dev/gemini-api/docs/media-resolution)."""
    if model is None:
        return max(CLAUDE_IMAGE_TOKENS, 2833 if low_detail else 73_800, 2000)
    m = model.lower()
    if "claude" in m:
        return CLAUDE_IMAGE_TOKENS
    if "gemini" in m:
        if _gemini_major(m) >= 3:
            return 2000
        if m.startswith("vertex-") and not m.startswith("vertex-express-"):
            return 258
        return gemini_tiles(dims)
    if _OPENAI_MODEL.search(m):
        return 2833 if low_detail else 73_800
    return math.inf


# Per-request attachment limits, each from the provider's docs:
_GEMINI_MAX_IMAGES = 3600  # ai.google.dev/gemini-api/docs/image-understanding "File limit"
_GEMINI_MAX_PDF_PAGES = 1000  # ai.google.dev/gemini-api/docs/document-processing "up to 50MB or 1000 pages"
_GEMINI_PDF_TOKENS_PER_PAGE = 258  # same page: "Each document page is equivalent to 258 tokens"
_GEMINI3_PDF_TOKENS_PER_PAGE = 1120  # Gemini 3 media_resolution high, ai.google.dev/gemini-api/docs/media-resolution
AUDIO_TOKENS_PER_SECOND = 32  # ai.google.dev/gemini-api/docs/audio "Technical details"
_GEMINI_MAX_AUDIO_SECONDS = 9.5 * 3600  # same: "Max length: 9.5 hours of audio per prompt"
_CLAUDE_PDF_TEXT_TOKENS_PER_PAGE = 3000  # platform.claude.com/docs/en/build-with-claude/pdf-support: 1,500-3,000 text tokens/page ...
#   ... PLUS the page rendered as an image (same page: "the same image-based cost calculations"), i.e. <= 4,784.
_OPENAI_MAX_IMAGES = 1500  # platform.openai.com/docs/guides/images-vision "Image count: up to 1,500 per request"


def text_file_bytes(file: dict[str, Any]) -> Optional[int]:
    """Decoded size of an inline ``text/*`` file part (UTF-8 bytes >= tokens), else None."""
    data = file.get("file_data")
    if not isinstance(data, str) or not data.startswith("data:text/"):
        return None
    return (len(data.split(",", 1)[-1]) * 3) // 4


_PEEK_BYTES = 4 * 1024 * 1024  # an inline image's dimensions sit in its header; never decode more


def image_dims(raw: bytes) -> Dims:
    """Pixel size from a PNG / GIF / JPEG / WebP header, else None."""
    try:
        if raw[:8] == b"\x89PNG\r\n\x1a\n":
            return struct.unpack(">II", raw[16:24])
        if raw[:6] in (b"GIF87a", b"GIF89a"):
            return struct.unpack("<HH", raw[6:10])
        if raw[:4] == b"RIFF" and raw[8:12] == b"WEBP":
            kind = raw[12:16]
            if kind == b"VP8X" and len(raw) >= 30:
                return 1 + int.from_bytes(raw[24:27], "little"), 1 + int.from_bytes(raw[27:30], "little")
            if kind == b"VP8 ":
                w, h = struct.unpack("<HH", raw[26:30])
                return w & 0x3FFF, h & 0x3FFF
            if kind == b"VP8L" and len(raw) >= 25:
                bits = int.from_bytes(raw[21:25], "little")
                return (bits & 0x3FFF) + 1, ((bits >> 14) & 0x3FFF) + 1
        if raw[:2] == b"\xff\xd8":
            i = 2
            # Bound the marker walk even for a long run of padding or empty segments.
            # Unknown dimensions fall back to the model's conservative token bound.
            for _ in range(256):
                if i + 9 > len(raw) or raw[i] != 0xFF:
                    return None
                marker = raw[i + 1]
                if marker in (0xD8, 0x01) or 0xD0 <= marker <= 0xD7 or marker == 0xFF:
                    i += 1 if marker == 0xFF else 2
                    continue
                length = struct.unpack_from(">H", raw, i + 2)[0]
                if length < 2 or i + 2 + length > len(raw) or marker in (0x00, 0xD9, 0xDA):
                    return None
                if 0xC0 <= marker <= 0xCF and marker not in (0xC4, 0xC8, 0xCC):
                    if length < 11:
                        return None
                    h, w = struct.unpack_from(">HH", raw, i + 5)
                    return w, h
                i += 2 + length
    except (struct.error, IndexError):
        pass
    return None


_WAV_PCM_TAGS = (1, 3, 0xFFFE)  # PCM, IEEE float, WAVE_FORMAT_EXTENSIBLE


def _wav_seconds(head: bytes, size: int) -> Optional[float]:
    """Duration of a ``size``-byte WAV from its header (``head``): size / (sample rate x channels x
    sample width), the rate a decoder plays it at. None unless the fmt chunk is plain PCM or float
    at a speech-plausible rate, so a forged header cannot shrink the estimate to nothing."""
    if not head.startswith(b"RIFF") or not looks_like_audio(head):
        return None
    i = 12
    while i + 8 <= len(head):
        cid, length = head[i : i + 4], int.from_bytes(head[i + 4 : i + 8], "little")
        if cid == b"fmt " and length >= 16 and i + 24 <= len(head):
            tag, channels, rate, _byte_rate, _align, bits = struct.unpack("<HHIIHH", head[i + 8 : i + 24])
            if tag not in _WAV_PCM_TAGS or not 1 <= channels <= 2 or not 8000 <= rate <= 48000 or bits not in (8, 16, 24, 32):
                return None
            return size / (rate * channels * bits // 8)
        i += 8 + length + (length & 1)
    return None


def audio_part(ia: dict[str, Any]) -> tuple[Optional[float], float]:
    """(seconds read from a WAV header or None, estimated seconds) of one ``input_audio`` part.
    Only the header is decoded; the clip's size comes from its base64 length."""
    data = ia.get("data")
    if not isinstance(data, str):
        return None, 0.0
    size = len(data.rstrip("=")) * 3 // 4
    seconds = None
    if str(ia.get("format", "")).lower() == "wav":
        head = data[: _WAV_HEAD_B64_CHARS]
        try:
            seconds = _wav_seconds(base64.b64decode(head + "=" * (-len(head) % 4)), size)
        except (ValueError, binascii.Error):
            seconds = None
    return seconds, seconds if seconds is not None else size / _ASSUMED_AUDIO_BYTES_PER_SECOND


def claude_pdf_pages(data: str | None) -> int | None:
    """A native Messages document carries bare base64, without a data URI header."""
    if data is None:
        return None
    try:
        return pdf_pages(base64.b64decode(data, validate=True))
    except (ValueError, binascii.Error):
        return None


def pdf_part(file: dict[str, Any]) -> Optional[int] | bool:
    """Page count (or None = unknown size) when a ``file`` part is a PDF; False when it is not one."""
    mime, raw = inline_bytes(file.get("file_data"))
    if mime == "application/pdf":
        return pdf_pages(raw) if raw else None
    if mime is None and str(file.get("filename", "")).lower().endswith(".pdf"):
        return None  # a PDF by reference (file_id / URL): only the provider's per-request maximum applies
    return False


def inline_image_dims(url: Any) -> Dims:
    _, raw = inline_bytes(url, _PEEK_BYTES)
    if raw and (dims := image_dims(raw)) and min(dims) > 0:
        return dims
    return None


def image_tokens_bound(
    model: Optional[str],
    images: int,
    low_detail_images: int,
    dims: tuple[Dims, ...],
    context_window: Optional[int],
) -> float:
    if not images:
        return 0
    m = model.lower() if model is not None else ""
    if "claude" in m:
        cap = 100 if context_window is not None and context_window <= 200_000 else 600
    elif "gemini" in m:
        cap = _GEMINI_MAX_IMAGES
    elif _OPENAI_MODEL.search(m):
        cap = _OPENAI_MAX_IMAGES
    else:
        cap = images
    dims += (None,) * max(0, images - len(dims))
    per_image = sorted(
        (image_token_bound(model, i < low_detail_images, d) for i, d in enumerate(dims)),
        reverse=True,
    )
    # A request over the provider's count limit is refused. Use the most expensive images.
    return sum(per_image[:cap])


def pdf_tokens_bound(model: Optional[str], pages: tuple[Optional[int], ...], context_window: Optional[int]) -> float:
    if not pages:
        return 0
    m = model.lower() if model is not None else ""
    if "gemini" in m:
        cap = _GEMINI_MAX_PDF_PAGES
        per_page = _GEMINI3_PDF_TOKENS_PER_PAGE if _gemini_major(m) >= 3 else _GEMINI_PDF_TOKENS_PER_PAGE
        return sum(min(p if p is not None else cap, cap) * per_page for p in pages)
    if "claude" in m:
        cap = 100 if context_window is not None and context_window < 1_000_000 else 600
        per_page = _CLAUDE_PDF_TEXT_TOKENS_PER_PAGE + image_token_bound(model, False)
        # The Claude page limit is on the entire request, across every PDF.
        return min(sum(p if p is not None else cap for p in pages), cap) * per_page
    return math.inf  # No published per-page token bound.


def audio_tokens_bound(model: Optional[str], seconds: tuple[Optional[float], ...]) -> float:
    if not seconds:
        return 0
    if model is None or "gemini" not in model.lower():
        return math.inf
    total = sum(s if s is not None else _GEMINI_MAX_AUDIO_SECONDS for s in seconds)
    return min(total, _GEMINI_MAX_AUDIO_SECONDS) * AUDIO_TOKENS_PER_SECOND
