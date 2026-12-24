"""Decide which budget hooks and minute windows admit each standalone request.

An app has either shared hooks or per-client hooks, never both. Minute limits
wrap or replace them here, so callers see one token hook and one unit hook.
"""

from collections.abc import Awaitable, Callable, Mapping
from contextlib import AbstractContextManager, nullcontext
from dataclasses import dataclass
from functools import partial

import anyio
from fastapi import HTTPException

from .gateway_core import budget_evidence
from .gateway_core.client_keys import ClientAccess
from .gateway_core.rate_limit import MinuteLimiter
from .providers import execution, unit_execution
from .standalone_minute_limits import Call, ClientMinutes, reserve


def _client_id(access: ClientAccess | None) -> str:
    if access is None:
        raise HTTPException(401, "Invalid gateway token")
    return access.client_id


@dataclass(slots=True, repr=False)
class RequestAdmission:
    """The admission rules of one app.

    With no hooks, requests are unmetered. With one, operations that need the
    other are refused.
    """

    token_hook: Callable[..., Awaitable[execution.Finish]] | None
    unit_hook: Callable[..., Awaitable[unit_execution.UnitFinish]] | None
    per_client: bool  # Hooks take the authenticated client ID before the call.
    has_operator_token_hook: bool  # Minute limits alone can never price a call.
    # Only per-client hooks can bind a provider receipt to a budget.
    evidence_context: Callable[[], AbstractContextManager[budget_evidence.Capture | None]]
    client_minutes: ClientMinutes | None = None
    app_minutes: MinuteLimiter | None = None

    @classmethod
    def configure(
        cls,
        *,
        admit: execution.Admit | None,
        unit_admit: unit_execution.UnitAdmit | None,
        client_admit: Callable[[str, execution.Call], Awaitable[execution.Finish]] | None,
        client_unit_admit: Callable[[str, unit_execution.UnitCall], Awaitable[unit_execution.UnitFinish]] | None,
        client_limits: Mapping[str, MinuteLimiter] | None,
        client_model_limits: Mapping[tuple[str, str], MinuteLimiter] | None,
        team_limits: Mapping[str, MinuteLimiter] | None,
        team_model_limits: Mapping[tuple[str, str], MinuteLimiter] | None,
        membership: Mapping[str, str],
        compose_client_limits: bool,
        has_client_keys: bool,
    ) -> "RequestAdmission":
        has_client_hooks = client_admit is not None or client_unit_admit is not None
        has_limits = client_limits is not None or team_limits is not None
        if client_model_limits is not None and client_limits is None:
            raise ValueError("Model limits require aggregate client limits")
        if team_model_limits is not None and team_limits is None:
            raise ValueError("Team model limits require aggregate team limits")
        if compose_client_limits and (not has_limits or not has_client_hooks):
            raise ValueError("Composition requires client limits and client admission hooks")
        token_hook, unit_hook, minutes = client_admit, client_unit_admit, None
        if has_limits:
            if has_client_hooks and not compose_client_limits:
                raise ValueError("Client limits conflict with custom admission hooks")
            minutes = ClientMinutes.configure(
                clients=client_limits, client_models=client_model_limits,
                teams=team_limits, team_models=team_model_limits, membership=membership,
            )
            if not has_client_hooks or client_admit is not None:
                token_hook = partial(minutes.reserve, client_admit)
            if not has_client_hooks or client_unit_admit is not None:
                unit_hook = partial(minutes.reserve, client_unit_admit)
        per_client = has_client_hooks or has_limits
        if per_client and not has_client_keys:
            raise ValueError("Client admission requires client keys")
        if per_client and (admit is not None or unit_admit is not None):
            raise ValueError("Cannot mix shared and client admission hooks")
        return cls(
            token_hook=token_hook if per_client else admit,
            unit_hook=unit_hook if per_client else unit_admit,
            per_client=per_client,
            has_operator_token_hook=client_admit is not None or admit is not None,
            evidence_context=budget_evidence.capture if has_client_hooks else nullcontext,
            client_minutes=minutes,
        )

    @property
    def has_hooks(self) -> bool:
        return self.token_hook is not None or self.unit_hook is not None

    @property
    def units_only(self) -> bool:
        return self.token_hook is None and self.unit_hook is not None

    @property
    def has_minutes(self) -> bool:
        return self.client_minutes is not None or self.app_minutes is not None

    def limit_app(self, limiter: MinuteLimiter) -> None:
        """Charge every request to one window. Only valid without other hooks."""
        if self.has_hooks:
            raise ValueError("Gateway rate limits conflict with custom admission hooks")
        self.app_minutes = limiter
        self.token_hook = self.unit_hook = partial(reserve, limiter)

    def hooks(
        self, access: ClientAccess | None,
    ) -> tuple[execution.Admit | None, unit_execution.UnitAdmit | None]:
        if not self.per_client:
            return self.token_hook, self.unit_hook
        client_id = _client_id(access)
        return (
            None if self.token_hook is None else partial(self.token_hook, client_id),
            None if self.unit_hook is None else partial(self.unit_hook, client_id),
        )

    async def charge_local(self, access: ClientAccess | None, call: Call) -> None:
        """Spend minute limits, but no budget, on a call answered without a provider send."""
        if self.client_minutes is not None:
            finish = await self.client_minutes.reserve(None, _client_id(access), call)
            with anyio.CancelScope(shield=True):
                await finish(execution.Outcome("complete", None, 200))
        elif self.app_minutes is not None:
            await reserve(self.app_minutes, call)
