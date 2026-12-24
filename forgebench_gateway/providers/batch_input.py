"""Validate OpenAI batch JSONL before upload and again before creation."""

import json
import secrets
from io import BytesIO
from typing import Any

from ..gateway_core.errors import GatewayError
from . import json_operations
from . import openai_chat as chat
from .batch_limits import BatchLimits, DEFAULT_LIMITS
from .request_json import strict_json

_CHAT = "/v1/chat/completions"
_EMBED = "/v1/embeddings"
_FIELDS = {"custom_id", "method", "url", "body"}
_FORBIDDEN = chat._CONTROLS - {"model", "stream"}


def _body(url: str, body: dict[str, Any], model: str) -> dict[str, Any]:
    if url == _EMBED:
        payload = dict(body, model=model)
        json_operations._embeddings("openai", payload)
        return payload

    # Native chat strips gateway controls and null options before checking keys.
    if (
        _FORBIDDEN.intersection(body)
        or body.get("stream", False) is not False
        or None in body.values()
    ):
        raise ValueError
    return chat.OpenAIChatSender.build_request(
        chat.FAMILIES["openai"], model, body, stream=False
    )


def validate(
    data: bytes,
    models: dict[str, str],
    *,
    endpoint: str | None = None,
    limits: BatchLimits = DEFAULT_LIMITS,
    private_ids: dict[str, str] | None = None,
) -> bytes:
    """Rewrite aliases on upload. With an endpoint, verify and retain the original bytes."""
    limit = limits.file_max_bytes
    if len(data) > limit:
        raise GatewayError(413, "Batch input exceeds the file size limit")
    seen: set[str] = set()
    expected_url = endpoint
    expected_model = None
    output = BytesIO()
    for number, line in enumerate(BytesIO(data), 1):
        if number > limits.max_lines:
            raise GatewayError(413, "Batch input exceeds the line limit")
        try:
            row = strict_json(line)
            if not isinstance(row, dict) or row.keys() != _FIELDS:
                raise ValueError
            identifier, url, body = row["custom_id"], row["url"], row["body"]
            if (
                not isinstance(identifier, str)
                or not identifier.strip()
                or identifier in seen
                or row["method"] != "POST"
                or url not in (_CHAT, _EMBED)
                or (expected_url is not None and url != expected_url)
                or not isinstance(body, dict)
            ):
                raise ValueError
            alias = body.get("model")
            if (
                not isinstance(alias, str)
                or not alias.strip()
                or alias not in models
                or (expected_model is not None and alias != expected_model)
            ):
                raise ValueError
            seen.add(identifier)
            if private_ids is not None:
                # Different owners often submit "row-1". A result for one
                # upload must not verify as a result for a different upload.
                if endpoint is not None or len(identifier) > 128:
                    raise ValueError
                identifier.encode("utf-8")
                opaque = "fb_" + secrets.token_hex(16)
                if opaque in private_ids:
                    raise ValueError
                private_ids[opaque] = identifier
                row["custom_id"] = opaque
            expected_url, expected_model = url, alias
            payload = _body(url, body, models[alias])
            if endpoint is not None and payload != body:
                raise ValueError
            row["body"] = payload
            encoded = json.dumps(
                row, ensure_ascii=False, allow_nan=False, separators=(",", ":")
            ).encode()
        except (
            ValueError,
            TypeError,
            KeyError,
            RecursionError,
            OverflowError,
            chat.HandBack,
            GatewayError,
        ):
            raise GatewayError(400, f"Invalid batch input on line {number}") from None
        if endpoint is None:
            if output.tell() + len(encoded) + 1 > limit:
                raise GatewayError(413, "Batch input exceeds the file size limit")
            output.write(encoded)
            output.write(b"\n")
    if not seen:
        raise GatewayError(400, "Empty batch input")
    return data if endpoint is not None else output.getvalue()
