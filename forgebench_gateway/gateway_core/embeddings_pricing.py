"""Opt-in standalone input-only embeddings pricing in integer money units."""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Mapping
from decimal import Decimal
from typing import TYPE_CHECKING

from .budget import BudgetStore, Hold, _amount, budget_admit
from .errors import GatewayError
from .text_pricing import NO_PRICE

if TYPE_CHECKING:
    from ..providers.unit_execution import UnitCall, UnitFinish, UnitOutcome


def _verified_tokens(outcome: UnitOutcome) -> int | None:
    # actual_quantity alone can be a fallback from total_tokens. Require
    # corroborating normalized input and total counts, including for zero.
    prompt = outcome.prompt_tokens
    completion = outcome.completion_tokens
    actual = outcome.actual_quantity
    if (
        outcome.usage_unverified
        or type(prompt) is not int or prompt < 0
        or type(outcome.total_tokens) is not int or outcome.total_tokens != prompt
        or not isinstance(actual, Decimal) or not actual.is_finite() or actual != prompt
        or (completion is not None and (type(completion) is not int or completion != 0))
        or outcome.search_units is not None
    ):
        return None
    if outcome.state != "complete" or type(outcome.status) is not int or not 200 <= outcome.status < 300:
        # A local wait can fail or be cancelled before any provider dispatch.
        local = outcome.local_embedding_tokens
        if outcome.state in ("failed", "interrupted") and type(local) is int and local == prompt == 0:
            return 0
        return None
    return prompt


def scoped_embeddings_budget_admit(
    stores: Mapping[str, BudgetStore],
    rates: Mapping[tuple[str, str, str], int],
    attempt_id: Callable[[UnitCall], str],
    *,
    strict: bool = False,
) -> Callable[[str, UnitCall], Awaitable[UnitFinish]]:
    """Pass as client_unit_admit with a separate store per client and period.

    Rate keys are exact (client_id, provider, upstream_model) triples. Specify
    nonnegative integer units per input token, including zero only if free.
    Use one currency scale and unique opaque attempt IDs across each store.
    Configure only flat input-only routes with trustworthy normalized usage.
    Rebuild to change prices. Reconcile pending holds offline. Estimates do
    not cap actual spend.
    """
    prices = dict(rates)
    for key, rate in prices.items():
        if (
            not isinstance(key, tuple) or len(key) != 3
            or any(type(part) is not str or not part.strip() for part in key)
        ):
            raise ValueError("Expected client, provider and upstream model")
        _amount(rate)

    async def admit(client_id: str, call: UnitCall) -> UnitFinish:
        store = stores.get(client_id)
        if store is None:
            raise GatewayError(403, "Gateway budget unavailable")
        rate = prices.get((client_id, call.provider, call.upstream_model))
        estimate = call.estimated_quantity
        if (
            rate is None or call.path != "/v1/embeddings" or call.unit != "tokens"
            or call.n_documents is not None
            or not isinstance(estimate, Decimal) or not estimate.is_finite()
            or estimate <= 0 or estimate != estimate.to_integral_value()
        ):
            raise GatewayError(400, NO_PRICE)

        def quote(request: UnitCall) -> Hold:
            tokens = int(estimate)
            if strict:
                # The body's length covers its text, whose tokens can't be more than its bytes.
                tokens = max(tokens, request.input_ceiling or 0)
            return Hold(attempt_id(request), tokens * rate, strict=strict)

        def measure(request: UnitCall, outcome: UnitOutcome) -> int | None:
            if outcome.unsent or outcome.turned_away:
                return 0
            tokens = _verified_tokens(outcome)
            return None if tokens is None else tokens * rate

        return await budget_admit(store, quote, measure)(call)

    return admit
