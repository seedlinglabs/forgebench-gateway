"""Bounded, single-model OpenAI batches and verification of provider usage.

The binding records the public alias, exact file digest and per-ID
digest/cap pairs for reconciling unordered, possibly partial output.
With private IDs it also contains caller data and must be encrypted.
"""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Callable, Collection
from decimal import Decimal
from io import BytesIO

from ..gateway_core.errors import GatewayError
from ..gateway_core.tokens import estimate_tokens
from ..prompt_sizing import usage_from_messages
from ..gateway_core.strict_holds import input_ceiling
from . import batch_input
from .plausible import MOST_TOKENS
from .request_json import strict_json
from .batch_limits import DEFAULT_LIMITS, BatchLimits

CHAT = "/v1/chat/completions"
EMBED = "/v1/embeddings"


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _require(ok: bool, status: int = 400) -> None:
    if not ok:
        raise GatewayError(status, "Invalid native batch input" if status == 400 else "Invalid batch evidence")


def _tokens(body: dict, endpoint: str, *, strict: bool = False) -> tuple[int, int]:
    """The input and the longest reply. ``strict`` never counts less input than the provider bills."""
    if endpoint == EMBED:
        # Exactly one input vector per line. No caller-controlled user attribution.
        _require(not body.keys() - {"input", "model", "encoding_format", "dimensions"})
        value = body["input"]
        _require(isinstance(value, str) and bool(value.strip()) and len(value.encode()) <= 8192)
        return len(value.encode()) if strict else max(1, estimate_tokens(value)), 0
    _require(not body.keys() - {"model", "messages", "max_tokens", "max_completion_tokens", "stream"})
    _require(len(body.keys() & {"max_tokens", "max_completion_tokens"}) == 1)
    cap = body.get("max_completion_tokens", body.get("max_tokens"))
    _require(type(cap) is int and 1 <= cap <= 4096)
    for message in body["messages"]:
        _require(message.keys() == {"role", "content"} and message["role"] in ("user", "system", "assistant")
                 and isinstance(message["content"], str))
    if strict:
        return input_ceiling(None, body, images=False, tools=False), cap
    return usage_from_messages(body["messages"]), cap


def prepare(
    data: bytes,
    models: dict[str, str],
    *,
    expected: dict | None = None,
    limits: BatchLimits = DEFAULT_LIMITS,
    embedding_models: Collection[str] | None = None,
    bind_vectors: bool = False,
    private_rows: bool = False,
    price: Callable[[str, str, int, int], Decimal] | None = None,
    strict: Collection[str] = (),
) -> tuple[bytes, dict, dict]:
    """Return provider bytes, a public summary and a private binding.

    Supply embedding aliases to restrict each model to its endpoint. When
    provided, price(alias, endpoint, prompt, cap) runs per line on both
    upload and readback. Unpriced summaries omit cost_usd. Aliases in strict
    count input so that it can never be too low.
    """
    private_ids = {} if private_rows and expected is None else None
    if expected is None:
        wire = batch_input.validate(data, models, limits=limits, private_ids=private_ids)
        # Validation has already enforced one alias across every line. Read
        # it from the original, since several aliases can share an upstream.
        model = json.loads(BytesIO(data).readline())["body"]["model"]
    else:
        _require(digest(data) == expected["digest"], 502)
        model = expected["model"]
        upstream = models[model]
        wire = batch_input.validate(data, {upstream: upstream}, endpoint=expected["endpoint"], limits=limits)

    ids = []
    caps = []
    vectors = {}
    prompt = completion = 0
    cost = Decimal(0)
    for line in BytesIO(wire):
        row = json.loads(line)
        body = row["body"]
        endpoint = row["url"]
        if embedding_models is not None:
            _require((model in embedding_models) == (endpoint == EMBED))
        _require(len(row["custom_id"]) <= 128)
        ids.append(digest(row["custom_id"].encode()))
        p, c = _tokens(body, endpoint, strict=model in strict)
        if endpoint == EMBED and bind_vectors and ("dimensions" in body or "encoding_format" in body):
            width = 1536 if models[model] == "text-embedding-3-small" else 3072
            _require(body.get("dimensions", width) <= width)
            vectors[ids[-1]] = [body.get("encoding_format", "float"), body.get("dimensions", width)]
        caps.append(c)
        prompt += p
        completion += c
        if price is not None:
            cost += price(model, endpoint, p, c)
    binding = dict(model=model, endpoint=endpoint, digest=digest(wire), ids=ids)
    if expected is not None:
        _require(all(expected[k] == v for k, v in binding.items()), 502)
    if private_ids is not None:
        binding["client_ids"] = {digest(k.encode()): v for k, v in private_ids.items()}
    elif expected is not None and "client_ids" in expected:
        _require(expected["client_ids"].keys() == set(ids), 502)
        binding["client_ids"] = expected["client_ids"].copy()
    if bind_vectors and expected is not None and "vectors" in expected:
        _require(expected["vectors"] == vectors, 502)
    if vectors and (expected is None or "vectors" in expected):
        binding["vectors"] = vectors
    binding["caps"] = caps
    if expected is not None and "caps" in expected:
        _require(expected["caps"] == caps, 502)
    stats: dict[str, int | str] = dict(requests=len(ids), prompt_tokens=prompt, completion_tokens=completion)
    if price is not None:
        stats["cost_usd"] = str(cost)
    return wire, dict(line_count=len(ids), endpoints=[endpoint], models={model: stats}), binding


