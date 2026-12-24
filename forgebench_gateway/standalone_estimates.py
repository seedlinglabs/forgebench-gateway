"""Answer token counts and cost quotes locally, and decide which callers may see prices.

Nothing here reaches a provider, selects a deployment or holds budget. Each answer
still takes a concurrency slot and spends from the caller's minute limits.
"""

from __future__ import annotations

from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass

from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse

from .gateway_core.access_policy import AccessPolicy
from .gateway_core.client_keys import ClientAccess
from .gateway_core.cost_estimate import QuoteRates
from .gateway_core.errors import GatewayError
from .prompt_sizing import PromptBound
from .providers import cost_estimate, execution, token_counter
from .providers.gemini import routes as gemini
from .providers.native import Target
from .standalone_admission import RequestAdmission
from .standalone_config import Route, destinations
from .standalone_discovery import Authenticate, ModelNotConfigured
from .standalone_response import error_response


@dataclass(frozen=True, slots=True, repr=False)
class LocalEstimates:
    """The token counter and published prices of one app. Requests share it."""

    routes: Mapping[str, Route]
    policy: AccessPolicy
    admission: RequestAdmission
    acquire_slots: Callable[[ClientAccess | None], Awaitable[Callable[[], Awaitable[None]] | None]]
    counter: token_counter.TokenCounter | None
    # Only aliases with one usable price across every deployment. None disables quotes.
    quotes: Mapping[str, QuoteRates] | None
    advertised: Mapping[str, dict[str, float]]  # The same prices, as discovery shows them.
    price_clients: frozenset[str] | None  # None shows prices to every caller.

    @classmethod
    def configure(
        cls, routes: Mapping[str, Route], policy: AccessPolicy, admission: RequestAdmission, acquire_slots, *,
        rates: Mapping[tuple[str, str], QuoteRates] | None,
        price_clients: frozenset[str] | None,
        environ: Mapping[str, str],
    ) -> LocalEstimates:
        """Load the configured tokenizer and match each alias to its (family, model) rates."""
        counter = token_counter.from_environment(environ) if token_counter.configured(environ) else None
        quotes: dict[str, QuoteRates] | None = None
        advertised: dict[str, dict[str, float]] = {}
        if rates is not None:
            rates = dict(rates)
            if not rates or any(not isinstance(rate, QuoteRates) for rate in rates.values()):
                raise ValueError("Expected text token rates for cost estimates")
            quotes = {}
            # Validate before comparing Decimals.
            public = {key: cost_estimate.advertised_rates(rate) for key, rate in rates.items()}
            for alias, route in routes.items():
                keys = [(t.family, t.model) for t in destinations(route)]
                first = keys[0]
                if all(public.get(key) and rates[key] == rates[first] for key in keys):
                    quotes[alias] = rates[first]
                    advertised[alias] = public[first]
        return cls(routes, policy, admission, acquire_slots, counter, quotes, advertised, price_clients)

    def prices_visible(self, access: ClientAccess | None) -> bool:
        return self.price_clients is None or (access is not None and access.client_id in self.price_clients)

    def advertised_rates(self, access: ClientAccess | None, alias: str) -> dict[str, float]:
        return self.advertised.get(alias, {}) if self.prices_visible(access) else {}

    def install(
        self, app: FastAPI, authenticate: Authenticate, require_chat: Callable[[str], object],
    ) -> None:
        """Register the configured operations. require_chat refuses aliases that cannot serve text Chat."""

        async def authorize(request: Request) -> ClientAccess | None:
            access = await authenticate(request)
            if self.policy.lacks_team(access):
                raise HTTPException(403, "Gateway concurrency limit unavailable")
            return access

        async def count_tokens(request: Request):
            return await self._count_tokens(request, await authorize(request))

        async def quote(request: Request):
            return await self._quote(request, await authorize(request), require_chat)

        if self.counter is not None:
            app.add_api_route(token_counter.PATH, count_tokens, methods=["POST"])
        if self.quotes is not None:
            app.add_api_route(cost_estimate.PATH, quote, methods=["POST"])

    async def _count_tokens(self, request: Request, access: ClientAccess | None) -> JSONResponse:
        body = await self.counter.read(request)
        alias = body["model"]
        target, *others = self._granted_targets(access, alias)
        # Token counting depends on the vocabulary, not the provider's
        # supported Chat options. Replicas must agree on the model.
        if target.family not in ("openai", "azure") or any(
            (other.family, other.model) != (target.family, target.model) for other in others
        ):
            raise HTTPException(400, "Local Chat token estimate unavailable for this model")

        async def answer() -> JSONResponse:
            total = await self.counter.count(body, target.model)
            await self._charge(access, token_counter.PATH, alias, target, total)
            return self.counter.response(alias, total)

        return await self._with_slot(request, access, answer)

    async def _quote(
        self, request: Request, access: ClientAccess | None, require_chat: Callable[[str], object],
    ) -> JSONResponse:
        if not self.prices_visible(access):
            raise HTTPException(403, "Cost estimates unavailable for this client")
        body = await cost_estimate.read(request)
        target = self._granted_targets(access, body.model)[0]

        async def answer() -> JSONResponse:
            # Hypothetical tokens do not consume the inference TPM allowance.
            await self._charge(access, cost_estimate.PATH, body.model, target, 0)
            require_chat(body.model)
            return cost_estimate.response(body, self.quotes.get(body.model))

        return await self._with_slot(request, access, answer)

    async def gemini_count(
        self, request: Request, access: ClientAccess | None, target: Target, body: dict,
    ) -> JSONResponse:
        """Answer countTokens for a translated body whose alias the caller may use."""

        async def answer() -> JSONResponse:
            call = gemini.estimate(target, body)
            await self.admission.charge_local(access, call)
            return JSONResponse({"totalTokens": call.estimated_prompt_tokens})

        return await self._with_slot(request, access, answer)

    def _granted_targets(self, access: ClientAccess | None, alias: str) -> tuple[Target, ...]:
        route = self.routes.get(alias)
        if route is None or not self.policy.model_allowed(access, alias):
            raise ModelNotConfigured()
        return destinations(route)

    async def _charge(
        self, access: ClientAccess | None, path: str, alias: str, target: Target, tokens: int,
    ) -> None:
        await self.admission.charge_local(access, execution.Call(
            path, alias, target.family, target.model, False, tokens, 0, PromptBound(tokens), None,
        ))

    async def _with_slot(
        self, request: Request, access: ClientAccess | None, answer: Callable[[], Awaitable[JSONResponse]],
    ) -> JSONResponse:
        release_slot = None
        try:
            release_slot = await self.acquire_slots(access)
            return await answer()
        except GatewayError as exc:
            return error_response(request, exc)
        finally:
            if release_slot is not None:
                await release_slot()
