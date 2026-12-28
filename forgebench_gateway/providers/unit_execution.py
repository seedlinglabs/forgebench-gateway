"""Optional standalone admission for buffered operations. The host owns pricing.

A missing actual quantity is unknown. The host must retain its reservation or
apply its own fallback policy, never interpret missing evidence as free usage.
"""

from __future__ import annotations

import os
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from decimal import Decimal
from typing import Any, Literal, Protocol

import anyio
import httpx

from ..gateway_core import budget_evidence
from ..gateway_core.audio_duration import (
    DEFAULT_MAX_AUDIO_SECONDS,
    AudioInconsistent,
    AudioTooLong,
    NotAudio,
    probe_seconds,
)
from ..gateway_core.document_probe import inline_bytes, pdf_pages
from ..gateway_core.embedding_cache import EmbeddingReuse
from ..gateway_core.errors import GatewayError
from ..gateway_core.rate_limit import keep_estimate
from ..gateway_core.results import PassthroughResult, UsageUnit
from ..gateway_core.tokens import estimate_tokens
from ..request_limits import BODY_LENGTH
from .plausible import MOST_TOKENS, embedding_ceiling


@dataclass(frozen=True, slots=True)
class UnitCall:
    path: str
    model: str
    provider: str
    upstream_model: str
    unit: UsageUnit
    estimated_quantity: Decimal
    # Rerank pricing depends on documents even when token usage is absent.
    n_documents: int | None = None
    input_ceiling: int | None = None  # No fewer than the input tokens, for strict budgets.


@dataclass(frozen=True, slots=True)
class UnitOutcome:
    state: Literal["complete", "failed", "interrupted"]
    status: int | None
    actual_quantity: Decimal | None = None
    prompt_tokens: int | None = None
    completion_tokens: int | None = None
    total_tokens: int | None = None
    search_units: int | None = None
    usage_unverified: bool = False
    # Only set when no provider dispatch occurred. Shared TPM counts delivered tokens.
    local_embedding_tokens: int | None = None
    # The adapter refused the request before any possible send.
    unsent: bool = False
    # More usage than the request allows. Also unverified. See plausible.
    implausible: bool = False
    # The provider was too busy to start, so it bills nothing.
    turned_away: bool = False


UnitFinish = Callable[[UnitOutcome], Awaitable[None]]
UnitAdmit = Callable[[UnitCall], Awaitable[UnitFinish]]
Result = PassthroughResult | httpx.Response


class Sender(Protocol):
    async def __call__(
        self, body: dict[str, Any], *, model: str, key: str, timeout: float
    ) -> Result: ...


def _count(*values: Any) -> int | None:
    return next((v for v in values if type(v) is int and v >= 0), None)


def _mapping(value: Any) -> dict:
    return value if isinstance(value, dict) else {}


def _indexes(value: Any) -> bool:
    return (
        isinstance(value, list)
        and bool(value)
        and all(_count(i) is not None for i in value)
    )


def _embedding_tokens(value: Any) -> int | None:
    if isinstance(value, str):
        return estimate_tokens(value)
    if _indexes(value):
        return len(value)
    if isinstance(value, list) and value:
        if all(isinstance(item, str) and item for item in value):
            return sum(map(estimate_tokens, value))
        if all(map(_indexes, value)):
            return sum(map(len, value))
    return None


def _pages(body: dict) -> int | None:
    if "pages" in body:
        return len(body["pages"]) if _indexes(body["pages"]) else None
    doc = _mapping(body.get("document"))
    if doc.get("type") == "image_url" and doc.get("image_url"):
        return 1
    mime, raw = inline_bytes(doc.get("document_url"))
    if mime == "application/pdf" and raw:
        return pdf_pages(raw)
    return None


