"""Provider-independent text token estimates shared by admission and billing."""

import json
import marshal
import math
import os
import re
from dataclasses import dataclass
from functools import lru_cache, partial
from typing import Any

# Script-specific rates fitted to o200k_base prose samples after accounting
# for Latin text. Use the highest measured non-emoji rate for unknown scripts.
ASCII_CHARS_PER_TOKEN = 4.5
_Ranges = tuple[tuple[int, int], ...]
_LATIN_RANGES = ((0x0080, 0x024F), (0x1E00, 0x1EFF))
_SCRIPT_RANGES: tuple[tuple[_Ranges, float], ...] = (
    (  # CJK and kana
        ((0x3000, 0x30FF), (0x3400, 0x4DBF), (0x4E00, 0x9FFF), (0xFF00, 0xFFEF), (0x20000, 0x2FFFF)),
        0.818,
    ),
    (((0x1100, 0x11FF), (0x3130, 0x318F), (0xAC00, 0xD7AF)), 0.782),  # Hangul
    (((0x0400, 0x052F),), 0.274),  # Cyrillic
    (((0x0600, 0x06FF), (0x0750, 0x077F), (0xFB50, 0xFDFF), (0xFE70, 0xFEFF)), 0.370),  # Arabic
    (((0x0900, 0x097F),), 0.358),  # Devanagari
    (((0x0E00, 0x0E7F),), 0.429),  # Thai
)
_EMOJI_RANGES = (
    (0x1F000, 0x1FAFF), (0x2600, 0x27BF), (0x2B00, 0x2BFF), (0xFE0F, 0xFE0F), (0x200D, 0x200D),
)


def _pattern(ranges: _Ranges) -> re.Pattern[str]:
    """Compile the same inclusive code point ranges used by the native counter."""
    body = "".join(
        re.escape(chr(lo)) if lo == hi else f"{re.escape(chr(lo))}-{re.escape(chr(hi))}"
        for lo, hi in ranges
    )
    return re.compile(f"[{body}]")


_SCRIPT_RATES = tuple((_pattern(ranges), rate) for ranges, rate in _SCRIPT_RANGES)
_EMOJI = _pattern(_EMOJI_RANGES)
_EMOJI_RATE = 1.781
_TOKENS_PER_CHAR = (*_SCRIPT_RATES, (_EMOJI, _EMOJI_RATE))
_LATIN_EXT = _pattern(_LATIN_RANGES)
_UNMEASURED_TOKENS_PER_CHAR = 0.818
_ASCII_BYTES = bytes(range(128))
_BELOW_FOUR_BYTE_LEAD = bytes(range(0xF0))

# Derive the shortcuts from the same disjoint classes as the mixed-script scan.
_LATIN_RUN = re.compile(_LATIN_EXT.pattern + "+")
_SCRIPT_RUNS = tuple((re.compile(p.pattern + "+"), rate) for p, rate in _SCRIPT_RATES)
_EMOJI_RUN = re.compile(_EMOJI.pattern + "+")
_NON_EMOJI_SCRIPTS = re.compile(
    "|".join([_LATIN_EXT.pattern] + [p.pattern for p, _ in _SCRIPT_RATES])
)

# Bucket zero is accented Latin, priced by division to match the Python estimator.
_CLASS_RATES = (*(rate for _, rate in _TOKENS_PER_CHAR), _UNMEASURED_TOKENS_PER_CHAR)
_CLASSES = 1 + len(_CLASS_RATES)


def _class_table() -> bytes:
    """Map code points to bucket indices without scanning the Unicode planes at startup."""
    table = bytearray([_CLASSES - 1]) * 0x110000
    classes = (_LATIN_RANGES, *(ranges for ranges, _ in _SCRIPT_RANGES), _EMOJI_RANGES)
    for number, ranges in enumerate(classes):
        for lo, hi in ranges:
            table[lo : hi + 1] = bytes([number]) * (hi - lo + 1)
    return bytes(table)


def _load_native_count():
    backend = os.environ.get("FORGEBENCH_GATEWAY_TEXT_COUNTER", "python")
    if backend == "python":
        return None
    if backend != "native":
        raise ValueError("FORGEBENCH_GATEWAY_TEXT_COUNTER must be python or native")
    try:
        from forgebench_gateway_accel import count_v1
    except ImportError as exc:
        raise RuntimeError("The native text counter requires the optional gateway_accel package") from exc
    return partial(count_v1, _class_table(), _CLASSES)


