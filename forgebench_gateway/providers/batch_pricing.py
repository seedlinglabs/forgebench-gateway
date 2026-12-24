"""Standalone prices for single-model batches, in the budget's integer unit.

Use the summary and private binding from the same batch_contract.prepare
readback. Reserve freeze(...)["estimate"] and persist the entire snapshot
privately with the attempt. The caller owns batch/file identity and I/O.
Only settle(...)["total_cost"] authorizes final spend, including zero.
A GatewayError leaves the hold pending for retry or reconciliation.
Combined tokens must fit a signed 32-bit count, rates and costs a signed
64-bit amount.
"""

from __future__ import annotations

import json
import re
from dataclasses import asdict, dataclass

from ..gateway_core.errors import GatewayError
from . import batch_contract as contract

_MAX_TOKENS = 2**31 - 1  # Same bound as batch_contract.usage.
_MAX_COST = 2**63 - 1
_DIGEST = re.compile("[0-9a-f]{64}")


@dataclass(frozen=True, slots=True)
class BatchRates:
    """Effective batch prices per token (e.g. nano-USD), with no further discount.

    Input is positive. Output is positive for chat and exactly zero for embeddings.
    """

    input_per_token: int
    output_per_token: int

    def __post_init__(self) -> None:
        if (type(self.input_per_token) is not int or not 0 < self.input_per_token <= _MAX_COST
                or type(self.output_per_token) is not int or not 0 <= self.output_per_token <= _MAX_COST):
            raise ValueError("Invalid batch rates")


def _require(valid: bool) -> None:
    if not valid:
        raise GatewayError(502, "Invalid batch evidence")


def _digest(value: object) -> bool:
    return isinstance(value, str) and _DIGEST.fullmatch(value) is not None


def _binding(binding: dict) -> None:
    _require(isinstance(binding, dict) and binding.keys() - {"vectors", "client_ids"} ==
             {"model", "endpoint", "digest", "ids", "caps"})
    _require(isinstance(binding["model"], str) and bool(binding["model"].strip()))
    _require(binding["endpoint"] in (contract.CHAT, contract.EMBED) and _digest(binding["digest"]))
    ids, caps = binding["ids"], binding["caps"]
    _require(isinstance(ids, list) and isinstance(caps, list) and 0 < len(ids) == len(caps) <= _MAX_TOKENS)
    _require(all(map(_digest, ids)) and len(set(ids)) == len(ids))
    if "client_ids" in binding:
        original = binding["client_ids"]
        _require(isinstance(original, dict) and original.keys() == set(ids)
                 and all(isinstance(v, str) and v.strip() and len(v) <= 128 for v in original.values())
                 and len(set(original.values())) == len(ids))
    if "vectors" in binding:
        vectors = binding["vectors"]
        _require(binding["endpoint"] == contract.EMBED and isinstance(vectors, dict)
                 and bool(vectors) and vectors.keys() <= set(ids))
        _require(all(isinstance(v, list) and len(v) == 2 and v[0] in ("float", "base64")
                     and type(v[1]) is int and 0 < v[1] <= 3072 for v in vectors.values()))
    low, high = (1, 4096) if binding["endpoint"] == contract.CHAT else (0, 0)
    _require(all(type(cap) is int and low <= cap <= high for cap in caps))


def _cost(rates: BatchRates, prompt: int, completion: int, requests: int) -> dict[str, int]:
    _require(type(prompt) is int and 0 <= prompt <= _MAX_TOKENS)
    _require(type(completion) is int and 0 <= completion <= _MAX_TOKENS - prompt)
    inputs = prompt * rates.input_per_token
    outputs = completion * rates.output_per_token
    _require(inputs + outputs <= _MAX_COST)
    return dict(requests=requests, prompt_tokens=prompt, completion_tokens=completion,
                input_cost=inputs, output_cost=outputs, total_cost=inputs + outputs)


