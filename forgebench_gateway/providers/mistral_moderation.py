"""Text moderation via LiteLLM 1.105.1's main.amoderation and MistralConfig."""

import json
from collections.abc import Mapping
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import PassthroughResult
from . import errors, transport
from .json_operations import _options, _require, _strings, _text

PATH = "/v1/moderations"
_URL = "https://api.mistral.ai/v1/moderations"


def _valid_usage(usage: Any) -> bool:
    if not isinstance(usage, dict):
        return False
    counts = []
    for names in (
        ("prompt_tokens", "input_tokens"),
        ("completion_tokens", "output_tokens"),
        ("total_tokens",),
    ):
        values = [usage[name] for name in names if name in usage]
        if any(type(n) is not int or n < 0 for n in values) or len(set(values)) > 1:
            return False
        counts.append(values[0] if values else None)
    prompt, completion, total = counts
    if prompt is None and total is None:
        return False
    if total is None:
        return True
    if prompt is None or completion is None:
        return total >= (prompt or completion or 0)
    # Mistral's documented total can exceed the two itemized counts.
    return total >= prompt + completion


def _verdict(item: Any) -> bool:
    if not isinstance(item, dict):
        return False
    categories = item.get("categories")
    if "categories" in item:
        if (
            not isinstance(categories, dict)
            or not categories
            or not all(type(value) is bool for value in categories.values())
        ):
            return False
        # Mistral returns per-category decisions. Never invent a score threshold.
        item.setdefault("flagged", any(categories.values()))
        if any(categories.values()) and item["flagged"] is False:
            return False
    return type(item.get("flagged")) is bool


async def send_moderation(
    body: Mapping[str, Any], *, model: str, key: str, timeout: float
) -> PassthroughResult:
    _require(
        isinstance(body, Mapping) and _text(body.get("model")) and _text(model), "model"
    )
    _require(
        _text(key) and key.isascii() and key.isprintable() and " " not in key,
        "credential",
    )
    alias = body["model"]
    upstream = dict(body, model=model)
    _options(upstream, fields={"input"})
    value = upstream.get("input")
    _require(_text(value) or _strings(value), "moderation input")
    count = 1 if isinstance(value, str) else len(value)
    response = await transport.send(
        _URL,
        headers={"authorization": f"Bearer {key}", "content-type": "application/json"},
        content=json.dumps(upstream, separators=(",", ":")).encode(),
        timeout=timeout,
        secrets=(key,),
    )
    try:
        result = response.json()
    except ValueError as exc:
        raise errors.rejected_reply(response, "Invalid JSON from provider") from exc
    items = result.get("results") if isinstance(result, dict) else None
    if (
        not isinstance(items, list)
        or "error" in result
        or len(items) != count
        or any(not _verdict(item) for item in items)
        or ("usage" in result and not _valid_usage(result["usage"]))
    ):
        raise errors.rejected_reply(response, "Invalid moderation response")
    result["model"] = alias
    return PassthroughResult(
        response.status_code,
        dict(response.headers),
        json_body=result,
        served_model=alias,
    )
