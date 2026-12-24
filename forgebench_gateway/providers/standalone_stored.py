"""Opt-in foreground response storage for a managed, single-host gateway."""

import asyncio
import os
import re
from collections.abc import Awaitable, Callable, Mapping
from contextlib import suppress
from dataclasses import dataclass, field, replace
from decimal import Decimal
from functools import partial
from uuid import uuid4

import anyio
from starlette.responses import JSONResponse

from ..gateway_core import budget_evidence
from . import resource_request
from ..gateway_core.budget import BudgetExceeded, Hold
from ..gateway_core.budget_policy import _ClientBudgets
from ..gateway_core.client_keys import ClientAccess
from ..gateway_core.errors import GatewayError
from ..gateway_core.resource_ledger import ResourceAuthority
from ..gateway_core.response_store import Record, ResponseStore, Unavailable, fingerprint
from ..gateway_core.sqlite_client_keys import SQLiteClientKeys
from ..gateway_core.text_pricing import OpenAIResponsesRates
from . import openai_response_contract, standalone_stored_request, stored_functions, stored_history
from . import stored_responses as provider
from .unit_execution import UnitCall, UnitOutcome

CREATE = "/v1/responses"
RESOURCE = resource_request.RESPONSE_RESOURCE
_HEADERS = {"Cache-Control": "no-store", "x-should-retry": "false"}


def failure(status=400):
    reason = {
        400: "stored_response_unsupported", 403: "permission_denied", 404: "response_not_found",
        409: "stored_response_retry_refused", 429: "rate_limit_exceeded",
    }.get(status, "stored_response_unavailable")
    return JSONResponse({"error": {"code": reason, "message": "Stored response unavailable."}},
                        status_code=status, headers=_HEADERS)


@dataclass(frozen=True, slots=True)
class Route:
    alias: str
    target: object
    rate: OpenAIResponsesRates
    policy: provider.StoredPolicy = field(repr=False)

    @property
    def binding(self):
        return fingerprint("openai", self.alias, self.target.model, self.target.key)


class ManagedResponses:
    """Policy-created capability bound to the same hooks, key registry and ledger as ordinary calls."""

    def __init__(self, entries, *, path, ledger_id, clients, teams, membership, prices, registry, admit, team_grants,
                 environ: Mapping[str, str] | None = None):
        if not isinstance(entries, dict) or not entries or not isinstance(registry, SQLiteClientKeys):
            raise ValueError("Expected managed stored response aliases")
        self._entries = {}
        for alias, item in entries.items():
            if (not isinstance(alias, str) or not alias.strip() or not isinstance(item, dict)
                    or item.keys() - {"cached_input_per_token", "snapshots", "retain_encrypted_text"}
                    or type(item.get("cached_input_per_token")) is not int or item["cached_input_per_token"] < 0):
                raise ValueError("Expected stored response alias and cached_input_per_token")
            retain = item.get("retain_encrypted_text", False)
            if type(retain) is not bool:
                raise ValueError("Expected a boolean for retain_encrypted_text")
            snapshots = item.get("snapshots", [])
            if (not isinstance(snapshots, list) or not all(isinstance(s, str) for s in snapshots)
                    or len(set(snapshots)) != len(snapshots)):
                raise ValueError("Invalid stored model snapshots")
            self._entries[alias] = (item["cached_input_per_token"], tuple(snapshots), retain)
        if environ is None:
            environ = os.environ
        key = environ.get("FORGEBENCH_STORED_RESPONSES_KEY", "")
        if not re.fullmatch(r"[A-Za-z0-9_-]{43}=", key):
            raise ValueError("Set a private Fernet key in FORGEBENCH_STORED_RESPONSES_KEY")
        try:
            self.store = ResponseStore(path, ledger_id, key)
        except ImportError:
            raise ValueError("Install requirements-stored.txt to use stored Responses") from None
        self.authority = ResourceAuthority(registry, admit, membership, team_grants, key)
        self._budgets = _ClientBudgets(path, clients, teams, membership, ledger_id)
        self._prices = dict(prices)

    @property
    def credential_digest(self) -> bytes:
        """Reserve this credential across all managed and ordinary gateway routes."""
        return self.authority.credential_digest

    def bind(self, targets, pools, registry, admit, membership, allowed, window, *, provider_keys):
        self.authority.bind(registry, admit, membership, provider_keys)
        routes = {}
        for alias, (cached, snapshots, retain) in self._entries.items():
            target = targets.get(alias)
            if (target is None or alias in pools or target.family != "openai" or target.destination or target.replicas
                    or "openai-" + target.model not in openai_response_contract.SUPPORTED_MODELS):
                raise ValueError("Stored response aliases require an exact, single OpenAI target")
            if retain and target.model not in stored_history._MODELS:
                raise ValueError("Encrypted text continuation requires a supported text model")
            price = self._prices.get(("openai", target.model))
            if price is None or not price.input_per_token or not price.output_per_token:
                raise ValueError("Stored responses require positive OpenAI text rates")
            for snapshot in snapshots:
                if (not re.fullmatch(re.escape(target.model) + r"-[0-9]{4}-[0-9]{2}-[0-9]{2}", snapshot)
                        or self._prices.get(("openai", snapshot)) != price):
                    raise ValueError("Stored response snapshots require matching text prices")
            rate = OpenAIResponsesRates(price.input_per_token, cached, price.output_per_token)
            # A declared snapshot inherits this route's explicit cached rate.
            accepted = frozenset("openai-" + name for name in snapshots)
            policy = provider.StoredPolicy(
                snapshot_prices_match=lambda _, echo, ids=accepted: echo in ids, capture_history=retain,
            )
            routes[alias] = Route(alias, target, rate, policy)
        return _Serving(self, routes, allowed, window)