_native_count = _load_native_count()
TEXT_COUNTER_BACKEND = "native" if _native_count is not None else "python"


def _tokens_from_counts(length: int, counts: list[int]) -> int:
    """Add the terms of ``_count_scripts`` in the same order, so that they round the same way."""
    latin, *others = counts
    total = (length - sum(counts)) / ASCII_CHARS_PER_TOKEN
    total += latin / ASCII_CHARS_PER_TOKEN
    for n, rate in zip(others, _CLASS_RATES, strict=True):
        total += n * rate
    return max(1, math.ceil(total))


def estimate_tokens(text: str, *, cache: "NonAsciiCache | None" = None) -> int:
    """Realistic, provider-free token estimate (routing/context checks, embedding billing, the
    usage-less settle fallback). ASCII and accented Latin at ~4.5 chars/token; every other script
    at its measured tokens/char (``_TOKENS_PER_CHAR``). NOT a ceiling: the reservation tier uses
    ``prompt_bound`` (UTF-8 bytes, which no tokenizer can exceed). Min 1 for non-empty text."""
    if not text:
        return 0
    if text.isascii():
        return max(1, math.ceil(len(text) / ASCII_CHARS_PER_TOKEN))
    if _native_count is not None:
        _, _, _, *counts = _native_count(text)
        return _tokens_from_counts(len(text), counts)
    return _estimate_nonascii(len(text), text.encode("utf-8", "surrogatepass"), cache)


@dataclass(slots=True, repr=False)
class NonAsciiCache:
    """One previous script scan, local to a single prompt sizing pass."""

    length: int = 0
    symbols: bytes = b""
    tokens: int = 0


def estimate_tokens_and_bytes(
    text: str, *, cache: NonAsciiCache | None = None,
) -> tuple[int, int]:
    """Return the estimate and strict UTF-8 pricing ceiling in one encoding pass."""
    if text.isascii():
        length = len(text)
        return math.ceil(length / ASCII_CHARS_PER_TOKEN), length
    if _native_count is not None:
        size, _, surrogates, *counts = _native_count(text)
        if not surrogates:  # encode() below rejects them
            return _tokens_from_counts(len(text), counts), size
    encoded = text.encode("utf-8")
    return _estimate_nonascii(len(text), encoded, cache), len(encoded)


def json_tokens_and_ascii_size(rendered: str) -> tuple[int, int]:
    """Size a json.dumps(..., ensure_ascii=False) result and its ASCII-escaped equivalent."""
    length = len(rendered)
    # Both encoders already escape controls below space, quotes and backslashes.
    # ASCII mode also escapes DEL and every non-ASCII character as six bytes
    # (twelve for a supplementary character, represented by two surrogate escapes).
    escaped = rendered.count("\x7f") if "\x7f" in rendered else 0
    if rendered.isascii():
        return estimate_tokens(rendered), length + 5 * escaped
    if _native_count is not None:
        _, supplementary, _, *counts = _native_count(rendered)
        escaped += sum(counts)
        return _tokens_from_counts(length, counts), length + 5 * escaped + 6 * supplementary
    encoded = rendered.encode("utf-8", "surrogatepass")
    symbols = encoded.translate(None, _ASCII_BYTES)
    ascii_count = len(encoded) - len(symbols)
    escaped += length - ascii_count
    # Only four-byte UTF-8 leads are >= F0. Lone surrogates have three bytes.
    supplementary = len(symbols.translate(None, _BELOW_FOUR_BYTE_LEAD))
    return _count_scripts(length, symbols), length + 5 * escaped + 6 * supplementary


def json_renderer(*, default=None, ensure_ascii: bool = True, separators: tuple[str, str] = (", ", ": ")):
    """json.dumps with these options, without building an encoder per call."""
    encoder = json.JSONEncoder(default=default, ensure_ascii=ensure_ascii, separators=separators)
    encode = encoder.encode
    item, colon = separators
    text = json.encoder.encode_basestring_ascii if ensure_ascii else json.encoder.encode_basestring
    try:
        # The arguments JSONEncoder.iterencode passes, except for the cycle
        # markers. A cycle raises RecursionError instead, handled below.
        chunks = json.encoder.c_make_encoder(
            None, encoder.default, text, None, colon, item, False, False, True,
        )
        sample = {"a": [1.5, None, "\u00e9"]}
        if "".join(chunks(sample, 0)) != encode(sample):
            return encode
    except (AttributeError, TypeError):  # not CPython's accelerated encoder
        return encode

    def render(value: Any) -> str:
        if isinstance(value, (dict, list)):
            try:
                return "".join(chunks(value, 0))
            except RecursionError:
                pass  # Repeat with markers to raise the error json.dumps does.
        return encode(value)

    return render


