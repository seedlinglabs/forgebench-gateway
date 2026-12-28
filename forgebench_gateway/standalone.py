"""Build a self-contained ASGI gateway or run it as a local HTTP service.

Only configured model aliases are reachable. The application owns its
authentication, policy state and provider connection pools.
"""

from __future__ import annotations

import os
from asyncio import get_running_loop
from collections.abc import Awaitable, Callable, Mapping
from contextlib import asynccontextmanager, nullcontext
from functools import partial
from hashlib import sha256
from pathlib import Path
from time import time

from fastapi import FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse, Response

from .gateway_core import chat_cache as chat_reuse, settlement
from .gateway_core.tokens import TEXT_COUNTER_BACKEND
from .gateway_core.access_policy import AccessPolicy, team_grants
from .gateway_core.budget import BudgetSnapshot, capture_settlement
from .gateway_core.client_keys import ClientAccess, ClientKeys, LeasedClientKeys
from .gateway_core.deployment_pool import DeploymentPool
from .gateway_core.deployment_state import requires_single_deployment
from .gateway_core.embedding_cache import EmbeddingCache
from .gateway_core.errors import GatewayError
from .gateway_core.idempotency import LocalIdempotencyStore
from .gateway_core.rate_limit import MinuteLimiter, SharedMinuteStore
from .gateway_core.results import (
    PATH_MESSAGES,
    PATH_RESPONSES_COMPACT,
    PATH_RESPONSES_INPUT_TOKENS,
)
from .gateway_core.sqlite_idempotency import SQLiteIdempotencyStore
from .gateway_core.sqlite_rate_limit import SQLiteMinutes
from .gateway_core.cost_estimate import QuoteRates
from .gateway_core.valkey_idempotency import ValkeyIdempotencyStore
from .gateway_core.valkey_slots import ValkeySlots
from .providers import (
    audio_upload,
    execution,
    image_upload,
    native,
    responses,
    transport,
    unit_execution,
)
from .providers.deployment_config import DeploymentConfig
from .providers.gemini import routes as gemini
from .providers.gemini.replay import portable_history
from .providers.prepared_request import RequestEngine
from .providers.request_json import request_decoder, strict_json
from .providers.resource_request import (
    require_first_send,
    response_resource_routes,
    validate_input_tokens_headers,
)
from . import standalone_discovery as discovery
from .body_memory import ROOM, BodyMemory, check_depth, hold_values
from .standalone_admission import RequestAdmission
from .standalone_attempt import AttemptPolicy, timed_chunks as _timed_chunks  # noqa: F401
from .standalone_auth import ClientKeyAuth, SharedTokenAuth
from .standalone_chat_policy import ChatPolicy, translate_messages, translated_fingerprint
from .standalone_concurrency import ConcurrencyLimits
from .standalone_config import (
    ConfigurationError,
    Route,
    destinations as _destinations,
    load_routes,
    positive_integer,
    positive_seconds,
)
from .standalone_deployments import DeploymentGroups
from .standalone_dispatch import ProviderDispatch
from .standalone_estimates import LocalEstimates
from .standalone_http import RawRoute, StandaloneApp, UnversionedRoutes as _UnversionedRoutes, record_granted_alias
from .standalone_minute_limits import MinuteLimitExceeded as _MinuteLimitExceeded, MinuteRoute
from .standalone_minute_limits import (  # noqa: F401
    actual_tokens as _actual_tokens, keep_estimate, shared_reserve as _shared_reserve,
)
from .standalone_replay import replay_or_send
from .standalone_request_checks import refuse_operator_fields, require_supported
from .standalone_response import (
    COST_PATHS,
    ProviderStreamResponse,
    error_response,
    response_cost as _response_cost,
)


_SELF_USAGE_PATH = "/v1/usage/self"


# These are read by shared provider code outside application construction.
_PROCESS_SETTINGS = (
    "FORGEBENCH_GATEWAY_JSON_DECODER",
    "FORGEBENCH_GATEWAY_TEXT_COUNTER", "GATEWAY_RESPONSE_CONTRACT",
    "VOICE_MAX_UPLOAD_BYTES", "VOICE_MAX_AUDIO_SECONDS",
    "HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "NO_PROXY",
    "http_proxy", "https_proxy", "all_proxy", "no_proxy",
    "SSL_CERT_DIR", "SSL_CERT_FILE",
)


def _settings(environ: Mapping[str, str] | None) -> dict[str, str]:
    if environ is None:
        return dict(os.environ)
    if not isinstance(environ, Mapping):
        raise ConfigurationError("Expected a mapping of gateway settings")
    values = dict(environ)
    if not all(isinstance(k, str) and isinstance(v, str) for k, v in values.items()):
        raise ConfigurationError("Gateway setting names and values must be strings")
    for name in _PROCESS_SETTINGS:
        if name in values and values[name] != os.environ.get(name):
            raise ConfigurationError(f"Set {name} on the process before importing the gateway")
    name = "FORGEBENCH_GATEWAY_TEXT_COUNTER"
    if name in values and values[name] != TEXT_COUNTER_BACKEND:
        raise ConfigurationError(f"Set {name} on the process before importing the gateway")
    return values


