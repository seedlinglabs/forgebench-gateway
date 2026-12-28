"""Apply RPM and TPM windows to standalone requests and report them in headers.

gateway_core.rate_limit owns the window arithmetic. This module decides which
windows a call must fit, orders minute admission around an optional budget hook,
and turns the admission snapshot into X-RateLimit response headers.
"""

import logging
from collections.abc import Awaitable, Callable, Collection, Mapping
from contextvars import ContextVar
from dataclasses import dataclass
from math import ceil

import anyio
from fastapi import Request
from fastapi.responses import Response
from fastapi.routing import APIRoute

from .gateway_core.errors import GatewayError, LimitExceeded
from .gateway_core.rate_limit import (
    Admission, MinuteLimiter, MinuteUsage, SharedMinuteStore, keep_estimate, validate_model_scopes,
)
from .gateway_core.text_pricing import PricedTextFinish
from .providers import execution, unit_execution

logger = logging.getLogger(__name__)

Call = execution.Call | unit_execution.UnitCall
Finish = execution.Finish | unit_execution.UnitFinish
ClientHook = Callable[[str, Call], Awaitable[Finish]]


class MinuteLimitExceeded(LimitExceeded):
    def __init__(self, seconds: int | None):
        super().__init__(
            "Gateway rate limit exceeded", retry_after=str(seconds) if seconds is not None else None,
        )


class MinuteHeaders:
    """The windows one request was checked against, before its own charge."""

    def __init__(self):
        self.windows: list[MinuteUsage] = []
        self.denied = False
        self.tokens = 0

    def check(self, decision: Admission, tokens: int) -> None:
        if not decision.accepted:
            self.denied = True
            raise MinuteLimitExceeded(decision.retry_after)
        self.tokens = tokens

    def apply(self, response: Response) -> None:
        if self.denied:
            if response.status_code != 429:
                return
        elif not 200 <= response.status_code < 300:
            return

        # The smallest cap and the least available capacity can come from
        # different windows. A rejected call consumes neither allowance.
        def write(unit: str, limits: list[tuple[int, int]], charge: int) -> None:
            if limits:
                response.headers[f"x-ratelimit-limit-{unit}"] = str(min(cap for cap, _ in limits))
                remaining = min(cap - used for cap, used in limits) - charge
                response.headers[f"x-ratelimit-remaining-{unit}"] = str(max(0, remaining))

        write(
            "requests", [(w.rpm, w.requests) for w in self.windows if w.rpm is not None],
            0 if self.denied else 1,
        )
        write("tokens", [(w.tpm, w.tokens) for w in self.windows if w.tpm is not None], self.tokens)


_minute_headers = ContextVar[MinuteHeaders | None]("minute_headers", default=None)


class MinuteRoute(APIRoute):
    """Attach the admission snapshot after protocol conversion, before SSE starts."""

    def get_route_handler(self):
        handle = super().get_route_handler()

        async def with_headers(request: Request) -> Response:
            headers = MinuteHeaders()
            token = _minute_headers.set(headers)
            try:
                response = await handle(request)
            finally:
                _minute_headers.reset(token)
            if headers.windows:
                headers.apply(response)
            return response

        return with_headers


def rate_tokens(call: Call) -> int:
    """The estimate charged at admission. Units other than tokens only count as requests."""
    if isinstance(call, execution.Call):
        return call.estimated_prompt_tokens + call.estimated_completion_tokens
    return ceil(call.estimated_quantity) if call.unit == "tokens" else 0


def actual_tokens(call, outcome) -> int | None:
    """Verified final usage, or None when the admission estimate must stand."""
    if outcome.turned_away:
        return 0
    if outcome.usage_unverified:
        return None
    if isinstance(call, unit_execution.UnitCall):
        if outcome.local_embedding_tokens is not None:
            return outcome.local_embedding_tokens
        quantity = outcome.actual_quantity
        if call.unit == "tokens" and quantity is not None and quantity.is_finite() and quantity >= 0:
            return ceil(quantity)
        return None
    if call.stream and not outcome.usage_final:
        return None
    usage = outcome.usage or {}
    prompt = usage.get("prompt_tokens")
    completion = usage.get("completion_tokens")
    total = usage.get("total_tokens")
    if prompt is None and completion is None:
        return total if type(total) is int and total >= 0 else None
    if any(type(n) is not int or n < 0 for n in (prompt, completion)):
        return None
    if "total_tokens" in usage and (type(total) is not int or total != prompt + completion):
        return None
    if total == 0 and isinstance(outcome, execution.ChatReplayOutcome):
        return outcome.delivered_tokens
    return prompt + completion


async def reserve(limiter: MinuteLimiter, call: Call) -> Finish:
    """Charge one process-local window immediately."""
    headers = _minute_headers.get() or MinuteHeaders()
    tokens = rate_tokens(call)
    headers.check(limiter.admit(tokens, usage=headers.windows), tokens)
    return keep_estimate