render_json = json_renderer(default=str, ensure_ascii=False)

# Agents resend the same tool definitions with every turn. The caches below
# hold at most 64 of these keys each.
MAX_REPEATED_BYTES = 131_072


def exact_key(value: Any) -> bytes | None:
    """An exact key for a JSON value of any size, or None if it is not plain data.

    Marshal keeps the type of every value and the order of every object, so
    values with equal keys also render to the same JSON. Version 2 has no
    back references, whose use depends on how the value was built.
    """
    try:
        return marshal.dumps(value, 2)
    except (ValueError, RecursionError):
        return None


def repeated_key(value: Any) -> bytes | None:
    """``exact_key``, or None if it is too large to keep."""
    key = exact_key(value)
    return key if key is not None and len(key) <= MAX_REPEATED_BYTES else None


@lru_cache(maxsize=64)
def repeated_json_size(key: bytes) -> tuple[int, int, bool]:
    """Tokens and ASCII size of a ``repeated_key`` value, and if it may contain cache_control."""
    rendered = render_json(marshal.loads(key))
    return *json_tokens_and_ascii_size(rendered), "cache_control" in rendered


def _emoji_count(text: str) -> int:
    if _EMOJI_RUN.fullmatch(text):
        return len(text)
    # Code and logs can contain many instances of just a few symbols. Count
    # those in C instead of allocating a match per emoji. The prefix only
    # proposes characters: use the counts only if they cover the entire text.
    if len(text) >= 128 and len(symbols := set(text[:8])) <= 4:
        covered = emoji = 0
        for char in symbols:
            count = text.count(char)
            covered += count
            if _EMOJI.fullmatch(char):
                emoji += count
        if covered == len(text):
            return emoji
    return len(_EMOJI.findall(text))


def _estimate_nonascii(length: int, encoded: bytes, cache: NonAsciiCache | None = None) -> int:
    # UTF-8 multibyte sequences contain no ASCII bytes. Strip ASCII in bulk
    # without allocating a regex match string per non-ASCII character.
    # Preserve lone surrogates as unmeasured characters, as before.
    symbols = encoded.translate(None, _ASCII_BYTES)
    # Distinct files can have identical punctuation throughout. Equal character
    # lengths and identical non-ASCII bytes also imply equal ASCII counts.
    if cache is None or len(symbols) > 8192:
        return _count_scripts(length, symbols)
    if length != cache.length or symbols != cache.symbols:
        cache.tokens = _count_scripts(length, symbols)
        cache.length = length
        cache.symbols = symbols
    return cache.tokens


def _count_scripts(length: int, symbols: bytes) -> int:
    text = symbols.decode("utf-8", "surrogatepass")
    n_nonascii = len(text)
    total = (length - n_nonascii) / ASCII_CHARS_PER_TOKEN
    if n_nonascii >= 32:
        # Code and logs often contain only punctuation and symbols after
        # stripping ASCII. One scan can rule out every class except emoji.
        first = _NON_EMOJI_SCRIPTS.search(text)
        if first is None:
            emoji = _emoji_count(text)
            total += emoji * _EMOJI_RATE
            total += (n_nonascii - emoji) * _UNMEASURED_TOKENS_PER_CHAR
            return max(1, math.ceil(total))
        # A single class covering the whole string avoids one allocation per
        # match. Keep Latin and ASCII divisions separate to preserve rounding.
        if first.start() == 0:
            if _LATIN_RUN.fullmatch(text):
                return max(1, math.ceil(total + n_nonascii / ASCII_CHARS_PER_TOKEN))
            for run, rate in _SCRIPT_RUNS:
                if run.fullmatch(text):
                    return max(1, math.ceil(total + n_nonascii * rate))

    left = n_nonascii
    latin = len(_LATIN_EXT.findall(text))
    total += latin / ASCII_CHARS_PER_TOKEN
    left -= latin
    for pat, rate in _TOKENS_PER_CHAR:
        # Script classes are disjoint. Once all characters are accounted
        # for, every remaining term would add zero.
        if not left:
            break
        n = len(pat.findall(text))
        total += n * rate
        left -= n
    total += left * _UNMEASURED_TOKENS_PER_CHAR
    return max(1, math.ceil(total))