def _request(family: str, path: str, body: dict, model: str) -> UnitCall:
    unit: UsageUnit
    quantity: int | Decimal | None = None
    documents = None
    value = body.get("input")
    if path == "/v1/embeddings":
        unit = "tokens"
        quantity = _embedding_tokens(value)
    elif path == "/v1/moderations":
        unit = "tokens"
        texts = [value] if isinstance(value, str) else value
        if (
            isinstance(texts, list)
            and texts
            and all(isinstance(t, str) and t for t in texts)
        ):
            quantity = sum(map(estimate_tokens, texts))
    elif path == "/v1/rerank":
        unit = "tokens"
        docs, query = body.get("documents"), body.get("query")
        if isinstance(docs, list) and docs and isinstance(query, str) and query:
            texts = [d if isinstance(d, str) else _mapping(d).get("text") for d in docs]
            if all(isinstance(t, str) and t for t in texts):
                documents = len(docs)
                quantity = estimate_tokens(query) + sum(map(estimate_tokens, texts))
    elif path in ("/v1/images/generations", "/v1/images/edits"):
        unit = "images"
        quantity = _count(body.get("n", 1))
    elif path == "/v1/ocr":
        unit = "pages"
        quantity = _pages(body)
    elif path == "/v1/audio/speech":
        unit = "characters"
        if isinstance(value, str):
            quantity = len(value)
    elif path in ("/v1/audio/transcriptions", "/v1/audio/translations"):
        unit = "audio_seconds"
        audio = body.get("file")
        if isinstance(audio, bytes) and audio:
            limit = int(os.getenv("VOICE_MAX_AUDIO_SECONDS", DEFAULT_MAX_AUDIO_SECONDS))
            try:
                quantity = probe_seconds(audio, filename=body.get("filename"), limit=limit)
            except AudioTooLong as exc:
                raise GatewayError(413, "Audio too long") from exc
            except (AudioInconsistent, NotAudio):
                pass
    else:
        raise GatewayError(400, "Operation requires unit-specific admission")
    alias = body.get("model")
    if not quantity or quantity <= 0 or not isinstance(alias, str) or not alias:
        raise GatewayError(400, "Cannot determine reservation units")
    return UnitCall(path, alias, family, model, unit, Decimal(quantity), documents, input_ceiling=BODY_LENGTH.get())


def _outcome(
    call: UnitCall, state: Literal["complete", "failed"], status: int | None, data: dict
) -> UnitOutcome:
    usage = _mapping(data.get("usage"))
    meta = _mapping(data.get("meta"))
    billed = _mapping(meta.get("billed_units"))
    tokens = _mapping(meta.get("tokens"))
    prompt = _count(
        usage.get("prompt_tokens"),
        usage.get("input_tokens"),
        tokens.get("input_tokens"),
        billed.get("input_tokens"),
    )
    completion = _count(
        usage.get("completion_tokens"),
        usage.get("output_tokens"),
        tokens.get("output_tokens"),
        billed.get("output_tokens"),
    )
    total = _count(usage.get("total_tokens"), billed.get("total_tokens"))
    actual: Decimal | None = None
    if call.unit == "tokens":
        count = (
            _count(total, prompt)
            if call.n_documents or call.path == "/v1/moderations"
            else _count(prompt, total)
        )
        if count is not None:
            actual = Decimal(count)
    elif call.unit == "characters" and state == "complete":
        # Speech input length is exact even for a binary response.
        actual = call.estimated_quantity
    elif call.unit == "audio_seconds":
        for seconds in (
            data.get("duration"),
            usage.get("seconds"),
            usage.get("duration"),
        ):
            if type(seconds) in (int, float, Decimal):
                value = Decimal(str(seconds))
                if value.is_finite() and value >= 0:
                    actual = value
                    break
    elif call.unit == "pages":
        pages = _count(
            _mapping(data.get("usage_info")).get("pages_processed"),
            usage.get("pages_processed"),
        )
        if pages is not None:
            actual = Decimal(pages)
        elif isinstance(data.get("pages"), list):
            actual = Decimal(len(data["pages"]))
    elif call.unit == "images" and isinstance(data.get("data"), list):
        actual = Decimal(len(data["data"]))
    # Normalization selects the first usable counter for compatibility.
    # Monetary settlement must also see malformed or conflicting alternatives.
    unverified = False
    if call.path == "/v1/embeddings":
        unverified = any(
            type(source[key]) is not int or source[key] != expected
            for source in (usage, tokens, billed)
            for key, expected in (
                ("input_tokens", prompt), ("prompt_tokens", prompt), ("total_tokens", total),
                ("completion_tokens", 0), ("output_tokens", 0),
            )
            if key in source
        ) or "search_units" in billed or (
            prompt is not None and total is not None and prompt != total
        )
    ceiling = embedding_ceiling(int(call.estimated_quantity)) if call.path == "/v1/embeddings" else MOST_TOKENS
    implausible = any(count is not None and count > ceiling for count in (prompt, completion, total))
    return UnitOutcome(
        state,
        status,
        actual,
        prompt,
        completion,
        total,
        _count(billed.get("search_units")),
        usage_unverified=unverified or implausible,
        implausible=implausible,
    )