def _configuration(
    *, single_token: bool = True, environ: Mapping[str, str] | None = None,
) -> tuple[bytes, dict[str, Route]]:
    return load_routes(os.environ if environ is None else environ, single_token=single_token)


@asynccontextmanager
async def _lifespan(app: FastAPI):
    pools = app.state.provider_pools
    client = app.state.owned_valkey_client
    loop = get_running_loop()
    probe_status = app.state.probe_status
    started = False
    try:
        async with client if client is not None else nullcontext(), pools.lifespan():
            batches = getattr(app.state, "managed_batches", None)
            async with settlement.app_lifetime(), batches.lifespan(pools) if batches is not None else nullcontext():
                probe_status[loop] = "healthy"
                started = True
                try:
                    yield
                finally:
                    probe_status[loop] = "shutting_down"
    finally:
        if started:
            probe_status.pop(loop)


class _ProviderScope:
    """Select this app's provider pools for the complete ASGI response."""

    passes_send_through = True

    def __init__(self, app, pools: transport.ClientPools):
        self.app = app
        self.pools = pools

    async def __call__(self, scope, receive, send):
        if scope["type"] != "http":
            return await self.app(scope, receive, send)
        with self.pools.bind():
            return await self.app(scope, receive, send)


def create_app(
    *,
    environ: Mapping[str, str] | None = None,
    client_keys: ClientKeys | None = None,
    mock_provider: transport.MockProvider | None = None,
    _owned_valkey_client=None,
    stored_responses=None,
    managed_batches=None,
    embedding_cache: EmbeddingCache | None = None,
    chat_cache: chat_reuse.ChatCache | None = None,
    idempotency_store: LocalIdempotencyStore | SQLiteIdempotencyStore | ValkeyIdempotencyStore | None = None,
    client_limits: Mapping[str, MinuteLimiter] | None = None,
    client_model_limits: Mapping[tuple[str, str], MinuteLimiter] | None = None,
    client_limits_db: str | Path | None = None,
    client_limits_store_factory: Callable[..., SharedMinuteStore] | None = None,
    team_limits: Mapping[str, MinuteLimiter] | None = None,
    team_model_limits: Mapping[tuple[str, str], MinuteLimiter] | None = None,
    client_concurrency: Mapping[str, int] | None = None,
    client_concurrency_dir: str | Path | None = None,
    concurrency_store: ValkeySlots | None = None,
    client_teams: Mapping[str, str] | None = None,
    team_concurrency: Mapping[str, int] | None = None,
    team_models: Mapping[str, frozenset[str]] | None = None,
    tool_allowlists: Mapping[str, list[str]] | None = None,
    messages_via_chat: list[str] | None = None,
    checked_chat_streams: list[str] | None = None,
    checked_messages: list[str] | None = None,
    team_deployment_tags: Mapping[str, Mapping[str, str]] | None = None,
    team_operations: Mapping[str, frozenset[str]] | None = None,
    self_key_info: bool = False,
    cost_estimate_rates: Mapping[tuple[str, str], QuoteRates] | None = None,
    _cost_estimate_clients: frozenset[str] | None = None,
    _response_cost_units_per_usd: int | None = None,
    _web_search_limits: Mapping[tuple[str, str], int] | None = None,
    _key_info_team_members: frozenset[str] | None = None,
    self_usage: Callable[[str], Awaitable[dict[str, BudgetSnapshot] | None]] | None = None,
    compose_client_limits: bool = False,
    admit: execution.Admit | None = None,
    unit_admit: unit_execution.UnitAdmit | None = None,
    client_admit: Callable[[str, execution.Call], Awaitable[execution.Finish]] | None = None,
    client_unit_admit: Callable[
        [str, unit_execution.UnitCall], Awaitable[unit_execution.UnitFinish]
    ] | None = None,
) -> FastAPI:
    """Client hooks receive only the authenticated registry ID and the normal call.

    Pass environ to supply this application's settings. Omitted credentials
    stay unset. The HTTP transport defaults to httpx. Proxies, TLS trust,
    JSON decoding, text counting, response contracts and voice limits
    remain process-wide.
    For a policy file use from_environment(environ=...) to load its grants.

    For offline inference, mock_provider answers pooled HTTP requests inside
    this app's lifespan. It does not intercept separate storage clients.

    Pass a fresh LocalIdempotencyStore() to enable Idempotency-Key for
    Chat, Messages and Responses. Use one process and event loop. Claims and
    cached responses are lost on restart. Keys are scoped to the authenticated
    client ID, or to the single configured token when no registry is used.
    For multiple workers on one host pass SQLiteIdempotencyStore(path) with
    a dedicated private database. Responses persist in plaintext. Active
    claims survive crashes and require offline reconciliation before reuse.
    Across hosts, inject ValkeyIdempotencyStore(client, namespace) using a
    durable primary without eviction. All replicas must share the namespace
    and capacity settings. This store only retains markers unless you opt
    into plaintext response caching with a positive max_replay_bytes.
    Settled markers last 24 hours. Opened streams complete without replay
    on close, including disconnects. Successful buffered replies up to 256 KiB can replay for an
    hour within the byte budget. Uncertain sends block repeats for 24 hours.

    To expire a virtual key, return ClientAccess(..., expires_at=1893456000)
    from its registry (2030-01-01 00:00 UTC). Omit expires_at for no expiry.
    Every request authenticated at or after that Unix second receives the
    same 401 as a revoked key. With LeasedClientKeys the gateway checks
    again after reading an inference request body. Already admitted calls
    can finish. Expiry leaves other keys for the same client ID unchanged.

    Use scoped_budget_admit for per-client accounting. As with shared hooks,
    configuring only one hook disables operations requiring the other.
    The optional self_usage reader receives the authenticated client ID and
    returns personal budget snapshots by period, or None to deny access.
    Set self_key_info=True with client keys to enable caller-only grant
    discovery at /v1/key/info, subject to key and team operation grants.

    For process-local RPM/TPM, supply one distinct MinuteLimiter per client ID
    in client_limits. Both operation types share its window. The mapping is
    copied at startup and unlisted clients cannot invoke providers.

    Optionally add client_model_limits={("team", "chat"): MinuteLimiter(
    rpm=5, tpm=10000)} alongside client_limits={"team": MinuteLimiter(rpm=30)}.
    Keys are (registry ID, configured public alias). Other aliases use only
    the aggregate. Use a distinct limiter for each entry. Each request must
    fit both rolling windows. TPM uses estimated input plus output for chat,
    rounded-up token units otherwise, and zero for non-token units. A 429
    includes the longer Retry-After when all blocking deadlines are known.
    Provider failures and disconnected streams retain committed charges.

    On 2xx and local minute 429 responses, X-RateLimit-Limit-Requests and
    X-RateLimit-Remaining-Requests report RPM as decimal integers. The
    corresponding -Tokens pair reports TPM. Omit unconfigured dimensions
    and reset headers. Each value is the minimum across applicable windows
    (app-wide or authenticated client, alias and team). Shared capacity
    reflects other members' consumption. Remaining includes pending holds
    and deducts this call's estimate only on admission, floored at zero.
    This is an admission snapshot, including for SSE, before later shared-store
    settlement. Replays, bypasses and other errors carry no minute headers.

    client_concurrency caps simultaneous provider requests per authenticated
    ID in this app, including admission and stream cleanup. Unlisted clients
    are denied. Excess requests fail immediately without spending RPM or budget.

    team_limits adds shared RPM and TPM windows keyed by team ID. Each
    client_teams member must have a configured team. Each admission must
    fit every applicable team, client and model window. team_model_limits
    adds a shared window per (team ID, public alias) under team_limits.

    team_concurrency adds a shared cap per team in client_teams. Membership
    uses the authenticated client ID. Unmapped clients are denied. Team and
    client caps can be used independently or together.

    team_models and team_operations restrict client keys using client_teams.
    Either can be configured independently of team limits. Each team in
    client_teams needs an entry in each configured mapping. Model grants use
    exact public aliases, and operation grants use registered paths including
    /v1/models. Requests must satisfy both the key and team grants. Empty
    sets grant nothing. Unmapped clients receive 403.

    team_deployment_tags maps each team to exact alias-to-tag grants for
    tagged pools. An omitted alias denies that team access to the pool.
    All other grants still apply. Untagged routes need no tag grant.

    To share these caps across workers on one Linux or macOS host, pass
    client_concurrency_dir pointing to the same private local directory
    (0700) in each worker. See gateway_core.file_slots for lifecycle rules.
    For replicas on different hosts, concurrency_store reserves both caps in
    one operation on a shared primary. See gateway_core.valkey_slots for recovery.
    To share minute limits, set client_limits_db to the same absolute path
    in a private local directory on each worker. Use identical client and
    model mappings. Only the configured bounds are used. SQLite replaces
    estimated tokens with reported usage (final evidence required for streams)
    without moving the deadline. Unknown usage retains the estimate. See
    gateway_core.sqlite_rate_limit for crash recovery and policy changes.

    For another shared store, pass client_limits_store_factory in place of
    client_limits_db. It receives the validated client and model limit maps,
    plus teams and membership keyword arguments when team limits are enabled.
    It also receives team_model_limits when those windows are configured.
    The factory uses MinuteLimiter.bounds to configure its SharedMinuteStore.

    Set compose_client_limits=True to gate scoped_budget_admit hooks with
    these limits. Missing hooks remain disabled. Hooks must leave no new
    hold on failure or cancellation. Once a hook returns, the minute charge
    is committed and the executor owns settlement. If the shared commit
    fails after the hook returns, its callback receives an interrupted
    outcome. Reconcile unknown budget holds according to the budget policy.

    Pass ChatCache(ttl_seconds=...) with client keys to reuse eligible direct
    OpenAI text Chat responses within this process. Hits still undergo live
    admission and report zero new provider usage to the settlement hook.
    For ChatCache or EmbeddingCache, set coalesce=True (policy chat_cache.coalesce
    or embedding_cache.coalesce) to let eligible concurrent misses
    wait once for a cache fill, up to five seconds or half the provider
    timeout, whichever is shorter. Waiting counts against that timeout.
    Refresh requests always send independently and supersede older fills.
    """
    environ = _settings(environ)
    if "FORGEBENCH_GATEWAY_POLICY" in environ:
        raise ConfigurationError("Use from_environment to load FORGEBENCH_GATEWAY_POLICY")
    if embedding_cache is not None and (client_keys is None or not isinstance(embedding_cache, EmbeddingCache)):
        raise ValueError("Embedding cache requires a client key registry and an EmbeddingCache")
    if chat_cache is not None and (client_keys is None or not isinstance(chat_cache, chat_reuse.ChatCache)):
        raise ValueError("Chat cache requires a client key registry and a ChatCache")
    if type(self_key_info) is not bool:
        raise ValueError("Expected a boolean for self_key_info")
    if self_key_info and client_keys is None:
        raise ValueError("Key info requires client keys")
    if self_usage is not None and client_keys is None:
        raise ValueError("Self usage requires client keys")
    if concurrency_store is not None and client_concurrency_dir is not None:
        raise ValueError("Choose one shared concurrency store")
    if (client_concurrency_dir is not None or concurrency_store is not None) and not (
        client_concurrency or team_concurrency
    ):
        raise ValueError("Shared concurrency requires client concurrency or team concurrency limits")
    has_team_grants = team_models is not None or team_operations is not None or team_deployment_tags is not None
    if (client_teams is not None) != (
        has_team_grants or team_concurrency is not None or team_limits is not None
    ):
        raise ValueError("Configure client_teams with team limits or team grants")
    if has_team_grants:
        if client_keys is None:
            raise ValueError("Team grants require client keys")
        if not isinstance(client_teams, Mapping):
            raise ValueError("Expected a mapping for client_teams")
    membership = dict(client_teams or {})
    for client_id, team in membership.items():
        if not isinstance(client_id, str) or not client_id.strip():
            raise ValueError("Expected a client identifier")
        if not isinstance(team, str) or not team.strip():
            raise ValueError("Expected a team identifier")
    if (client_concurrency is not None or team_concurrency is not None) and client_keys is None:
        raise ValueError("Concurrency limits require client keys")

    if client_limits_db is not None:
        if client_limits_store_factory is not None:
            raise ValueError("Configure only one shared minute store")
        client_limits_store_factory = partial(SQLiteMinutes, client_limits_db)
    if client_limits_store_factory is not None and not (client_limits or team_limits):
        raise ValueError("Shared minute limits require client limits")
    admission = RequestAdmission.configure(
        admit=admit, unit_admit=unit_admit, client_admit=client_admit, client_unit_admit=client_unit_admit,
        client_limits=client_limits, client_model_limits=client_model_limits,
        team_limits=team_limits, team_model_limits=team_model_limits, membership=membership,
        compose_client_limits=compose_client_limits, has_client_keys=client_keys is not None,
    )
    minutes = admission.client_minutes
    provider_pools = transport.ClientPools(
        transport_name=environ.get("FORGEBENCH_GATEWAY_HTTP_TRANSPORT", "httpx"),
        mock_provider=mock_provider,
    )
    decode = request_decoder(require_encodable=True)
    token, routes = _configuration(single_token=client_keys is None, environ=environ)
    # Discovery, grant checks and model pricing use one logical target.
    # One physical deployment is selected after authorization and replay.
    targets = {alias: _destinations(route)[0] for alias, route in routes.items()}
    chat_policy = ChatPolicy.configure(
        routes, tool_allowlists=tool_allowlists, messages_via_chat=messages_via_chat,
        checked_chat_streams=checked_chat_streams, checked_messages=checked_messages,
    )
    tool_rules = chat_policy.tool_rules
    pools = {
        alias: route.bind_pools(DeploymentPool)
        for alias, route in routes.items() if isinstance(route, DeploymentConfig)
    }
    deployments = DeploymentGroups(pools, team_deployment_tags, membership)
    if minutes is not None:
        minutes.require_known_aliases(targets.keys())
    team_ids = set(membership.values())
    model_grants = team_grants("team_models", team_models, team_ids, targets.keys())
    operations = native.PATHS | gemini.PATHS | {discovery.MODELS_PATH}
    digest_paths = set()
    if embedding_cache is not None:
        digest_paths.add("/v1/embeddings")
    if chat_cache is not None:
        digest_paths.add(execution.CHAT)
    if stored_responses is not None:
        from .providers import standalone_stored

        if not isinstance(stored_responses, standalone_stored.ManagedResponses):
            raise ValueError("Expected managed stored response configuration")
        operations |= {standalone_stored.RESOURCE}
        digest_paths.update((standalone_stored.CREATE, standalone_stored.RESOURCE))
    if managed_batches is not None:
        from .providers import standalone_batches

        if not isinstance(managed_batches, standalone_batches.ManagedBatches):
            raise ValueError("Expected managed batch configuration")
        operations |= set(standalone_batches.ROUTES)
        digest_paths.update(standalone_batches.ROUTES)
    if self_usage is not None:
        operations |= {_SELF_USAGE_PATH}
    if self_key_info:
        operations |= {discovery.KEY_INFO_PATH}
    policy = AccessPolicy(
        membership=membership if client_teams is not None else None,
        models=model_grants,
        operations=team_grants("team_operations", team_operations, team_ids, operations),
        tagged=deployments.tagged,
    )
    all_targets = [t for route in routes.values() for t in _destinations(route)]
    provider_keys = {sha256(t.key.encode()).digest() for t in all_targets}
    # Total attempts, including the initial send. Never accept a client override.
    raw = environ.get("FORGEBENCH_GATEWAY_MAX_ATTEMPTS", "1")
    if raw not in ("1", "2", "3"):
        raise ValueError("FORGEBENCH_GATEWAY_MAX_ATTEMPTS must be 1, 2 or 3")
    attempts = int(raw)
    if any(len(t.replicas) >= attempts for t in targets.values()):
        raise ValueError("MAX_ATTEMPTS must cover all configured replicas")
    idle = positive_seconds(environ, "FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S")
    rpm = positive_integer(environ, "FORGEBENCH_GATEWAY_RPM")
    tpm = positive_integer(environ, "FORGEBENCH_GATEWAY_TPM")
    if rpm is not None or tpm is not None:
        admission.limit_app(MinuteLimiter(rpm=rpm, tpm=tpm))

    unversioned = environ.get("FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES", "0")
    if unversioned not in ("0", "1"):
        raise ValueError("FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES must be 0 or 1")
    correlation = environ.get("FORGEBENCH_GATEWAY_LITELLM_CORRELATION", "0")
    if correlation not in ("0", "1"):
        raise ValueError("FORGEBENCH_GATEWAY_LITELLM_CORRELATION must be 0 or 1")

    concurrency = ConcurrencyLimits(
        clients=client_concurrency, teams=team_concurrency, membership=membership,
        directory=client_concurrency_dir, store=concurrency_store,
    )

    concurrency.bind_policy()
    if client_limits_store_factory is not None:
        try:
            minutes.connect(client_limits_store_factory)
        except GatewayError:
            if client_limits_db is None:
                raise
            raise ConfigurationError(
                "Unable to open client_limits_db. Check file permissions and the saved minute limits."
            ) from None
    app = StandaloneApp(
        litellm_correlation=correlation == "1",
        lifespan=_lifespan, docs_url=None, redoc_url=None, openapi_url=None,
    )
    if unversioned == "1":
        app.add_middleware(_UnversionedRoutes)
    if admission.has_minutes:
        app.router.route_class = MinuteRoute
    # ASGI lifespans and provider pools are local to the app and event loop.
    app.state.probe_status = {}
    app.state.provider_pools = provider_pools
    estimates = LocalEstimates.configure(
        routes, policy, admission, concurrency.acquire,
        rates=cost_estimate_rates, price_clients=_cost_estimate_clients, environ=environ,
    )
    attempt_policy = AttemptPolicy(attempts, idle, admission.evidence_context, clock=time)
    app.state.owned_valkey_client = _owned_valkey_client
    app.add_middleware(_ProviderScope, pools=provider_pools)

    if client_keys is not None:
        identify = ClientKeyAuth(
            client_keys, policy, reserved=provider_keys, digest_paths=digest_paths,
        ).authenticate
    else:
        identify = SharedTokenAuth(token, policy).authenticate
    memory = BodyMemory.configure(environ)

    async def authenticate(request: Request):
        access = await identify(request)
        memory.admit(request, None if access is None else access.client_id, shared=access is None)
        return access

    batch_key = environ.get("FORGEBENCH_BATCH_API_KEY")
    if batch_key is not None:
        if tool_rules:
            raise ValueError("Shared batch resources cannot enforce tool permissions")
        if client_keys is not None:
            raise ValueError("Shared batch resources cannot be used with client keys")
        from .providers import batch_routes

        if admission.has_hooks:
            raise ValueError("Batch settlement is unavailable with admission hooks")
        if (
            not batch_key
            or not batch_key.isascii()
            or not batch_key.isprintable()
            or " " in batch_key
            or batch_key.encode() == token
            or any(batch_key == t.key for t in all_targets)
        ):
            raise ValueError("Use a dedicated FORGEBENCH_BATCH_API_KEY")
        models = {
            alias: t.model for alias, t in targets.items() if t.family == "openai"
        }
        if not models:
            raise ValueError("Configure an OpenAI model for batch requests")
        batch_routes.install(app, authenticate, batch_key, models, environ=environ)

    @app.get("/healthz")
    async def health():
        return {"status": "ok"}

    @app.get("/health/liveliness")
    @app.get("/health/liveness")
    async def health_liveliness(response: Response):
        if app.state.probe_status.get(get_running_loop()) == "shutting_down":
            response.status_code = 503
            return {"status": "shutting_down"}
        return "I'm alive!"

    @app.get("/health/readiness")
    async def health_readiness(response: Response):
        status = app.state.probe_status.get(get_running_loop(), "not_ready")
        if status != "healthy":
            response.status_code = 503
            return {"status": status}
        return {"status": status, "db": "Not connected"}

    discovery.install_list(app, authenticate, routes, policy, deployments.all_cooling)

    if self_key_info:
        info_members = membership.keys() if client_teams is not None else _key_info_team_members
        discovery.install_key_info(
            app, authenticate, routes, policy, operations - {_SELF_USAGE_PATH}, info_members,
        )

    if self_usage is not None:
        @app.get(_SELF_USAGE_PATH)
        async def usage(request: Request):
            access = await authenticate(request)
            if request.scope.get("query_string"):
                raise HTTPException(400, "Usage does not accept query parameters")
            try:
                snapshots = await self_usage(access.client_id)
            except Exception:
                raise HTTPException(503, "Gateway budget unavailable") from None
            if not snapshots:
                raise HTTPException(403, "Operation is not permitted")
            budgets = {
                period: {
                    "cap": item.limit, "committed": item.committed,
                    "pending": item.held, "remaining": item.remaining,
                }
                for period, item in snapshots.items()
            }
            return JSONResponse({"budgets": budgets}, headers={"Cache-Control": "no-store"})

    engine = None
    engine_name = environ.get("FORGEBENCH_GATEWAY_REQUEST_ENGINE", "python")
    if engine_name not in ("python", "native"):
        raise ConfigurationError("FORGEBENCH_GATEWAY_REQUEST_ENGINE must be python or native")
    if engine_name == "native":
        # Leave out every alias whose settings inspect or translate the body.
        candidates = RequestEngine({
            alias: target for alias, target in targets.items()
            if alias not in pools and alias not in tool_rules and alias not in chat_policy.messages_via_chat
        }, decode)
        # These apply to the whole app. Some of them could share a prepared request,
        # but each reads the parsed body or changes how a request is admitted.
        if not (
            idempotency_store is not None or chat_cache is not None or embedding_cache is not None
            or stored_responses is not None or managed_batches is not None
            or admission.has_minutes or admission.units_only
            or client_concurrency_dir is not None or concurrency_store is not None
        ):
            engine = candidates

    acquire_slots = concurrency.acquire
    reserve_minutes = None if minutes is None else minutes.reserve

    def managed_model_allowed(access: ClientAccess, alias: str) -> bool:
        # Managed objects cannot enforce tool permissions.
        return alias not in tool_rules and policy.model_allowed(access, alias)

    def managed_allowed(access: ClientAccess, alias: str, endpoint: str) -> bool:
        return policy.member_refusal(access, endpoint) is None and managed_model_allowed(access, alias)

    if managed_batches is not None:
        batches = managed_batches.bind(
            targets, pools, client_keys, client_admit, membership, managed_allowed,
            reserve_minutes, provider_keys=provider_keys,
        )
        provider_keys.add(managed_batches.authority.credential_digest)
        batches.install(app, authenticate, acquire_slots)

    objects = None
    if stored_responses is not None:
        objects = stored_responses.bind(
            targets, pools, client_keys, client_admit, membership,
            managed_model_allowed, reserve_minutes, provider_keys=provider_keys,
        )
        # The ledger key is never a client credential, even for unrelated routes.
        provider_keys.add(stored_responses.credential_digest)

        async def serve_stored(request, access, value):
            release = None
            try:
                release = await acquire_slots(access)
                if request.method == "POST":
                    with admission.evidence_context():
                        checks = objects.checks(request, value["model"], managed_allowed)
                        return await objects.create(request, access, value, continuation=checks)
                return await objects.access(request, access, value)
            except GatewayError as error:
                response = standalone_stored.failure(error.status_code or 503)
                if isinstance(error, _MinuteLimitExceeded) and error.retry_after is not None:
                    response.headers["Retry-After"] = error.retry_after
                return response
            finally:
                if release is not None:
                    await release()

        @response_resource_routes(app.router, reserved=(PATH_RESPONSES_INPUT_TOKENS, PATH_RESPONSES_COMPACT))
        async def response_resource(request: Request, response_id: str):
            access = await authenticate(request)
            if policy.lacks_team(access):
                raise HTTPException(403, "Gateway team membership unavailable")
            return await serve_stored(request, access, response_id)

    recheck_after_upload = isinstance(client_keys, LeasedClientKeys)

    async def invoke(request: Request):
        access = await authenticate(request)
        # Replayed responses bypass dispatch, so check membership first.
        if policy.lacks_team(access):
            raise HTTPException(403, "Gateway concurrency limit unavailable")
        path = request.scope["route"].path
        if path in (gemini.LIST, gemini.GET):
            aliases = [
                alias for alias, target in targets.items()
                if alias not in tool_rules and policy.model_allowed(access, alias) and gemini.supported(alias, target)
            ]
            methods = {path for path in gemini.PATHS if policy.operation_refusal(access, path) is None}
            if admission.units_only:
                methods &= {gemini.COUNT}
            return gemini.discovery(request, aliases, methods)
        if path in (PATH_RESPONSES_INPUT_TOKENS, PATH_RESPONSES_COMPACT):
            try:
                validate_input_tokens_headers(request)
            except ValueError as exc:
                name = "compaction" if path == PATH_RESPONSES_COMPACT else "input token count"
                raise HTTPException(400, f"Unsupported {name} headers or query") from exc
        if path == PATH_RESPONSES_COMPACT:
            try:
                require_first_send(request)
            except ValueError as exc:
                raise HTTPException(
                    400, "Compaction does not support retries. An earlier attempt may have been charged",
                ) from exc
        prepared = None
        try:
            if path == "/v1/images/edits":
                body = await image_upload.read_upload(request)
            elif path in (audio_upload.PATH, audio_upload.TRANSLATIONS):
                body = await audio_upload.read_upload(request)
            else:
                raw = await request.body()
                suspect = hold_values(request, raw)
                if path == PATH_RESPONSES_INPUT_TOKENS:
                    body = responses.decode_input_tokens_json(raw)
                elif path == PATH_RESPONSES_COMPACT:
                    body = strict_json(raw)
                elif objects is not None and path == standalone_stored.CREATE:
                    from .providers.stored_responses import decode_object

                    body = decode_object(raw)
                else:
                    if engine is not None:
                        prepared = engine.prepare(path, raw)
                    body = decode(raw) if prepared is None else prepared
                if suspect and prepared is None:
                    check_depth(body)
        except (ValueError, RecursionError) as exc:
            raise HTTPException(400, "Expected JSON") from exc
        # A stalled upload can outlive the grant checked at the headers. A quick one can't by much.
        if (recheck_after_upload or request.scope[ROOM].slow) and await authenticate(request) != access:
            raise HTTPException(403, "Gateway grant changed during upload")
        if prepared is not None:
            # The engine accepts only fields that the checks below would leave alone.
            alias = prepared.call.model
            if not policy.model_allowed(access, alias):
                raise discovery.ModelNotConfigured()
            record_granted_alias(request.scope, alias)
            return await dispatch_request(request, access, targets[alias], prepared, None, via_chat=False)
        if path in gemini.POST:
            body = gemini.translate(request, body, path)
        if not isinstance(body, dict) or not isinstance(body.get("model"), str):
            raise HTTPException(400, "Expected a model")
        target = targets.get(body["model"])
        if target is None or not policy.model_allowed(access, body["model"]):
            raise discovery.ModelNotConfigured()
        fingerprint_body = body
        via_chat = chat_policy.translates(path, body["model"])
        if via_chat:
            if reason := policy.operation_refusal(access, execution.CHAT):
                raise HTTPException(403, reason)
            try:
                body = await translate_messages(request, body)
            except GatewayError as exc:
                return error_response(request, exc, translated=True)
        record_granted_alias(request.scope, body["model"])
        offered = await chat_policy.offered_tools(request, path, body, translated=via_chat, family=target.family)
        if path in gemini.POST and not gemini.supported(body["model"], target):
            raise discovery.ModelNotConfigured()
        await require_supported(request, path, body, target, pooled=body["model"] in pools)
        if objects is not None and path == standalone_stored.CREATE:
            # Both stored creation and references must stay outside idempotency replay.
            if body.get("store", False) is not False:
                return await serve_stored(request, access, body)
            if "previous_response_id" in body and body["model"] in objects.routes:
                return standalone_stored.failure()
        if path == "/v1/chat/completions":
            # Correlation fields must not affect replay identity or reach a provider.
            for field in ("source", "trace_id"):
                value = body.pop(field, None)
                if value is not None and not isinstance(value, str):
                    raise HTTPException(400, f"Expected a string for {field}")
        if path == execution.CHAT and target.family in {"openai", "azure", "anthropic", "mistral"}:
            messages = body.get("messages")
            if isinstance(messages, list):
                try:
                    history = portable_history(messages)
                except ValueError as exc:
                    raise HTTPException(400, str(exc)) from exc
                if history is not messages:
                    body = {**body, "messages": history}
        operation = execution.CHAT if via_chat or path in gemini.POST else path
        if body["model"] in pools and requires_single_deployment(operation, body):
            raise HTTPException(400, "Provider session state requires a single deployment")
        refuse_operator_fields(
            body, teams=client_teams is not None,
            client_limits=admission.per_client or client_concurrency is not None,
        )
        if idempotency_store is None or "idempotency-key" not in request.headers:
            if path == gemini.COUNT:
                return await estimates.gemini_count(request, access, target, body)
            return await dispatch_request(request, access, target, body, offered, via_chat=via_chat)
        if path not in ("/v1/chat/completions", "/v1/messages", "/v1/responses"):
            raise HTTPException(400, "Idempotency-Key requires Chat, Messages or Responses")
        provider_headers = (
            [request.headers.getlist(h) for h in ("anthropic-version", "anthropic-beta")]
            if path == "/v1/messages" else []
        )
        fingerprint = [path, fingerprint_body, provider_headers]
        tag = None
        if body["model"] in deployments.tagged:
            tag = deployments.tagged_group(access, body["model"]).tag
        if via_chat:
            fingerprint += translated_fingerprint(target.model, offered, tag)
        elif tag is not None:
            # Older Chat keys used the same string for this tag and the tool
            # check. Neither route can safely reuse that ambiguous fingerprint.
            if path == execution.CHAT and tag == "tools_checked":
                fingerprint.append(["routing_tag", tag])
            else:
                fingerprint.append(tag)
        elif offered is not None and target.family == "openai_compatible":
            fingerprint.append(["tools_checked"])
        return await replay_or_send(
            idempotency_store, access, request.headers.getlist("idempotency-key"), fingerprint,
            partial(dispatch_request, request, access, target, body, offered, via_chat=via_chat),
            # The fingerprint already separates translated replies saved without a tool check.
            recheck_tools=None if via_chat else offered, messages=path == PATH_MESSAGES, family=target.family,
        )

    async def dispatch_with_cost(request, access, target, body, offered, *, via_chat):
        path = request.scope["route"].path
        if path not in COST_PATHS or body.get("stream"):
            return await dispatch(request, access, target, body, offered, via_chat=via_chat)
        with capture_settlement() as receipt:
            response = await dispatch(request, access, target, body, offered, via_chat=via_chat)
        if 200 <= response.status_code < 300 and not isinstance(response, ProviderStreamResponse):
            if via_chat:
                path = execution.CHAT
            cost = _response_cost(receipt, path, _response_cost_units_per_usd)
            if cost is not None:
                response.headers["x-litellm-response-cost"] = cost
        return response

    dispatch = ProviderDispatch(
        attempts=attempt_policy, acquire_slots=acquire_slots, admission_hooks=admission.hooks,
        deployment_group=deployments.select, has_token_hook=admission.has_operator_token_hook,
        embedding_cache=embedding_cache, chat_cache=chat_cache, search_limits=_web_search_limits or {},
    )
    dispatch_request = dispatch if _response_cost_units_per_usd is None else dispatch_with_cost
    gemini.install(app, invoke)
    chat_params = partial(discovery.shared_chat_params, routes, admission, chat_policy.withheld_params)
    estimates.install(app, authenticate, chat_params)
    if admission.has_minutes:
        for path in sorted(native.PATHS):
            app.add_api_route(path, invoke, methods=["POST"])
    else:
        # The handler reads the request itself and always returns a response, so
        # FastAPI's parameter solving and serialization would do nothing here.
        app.router.routes[:0] = [RawRoute(path, invoke) for path in sorted(native.PATHS)]

    discovery.install_details(app, authenticate, routes, policy, chat_params, estimates.advertised_rates)

    metrics_token = environ.get("FORGEBENCH_GATEWAY_METRICS_TOKEN")
    if metrics_token is not None:
        from .standalone_metrics import install_operator_metrics

        # Include the managed ledger credentials bound above. Never accept
        # the operator token through a client registry, even after rotation.
        provider_keys.add(install_operator_metrics(
            app, metrics_token, token, provider_keys, batch_key,
        ))

    return app


