"""Request JSON codecs shared across native gateway routes."""
import json
import math
import os
from functools import lru_cache
from typing import Any, Mapping

from pydantic_core import to_json


def unique_members(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    value = dict(pairs)
    if len(value) != len(pairs):
        raise ValueError("Duplicate JSON property")
    return value


def _finite_number(token: str) -> float:
    value = float(token)
    if not math.isfinite(value):
        raise ValueError("Nonfinite JSON number")
    return value


def _client_json(raw: bytes, *, unique: bool = False) -> Any:
    # Reject numbers and strings we cannot forward before acquiring a budget hold.
    value = json.loads(
        raw.decode("utf-8"),
        object_pairs_hook=unique_members if unique else None,
        parse_float=_finite_number,
        parse_constant=_finite_number,
    )
    # The stdlib accepts lone surrogate escapes. Check the decoded strings only
    # when one is possible, so ordinary prompts need no second serialization.
    if b"\\ud" in raw or b"\\uD" in raw:
        to_json(value)
    return value


def strict_json(raw: bytes) -> Any:
    """Use for contracts that require unambiguous UTF-8 JSON, including nested fields."""
    return _client_json(raw, unique=True)


# Tool schemas and long histories can easily exceed the original 4K entry limit.
_MAX_PLAIN_ENTRIES = 16_384
_NUMERIC_COMPAT_LIMIT = 4_096


def _plain(body: Mapping[str, Any]) -> bool:
    # Both native encoders accept bytes, dates and non-finite floats. Only
    # accelerate JSON values. Bound the work for cycles and large arrays.
    pending = [body]
    limit = _MAX_PLAIN_ENTRIES
    entries = 0
    # List iteration visits children appended below. The entry budget also
    # bounds the retained references, including on cyclic inputs.
    for value in pending:
        kind = type(value)
        if kind is not dict:
            if kind is str or kind is bool or value is None:
                continue
            # Preserve the previous encoder choice where its wire representation
            # (exponent padding) or acceptance (integer digit limits) may differ.
            if kind is int:
                if value.bit_length() > 64:
                    limit = _NUMERIC_COMPAT_LIMIT
                continue
            if kind is float and math.isfinite(value):
                if value and not 1e-4 <= abs(value) < 1e16:
                    limit = _NUMERIC_COMPAT_LIMIT
                continue
            if kind is not list:
                return False
        entries += len(value)
        if entries > limit:
            return False
        if kind is dict:
            for key, item in value.items():
                if type(key) is not str:
                    return False
                if type(item) is not str:
                    pending.append(item)
        else:
            pending.extend(value)
    return entries <= limit


def encode_request(body: Mapping[str, Any]) -> bytes:
    if _plain(body):
        # Use the opted-in codec in both directions. msgspec writes directly
        # into the output bytes, avoiding a separate UTF-8 buffer.
        if os.environ.get("FORGEBENCH_GATEWAY_JSON_DECODER") == "msgspec":
            try:
                return _msgspec().json.encode(body)
            except (ValueError, RecursionError, OverflowError):
                # Preserve Pydantic's handling of integer and nesting limits.
                pass
        try:
            return to_json(body)
        except ValueError:
            # Preserve the original encoder's error for invalid Unicode.
            pass
    return json.dumps(body, ensure_ascii=False, separators=(",", ":"), allow_nan=False).encode("utf-8")


def _msgspec():
    try:
        import msgspec
    except ImportError:
        raise RuntimeError(
            "FORGEBENCH_GATEWAY_JSON_DECODER=msgspec requires the optional dependencies "
            "in requirements-transport.txt"
        ) from None
    return msgspec


@lru_cache(maxsize=1)
def _fast_decoder():
    msgspec = _msgspec()
    decode = msgspec.json.Decoder(float_hook=float).decode

    def parse(raw: bytes | str) -> Any:
        try:
            return decode(raw)
        except (msgspec.DecodeError, RecursionError, OverflowError):
            # Preserve Starlette's handling of other encodings, non-finite
            # numbers and invalid input, including JSONDecodeError position.
            return json.loads(raw)

    return parse


def request_decoder(*, require_encodable: bool = False):
    """Choose the request decoder once during route setup."""
    name = os.environ.get("FORGEBENCH_GATEWAY_JSON_DECODER", "stdlib")
    if name == "stdlib":
        return _client_json if require_encodable else json.loads
    if name == "msgspec":
        if require_encodable:
            return _msgspec().json.Decoder(float_hook=_finite_number).decode
        return _fast_decoder()
    raise ValueError("FORGEBENCH_GATEWAY_JSON_DECODER must be stdlib or msgspec")


def decode_request(raw: bytes) -> Any:
    return request_decoder()(raw)