@dataclass(frozen=True, slots=True)
class ContinuationChecks:
    """Internal only. The application must supply both team operation grants and live policy."""
    allowed: Callable[[ClientAccess, str, str], bool]
    review: Callable[[ClientAccess, list[dict]], Awaitable[bool]]

    def granted(self, access, alias):
        return alias in access.models and all(
            (access.operations is None or path in access.operations) and self.allowed(access, alias, path) is True
            for path in (CREATE, RESOURCE)
        )


def _safe_text(request, route: Route, text: str) -> bool:
    # Refuse any replay that would need redaction. Also cover unpatterned
    # gateway and provider keys and the ledger key format without retaining it.
    bearer = request.headers["authorization"][7:]
    return (stored_functions.mask(text, (route.target.key, bearer)) == text
            and re.search(r"[A-Za-z0-9_-]{43}=", text) is None)


def _safe_output(request, route: Route, result: provider.StoredResult) -> bool:
    text = "".join(item["content"][0]["text"] for item in result.json_body["output"]
                   if item["type"] == "message")
    return _safe_text(request, route, text)


class _Serving:
    def __init__(self, config, routes, allowed, window):
        self.config = config
        self.routes = routes
        self.allowed = allowed
        self.window = window
        self.store = config.store

    def checks(self, request, alias, allowed) -> ContinuationChecks | None:
        route = self.routes.get(alias)
        if route is None or not route.policy.capture_history:
            return None

        async def review(_access, messages):
            # Includes both sets of instructions, the prior user/assistant
            # pair, the follow-up and, after dispatch, the public answer.
            return all(_safe_text(request, route, message["content"]) for message in messages)

        return ContinuationChecks(allowed, review)

    async def _owner(self, request, access):
        return await self.config.authority.owner(request.state.credential_digest, access)

    def _route(self, access, alias):
        route = self.routes.get(alias)
        if not route or not self.allowed(access, alias):
            raise Unavailable
        return route

    async def _reserve(self, access, route, tokens, hook=None):
        call = UnitCall(CREATE, route.alias, "openai", route.target.model, "tokens", Decimal(tokens))
        if self.window is not None:
            return await self.window(hook, access.client_id, call)
        if hook is not None:
            return await hook(access.client_id, call)

    async def _read(self, request, access, handle, *, owner=None):
        if owner is None:
            owner = await self._owner(request, access)
        found = await self.store.lookup(handle, owner)
        route = self._route(access, found.alias)
        # Lookup runs on a worker. Check the active generation *after* it
        # returns, with no further await before handing the record back.
        if route.binding != found.pending.binding or await self._owner(request, access) != owner:
            raise Unavailable
        return found, route

    async def access(self, request, access, handle):
        try:
            standalone_stored_request.validate_headers(request, create=False)
            if await request.body():
                raise ValueError
        except ValueError:
            return failure()
        try:
            found, route = await self._read(request, access, handle)
            finish = await self._reserve(access, route, 0)
            if finish:
                await finish(UnitOutcome("complete", 200, Decimal(0)))
            # Admission can yield. Recheck authorization before either action.
            owner = found.pending.owner
            if (await self._read(request, access, handle, owner=owner))[0] != found:
                raise Unavailable
            target = route.target
            args = dict(model=target.model, key=target.key, timeout=target.timeout, local_id=handle)
            if request.method == "DELETE":
                await self.store.revoke(found)
                result = await provider.delete(found.upstream_id, **args)
                if await self._owner(request, access) != owner:
                    raise Unavailable
                return JSONResponse(result.json_body, headers=_HEADERS)
            result = await provider.retrieve(
                found.upstream_id, projection_digest=found.projection, policy=route.policy, **args,
            )
            if route.policy.capture_history and not _safe_output(request, route, result):
                raise Unavailable
            if (await self._read(request, access, handle, owner=owner))[0] != found:
                raise Unavailable
            return JSONResponse({**result.json_body, "model": found.alias}, headers=_HEADERS)
        except Unavailable:
            return failure(404)
        except provider.StoredError as exc:
            if exc.provider_status == 404:
                if request.method == "GET":
                    try:
                        await self.store.revoke(found)
                    except Unavailable:
                        pass
                return failure(404)
            return failure(502)
        except GatewayError:
            raise
        except Exception:
            return failure(503)

    async def _parent(self, request, access, body, checks, response=None):
        try:
            handle = stored_history.parent_handle(body)
            route = self._route(access, body["model"])
            if route.policy.capture_history is not True or not checks.granted(access, route.alias):
                raise Unavailable
            record, current = await self._read(request, access, handle)
            if current != route or record.projection is not None:
                raise Unavailable
            replay = stored_history.expand(body, handle=record.pending.handle, alias=record.alias,
                                           model=route.target.model, history=record.history)
            if await checks.review(access, replay.policy_messages(response)) is not True:
                raise Unavailable
            if (await self._read(request, access, handle) != (record, route)
                    or not checks.granted(access, route.alias)):
                raise Unavailable
            return record, route, replay
        except Exception:
            raise Unavailable from None

    async def create(self, request, access, body, *, continuation: ContinuationChecks | None = None):
        parent = None
        child = continuation is not None and "previous_response_id" in body
        try:
            standalone_stored_request.validate_headers(request, create=True)
            if not child:
                route = self._route(access, body["model"])
                wire, prompt = standalone_stored_request.prepare(body, route.target)
                if route.policy.capture_history:
                    for message in standalone_stored_request._messages(wire):
                        content = message["content"]
                        text = content if isinstance(content, str) else "".join(part["text"] for part in content)
                        if not _safe_text(request, route, text):
                            raise ValueError
            else:
                parent = await self._parent(request, access, body, continuation)
                source, route, replay = parent
                wire, prompt = standalone_stored_request.prepare(replay.body(), route.target)
                prompt = max(prompt, replay.prompt_ceiling())
        except (TypeError, ValueError):
            return failure(409 if request.headers.get("x-stainless-retry-count", "0") != "0" else 400)
        except Unavailable:
            return failure(404 if child else 400)
        try:
            policy = route.policy
            if parent:
                policy = policy.for_child()
            elif policy.capture_history and (continuation is None or not continuation.granted(access, route.alias)):
                # A create-only client can still store a reference, never a transcript.
                policy = replace(policy, capture_history=False)
            owner = await self._owner(request, access)
            if parent and owner != source.pending.owner:
                raise Unavailable
            group = self.config._budgets.get(access.client_id)
            if group is None:
                return failure(403)
            maximum = wire["max_output_tokens"]
            hold = Hold(uuid4().hex, route.rate.cost(prompt, maximum))
            pending = self.store.pending(hold, owner, route.binding)
            abort = partial(self.store.abort, op=pending)

            async def admit(client, call):
                budget_evidence.bind(hold.attempt, call)
                fresh = await group.reserve_operation(hold, create=partial(self.store.create, op=pending), abort=abort)
                if not fresh:
                    raise Unavailable

                async def interrupted(outcome):
                    # A shared rate reservation may fail after spend admission.
                    if outcome.state == "interrupted":
                        await group.settle_operation(hold, 0, finish=abort)
                return interrupted

            finish = await self._reserve(access, route, prompt + maximum, admit)
            try:
                await self.store.claim(pending)
                if await self._owner(request, access) != owner:
                    raise Unavailable
                if parent and await self._parent(request, access, body, continuation) != parent:
                    raise Unavailable
            except BaseException:
                with anyio.CancelScope(shield=True):
                    await group.settle_operation(hold, 0, finish=abort)
                raise

            target = route.target
            try:
                result = await provider.create(wire, model=target.model, key=target.key,
                                               timeout=target.timeout,
                                               policy=policy)
            except provider.StoredError as exc:
                # A failed or cancelled transport can leave an upstream object.
                # Preserve the hold until the operator has evidence of the cost.
                if exc.definitely_unsent:
                    await group.settle_operation(hold, 0, finish=abort)
                elif exc.usage:
                    await self._settle(group, hold, route, exc.usage, abort, finish)
                else:
                    await group.settle(hold, None)
                return failure(502)
            except asyncio.CancelledError:
                with anyio.CancelScope(shield=True):
                    await group.settle(hold, None)
                raise

            if parent or route.policy.capture_history:
                try:
                    if not parent and not _safe_output(request, route, result):
                        raise Unavailable
                    if result.history is not None and (
                        not policy.capture_history or continuation is None
                        or await self._owner(request, access) != owner or not continuation.granted(access, route.alias)
                    ):
                        raise Unavailable
                    if parent and (
                        result.upstream_id == source.upstream_id
                        or await self._parent(request, access, body, continuation, result.json_body) != parent
                    ):
                        raise Unavailable
                except BaseException:
                    # Even a cancelled final authorization must settle known usage.
                    await self._settle(group, hold, route, result.usage, abort, finish)
                    raise
            record = Record(pending, route.alias, result.upstream_id, result.projection_digest, result.history)
            try:
                activate = partial(self.store.activate, record=record)
                await self._settle(group, hold, route, result.usage, activate, finish)
                if (await self._read(request, access, pending.handle, owner=owner))[0] != record:
                    raise Unavailable
                if parent and await self._parent(request, access, body, continuation, result.json_body) != parent:
                    raise Unavailable
                return JSONResponse({**result.public_body(pending.handle), "model": route.alias}, headers=_HEADERS)
            except BaseException:
                # Settlement may already have activated the row. Disarm only the
                # unpublished local handle, without refunding or retrying the POST.
                with anyio.CancelScope(shield=True), suppress(Unavailable):
                    await self.store.revoke(record)
                raise
        except BudgetExceeded:
            return failure(429)
        except Unavailable:
            return failure(404 if child else 403)
        except GatewayError:
            raise
        except Exception:
            return failure(503)

    @staticmethod
    async def _settle(group, hold, route, usage, transition, finish):
        prompt, output = usage["prompt_tokens"], usage["completion_tokens"]
        evidence = {"cached_tokens": usage["cache_read_input_tokens"],
                    "reasoning_tokens": usage["completion_tokens_details"]["reasoning_tokens"]}
        charge = route.rate.settle(evidence, prompt, output)
        if charge is None:
            raise ValueError("Unknown stored response charge")

        async def commit():
            if not await group.settle_operation(hold, charge, finish=transition):
                raise Unavailable
            await finish(UnitOutcome("complete", 200, Decimal(prompt + output)))

        # Once usage is known, finish the local transaction even on disconnect.
        with anyio.CancelScope(shield=True):
            worker = asyncio.create_task(commit())
            try:
                await asyncio.shield(worker)
            except asyncio.CancelledError:
                await asyncio.shield(worker)
                raise