def from_environment(
    *, environ: Mapping[str, str] | None = None, client_keys: ClientKeys | None = None,
) -> FastAPI:
    """Load a single token or operator policy, optionally binding an external key registry."""
    from .workers import reserve_descriptors

    reserve_descriptors()
    settings = _settings(environ)
    path = settings.pop("FORGEBENCH_GATEWAY_POLICY", None)
    if path is None:
        if client_keys is not None:
            raise ConfigurationError("An external key registry requires FORGEBENCH_GATEWAY_POLICY")
        return create_app(environ=settings)
    if settings.get("FORGEBENCH_GATEWAY_TOKEN"):
        raise ConfigurationError("Configure either FORGEBENCH_GATEWAY_POLICY or FORGEBENCH_GATEWAY_TOKEN")
    from .gateway_core.policy import load_policy

    return create_app(environ=settings, **load_policy(path, environ=settings, client_keys=client_keys))


def main() -> None:
    """Serve the gateway described by the environment on http://127.0.0.1:8000."""
    import argparse
    import gc
    import sys

    import uvicorn

    parser = argparse.ArgumentParser(
        prog=f"python -m {__package__}.standalone" if __name__ == "__main__" else None,
        description=main.__doc__,
        epilog=f"For other Uvicorn options, run python -m uvicorn {__package__}.standalone:from_environment --factory.",
    )
    parser.add_argument(
        "--check", action="store_true",
        help="Load the configuration and exit before serving. Managed policies may initialize local storage.",
    )
    # argparse would repeat unknown arguments, which could include a credential.
    if sys.argv[1:] not in ([], ["-h"], ["--help"], ["--check"]):
        parser.error("unexpected arguments. Use --help for details.")
    args = parser.parse_args()
    try:
        app = from_environment()
    except ConfigurationError as exc:
        parser.exit(1, f"Gateway not started: {exc}\n")
    except (OSError, RuntimeError, ValueError, ImportError):
        parser.exit(1, "Gateway not started. Check gateway settings, policy and installed extras.\n")
    if args.check:
        print("Gateway configuration loaded.")
        return
    # Loaded once and kept. Collecting it again would pause requests in flight.
    gc.collect()
    gc.freeze()
    uvicorn.run(app, host="127.0.0.1", port=8000, access_log=False)


if __name__ == "__main__":
    main()