async def admit_embedding_hit(body: dict, model: str, admit: UnitAdmit | None) -> None:
    """Apply live admission on a local hit and report verified zero provider units."""
    if admit is None:
        return
    finish = await admit(_request("openai", "/v1/embeddings", body, model))
    if finish is not keep_estimate:
        with anyio.CancelScope(shield=True):
            await finish(UnitOutcome("complete", 200, Decimal(0), prompt_tokens=0, total_tokens=0))


async def execute(
    send: Sender,
    family: str,
    path: str,
    body: dict[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
    admit: UnitAdmit | None = None,
    embedding_reuse: EmbeddingReuse | None = None,
) -> Result | bytes:
    if admit is None and embedding_reuse is None:
        return await send(body, model=model, key=key, timeout=timeout)
    if admit is not None:
        call = _request(family, path, body, model)
        finish = await admit(call)
    else:
        finish = keep_estimate
    if embedding_reuse is not None:
        # Admission must precede the bounded wait. A cancelled waiter spent no
        # provider units, unlike an interrupted send whose usage is unknown.
        try:
            hit, timeout = await embedding_reuse.acquire(timeout)
            if timeout <= 0:
                raise GatewayError(504, "Embedding cache wait exceeded the request timeout")
        except BaseException as exc:
            if finish is not keep_estimate:
                status = exc.status_code if isinstance(exc, GatewayError) else None
                with anyio.CancelScope(shield=True):
                    await finish(UnitOutcome(
                        "failed" if isinstance(exc, Exception) else "interrupted", status,
                        Decimal(0), prompt_tokens=0, total_tokens=0, local_embedding_tokens=0,
                    ))
            raise
        if hit is not None:
            if finish is not keep_estimate:
                with anyio.CancelScope(shield=True):
                    await finish(UnitOutcome(
                        "complete", 200, Decimal(0), prompt_tokens=0, total_tokens=0,
                        local_embedding_tokens=hit.tokens,
                    ))
            return hit.payload
    if finish is keep_estimate:
        return await send(body, model=model, key=key, timeout=timeout)
    outcome = UnitOutcome("interrupted", None)
    try:
        result = await send(body, model=model, key=key, timeout=timeout)
        status = result.status_code
        if isinstance(result, PassthroughResult):
            data = _mapping(result.json_body)
        elif call.unit == "characters":
            data = {}
        else:
            try:
                data = _mapping(result.json())
            except (ValueError, RecursionError):
                data = {}
        outcome = _outcome(
            call, "complete" if 200 <= status < 300 else "failed", status, data
        )
        return result
    except GatewayError as exc:
        if budget_evidence.local_refusal(exc):
            outcome = UnitOutcome("failed", exc.status_code, unsent=True)
        elif budget_evidence.turned_away(exc):
            outcome = UnitOutcome("failed", exc.status_code, turned_away=True)
        else:
            outcome = _outcome(call, "failed", exc.status_code, {"usage": exc.usage})
        raise
    except Exception:
        outcome = UnitOutcome("failed", None)
        raise
    finally:
        with anyio.CancelScope(shield=True):
            await finish(outcome)