async def shared_reserve(store: SharedMinuteStore, hook: ClientHook | None, client: str, call: Call) -> Finish:
    """Commit a shared charge only after the budget hook accepts the call.

    A failed or cancelled commit can release the budget hold because the
    caller cannot dispatch until this function returns.
    """
    budget_finish = None
    headers = _minute_headers.get() or MinuteHeaders()
    tokens = rate_tokens(call)
    try:
        async with store.reserve(
            client, call.model, tokens, pending=hook is not None, usage=headers.windows
        ) as (decision, key):
            headers.check(decision, tokens)
            if key is None and (not headers.windows or any(
                w.rpm is not None or w.tpm is not None for w in headers.windows
            )):
                raise GatewayError(503, "Gateway rate limit unavailable")
            if hook is not None:
                budget_finish = await hook(client, call)
    except BaseException:
        if budget_finish is not None:
            interrupted = (
                execution.Outcome("interrupted", None, None, unsent=True)
                if isinstance(call, execution.Call)
                else unit_execution.UnitOutcome("interrupted", None, unsent=True)
            )
            with anyio.CancelScope(shield=True):
                await budget_finish(interrupted)
        raise

    async def finish(outcome):
        try:
            actual = actual_tokens(call, outcome)
            if actual is not None and key is not None:
                await store.settle(key, actual)
        except GatewayError:
            # The provider has answered. Keep the estimate for its minute, not the reply from the client.
            logger.warning("Cannot correct a token charge. Its estimate counts until the minute ends")
        finally:
            if budget_finish is not None:
                await budget_finish(outcome)

    # Azure Responses refuses to send unless the callback type proves exact pricing.
    return PricedTextFinish(finish) if isinstance(budget_finish, PricedTextFinish) else finish


@dataclass(slots=True)
class ClientMinutes:
    """The client, team and per-alias windows applied to authenticated callers.

    clients is None when only team windows are configured. An empty mapping
    instead denies every client.
    """

    clients: dict[str, MinuteLimiter] | None
    client_models: dict[tuple[str, str], MinuteLimiter]
    teams: dict[str, MinuteLimiter]
    team_models: dict[tuple[str, str], MinuteLimiter]
    membership: Mapping[str, str]
    store: SharedMinuteStore | None = None

    @classmethod
    def configure(
        cls,
        *,
        clients: Mapping[str, MinuteLimiter] | None,
        client_models: Mapping[tuple[str, str], MinuteLimiter] | None,
        teams: Mapping[str, MinuteLimiter] | None,
        team_models: Mapping[tuple[str, str], MinuteLimiter] | None,
        membership: Mapping[str, str],
    ) -> "ClientMinutes":
        """Copy and validate the windows. Limiters must not be shared between them."""
        team_windows = dict(teams or {})
        if teams is not None:
            if not team_windows or any(not isinstance(k, str) or not k.strip() for k in team_windows):
                raise ValueError("Expected nonempty team limits")
            if not membership or not set(membership.values()) <= team_windows.keys():
                raise ValueError("Missing team rate limit")
        minutes = cls(
            None if clients is None else dict(clients), dict(client_models or {}),
            team_windows, dict(team_models or {}), membership,
        )
        validate_model_scopes(minutes.client_models, minutes.clients or {}, "client")
        validate_model_scopes(minutes.team_models, minutes.teams, "team")
        windows = [
            *(minutes.clients or {}).values(), *minutes.client_models.values(),
            *minutes.teams.values(), *minutes.team_models.values(),
        ]
        if any(not isinstance(limit, MinuteLimiter) for limit in windows):
            raise ValueError("Expected a MinuteLimiter for each client")
        if len({id(limit) for limit in windows}) != len(windows):
            raise ValueError("Expected distinct client limiters")
        return minutes

    def require_known_aliases(self, aliases: Collection[str]) -> None:
        for name, scopes in (
            ("client_model_limits", self.client_models), ("team_model_limits", self.team_models),
        ):
            if any(alias not in aliases for _, alias in scopes):
                raise ValueError(f"Unknown model alias in {name}")

    def connect(self, factory: Callable[..., SharedMinuteStore]) -> None:
        """Replace the process-local windows with a store shared by every worker.

        Separate from configure because opening a store can create files. Call
        it only once the rest of the gateway configuration has been accepted.
        """
        options = {}
        if self.teams:
            options.update(teams=self.teams, membership=self.membership)
        if self.team_models:
            options["team_model_limits"] = self.team_models
        store = factory(self.clients or {}, self.client_models, **options)
        if not callable(getattr(store, "reserve", None)) or not callable(getattr(store, "settle", None)):
            raise ValueError("Expected a shared minute store with reserve and settle")
        self.store = store

    async def reserve(self, hook: ClientHook | None, client_id: str, call: Call) -> Finish:
        """Admit the call to every applicable window, then to the optional budget hook."""
        team_id = self.membership[client_id] if self.teams else None
        team_limit = self.teams[team_id] if self.teams else None
        if self.clients is None:
            limiter, team_limit = team_limit, None
        else:
            limiter = self.clients.get(client_id)
        if limiter is None:
            raise GatewayError(403, "Gateway rate limit unavailable")
        if self.store is not None:
            return await shared_reserve(self.store, hook, client_id, call)
        model_limit = self.client_models.get((client_id, call.model)) if self.client_models else None
        team_model_limit = self.team_models.get((team_id, call.model)) if self.team_models else None
        if model_limit is None and team_limit is None and team_model_limit is None and hook is None:
            return await reserve(limiter, call)
        tokens = rate_tokens(call)
        extra = [window for window in (model_limit, team_limit, team_model_limit) if window is not None]
        headers = _minute_headers.get() or MinuteHeaders()
        reservation = (
            limiter.provisional_group(tokens, *extra, usage=headers.windows)
            if extra else limiter.provisional_admission(tokens, usage=headers.windows)
        )
        with reservation as decision:
            headers.check(decision, tokens)
            return keep_estimate if hook is None else await hook(client_id, call)