def breakdown(summary: dict, binding: dict, rates: BatchRates) -> dict[str, int]:
    """Quote estimated input and every completion cap using effective batch rates."""
    _binding(binding)
    alias, endpoint = binding["model"], binding["endpoint"]
    if not isinstance(rates, BatchRates) or (rates.output_per_token == 0) != (endpoint == contract.EMBED):
        raise GatewayError(503, "Batch pricing unavailable")

    count = len(binding["ids"])
    _require(isinstance(summary, dict) and summary.get("endpoints") == [endpoint])
    _require(type(summary.get("line_count")) is int and summary["line_count"] == count)
    models = summary.get("models")
    _require(isinstance(models, dict) and models.keys() == {alias})
    stats = models[alias]
    _require(isinstance(stats, dict) and type(stats.get("requests")) is int and stats["requests"] == count)
    prompt, completion = stats.get("prompt_tokens"), stats.get("completion_tokens")
    _require(type(completion) is int and completion == sum(binding["caps"]))
    quote = _cost(rates, prompt, completion, count)
    if endpoint == contract.EMBED:
        _require(prompt >= count)
    return quote


def _checksum(terms: dict) -> str:
    # Detect accidental changes, including reassignment of caps between IDs.
    # The snapshot must still come from trusted storage.
    return contract.digest(json.dumps(terms, sort_keys=True, separators=(",", ":")).encode())


def freeze(summary: dict, binding: dict, upstream: str, rates: BatchRates) -> dict:
    """Pin the readback's upstream model and prices in a private JSON snapshot."""
    quote = breakdown(summary, binding, rates)
    _require(isinstance(upstream, str) and bool(upstream.strip()))
    terms = dict(
        binding={**binding, "ids": binding["ids"].copy(), "caps": binding["caps"].copy()},
        upstream=upstream, rates=asdict(rates), prompt_tokens=quote["prompt_tokens"],
        estimate=quote["total_cost"],
    )
    if "vectors" in binding:
        terms["binding"]["vectors"] = {k: v.copy() for k, v in binding["vectors"].items()}
    if "client_ids" in binding:
        terms["binding"]["client_ids"] = binding["client_ids"].copy()
    return {**terms, "checksum": _checksum(terms)}


def _restore(snapshot: dict) -> tuple[dict, str, BatchRates]:
    _require(isinstance(snapshot, dict) and snapshot.keys() == {
        "binding", "upstream", "rates", "prompt_tokens", "estimate", "checksum",
    })
    terms = snapshot.copy()
    checksum = terms.pop("checksum")
    try:
        _require(_digest(checksum) and checksum == _checksum(terms))
        rates = BatchRates(**terms["rates"])
    except (TypeError, ValueError, RecursionError, OverflowError):
        raise GatewayError(502, "Invalid batch evidence") from None
    binding, upstream = terms["binding"], terms["upstream"]
    _binding(binding)
    _require(isinstance(upstream, str) and bool(upstream.strip()))
    _require((rates.output_per_token == 0) == (binding["endpoint"] == contract.EMBED))
    quote = _cost(rates, terms["prompt_tokens"], sum(binding["caps"]), len(binding["ids"]))
    _require(type(terms["estimate"]) is int and terms["estimate"] == quote["total_cost"])
    return binding, upstream, rates


def settle(snapshot: dict, batch: dict, output: bytes | None = None) -> dict[str, int]:
    """Price only proven successes in a terminal provider response.

    Supply bounded JSONL bytes for the associated output file. With zero
    successes require no file and no data. Actual spend may exceed the hold.
    """
    binding, upstream, rates = _restore(snapshot)
    _require(isinstance(batch, dict) and batch.get("status") in ("completed", "failed", "cancelled", "expired"))
    _require(batch.get("endpoint", binding["endpoint"]) == binding["endpoint"])
    model = batch.get("model")
    if model is not None:
        pattern = re.escape(upstream) + r"(?:-\d{4}-\d{2}-\d{2})?"
        _require(isinstance(model, str) and re.fullmatch(pattern, model) is not None)
    count = contract.completed_count(batch, binding)
    file_id = batch.get("output_file_id")
    if not count:
        _require(file_id is None and (output is None or output == b""))
        return _cost(rates, 0, 0, 0)

    _require(isinstance(file_id, str) and bool(file_id.strip()) and isinstance(output, bytes))
    prompt, completion, seen = contract.usage(output, binding, count, {binding["model"]: upstream})
    contract.verify_totals(batch, prompt, completion)
    return _cost(rates, prompt, completion, seen)