def completed_count(batch: dict, binding: dict) -> int:
    counts = batch.get("request_counts")
    _require(isinstance(counts, dict), 502)
    total, ok, failed = (counts.get(k) for k in ("total", "completed", "failed"))
    _require(all(type(n) is int and n >= 0 for n in (total, ok, failed)), 502)
    _require(ok + failed <= total <= len(binding["ids"]), 502)
    if batch["status"] in ("cancelled", "expired"):
        _require(total == len(binding["ids"]), 502)
    if batch["status"] == "completed":
        _require(ok + failed == total == len(binding["ids"]), 502)
    _require(bool(batch.get("output_file_id")) == bool(ok), 502)
    if not ok:
        verify_totals(batch, 0, 0)
    return ok


def public_usage(usage: object) -> dict | None:
    """Render complete counters as OpenAI BatchUsage, including Chat aliases.

    Older jobs can lack the cache or reasoning breakdown. Omit the optional
    summary in that case instead of fabricating zeros or exposing a partial
    object that strict clients reject.
    """
    if not isinstance(usage, dict):
        return None
    result = {}
    for key, alias, detail in (("input_tokens", "prompt_tokens", "cached_tokens"),
                               ("output_tokens", "completion_tokens", "reasoning_tokens")):
        count = usage.get(key, usage.get(alias))
        if type(count) is not int or count < 0:
            return None
        subtotal = None
        for field in (key, alias):
            if field in usage and (type(usage[field]) is not int or usage[field] != count):
                return None
            if field + "_details" in usage:
                details = usage[field + "_details"]
                value = details.get(detail) if isinstance(details, dict) else None
                if type(value) is not int or not 0 <= value <= count:
                    return None
                if subtotal is not None and subtotal != value:
                    return None
                subtotal = value
        if subtotal is None:
            return None
        result[key] = count
        result[key + "_details"] = {detail: subtotal}
    total = usage.get("total_tokens")
    if type(total) is not int or total != result["input_tokens"] + result["output_tokens"]:
        return None
    result["total_tokens"] = total
    return result


def public_batch(batch: dict) -> dict:
    """Project the HTTP response without altering stored settlement evidence."""
    if batch.get("usage") is None:
        return batch
    result = batch.copy()
    usage = public_usage(result.pop("usage"))
    if usage is not None:
        result["usage"] = usage
    return result


def verify_totals(batch: dict, prompt: int, completion: int) -> None:
    """Where supplied, provider-level usage must agree with the output."""
    totals = batch.get("usage")
    if totals is None:
        return
    _require(isinstance(totals, dict), 502)
    for name, value in (("input_tokens", prompt), ("output_tokens", completion),
                        ("prompt_tokens", prompt), ("completion_tokens", completion),
                        ("total_tokens", prompt + completion)):
        if name in totals:
            _require(type(totals[name]) is int and totals[name] == value, 502)


def usage(data: bytes, binding: dict, count: int, models: dict[str, str]) -> tuple[int, int, int]:
    """Never turn missing, duplicated or malformed output into a free job."""
    caps = binding.get("caps", [4096] * len(binding["ids"]))
    remaining = dict(zip(binding["ids"], caps, strict=True))
    prompt = completion = seen = 0
    chat = binding["endpoint"] == CHAT
    upstream = models[binding["model"]]
    try:
        for line in BytesIO(data):
            item = strict_json(line)
            cap = remaining.pop(digest(item["custom_id"].encode()))
            response = item["response"]
            _require(item.get("error") is None and response["status_code"] == 200, 502)
            body = response["body"]
            _require(re.fullmatch(re.escape(upstream) + r"(?:-\d{4}-\d{2}-\d{2})?", body["model"]), 502)
            reported = body["usage"]
            p = reported["prompt_tokens"]
            c = reported["completion_tokens"] if chat else reported.get("completion_tokens", 0)
            _require(type(p) is int and 0 < p <= MOST_TOKENS and type(c) is int and 0 <= c <= (cap if chat else 0), 502)
            verify_totals(body, p, c)
            prompt += p
            completion += c
            seen += 1
    except (ValueError, KeyError, AttributeError, TypeError, RecursionError, OverflowError):
        raise GatewayError(502, "Invalid batch output") from None
    _require(seen == count and prompt + completion <= 2**31 - 1, 502)
    return prompt, completion, seen
