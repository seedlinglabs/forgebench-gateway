import json
import re
from collections.abc import Mapping
from dataclasses import dataclass, field, fields
from math import isfinite

from . import gateway
from .ledger import (
    CREDENTIAL, CREDENTIAL_VALUES, ENVIRONMENT, GENERAL, INFO, LITELLM, PARAMS, ROOT, ROUTER, ROW,
    Ambient, Attempt, Credential, Field, Finding, Invalid, Ledger, MigrationError,
    OtherAuth, Schema, Scope, Status, child, section,
)

DEFAULT_TIMEOUT = 300.0
_TIMEOUT_ENV = "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S"
_MODELS_ENV = "FORGEBENCH_GATEWAY_MODELS"

Destination = tuple[tuple[str, str], ...]


@dataclass(frozen=True, slots=True)
class Upstream:
    family: str
    model: str

    def __str__(self) -> str:
        return f"{self.family}/{self.model}"


@dataclass(frozen=True, slots=True)
class KeySlot:
    env: str
    source: Credential


@dataclass(frozen=True, slots=True)
class DirectRoute:
    upstream: Upstream
    key: KeySlot
    destination: Destination = ()


@dataclass(frozen=True, slots=True)
class Limits:
    weight: int | None = None
    rpm: int | None = None
    tpm: int | None = None
    max_parallel_requests: int | None = None
    max_input_tokens: int | None = None
    order: int | None = None
    timeout: float | None = None

    def present(self) -> dict:
        return {f.name: v for f in fields(self) if (v := getattr(self, f.name)) is not None}


@dataclass(frozen=True, slots=True)
class Member:
    key: KeySlot
    destination: Destination = ()
    limits: Limits = Limits()


@dataclass(frozen=True, slots=True)
class PoolRoute:
    upstream: Upstream
    strategy: str
    members: tuple[Member, ...]
    cooldown_seconds: int = 0
    allowed_fails: int | None = None


Route = DirectRoute | PoolRoute

_MODES = {
    "chat": "/v1/chat/completions",
    "messages": "/v1/messages",
    "responses": "/v1/responses",
    "embedding": "/v1/embeddings",
    "rerank": "/v1/rerank",
    "image_generation": "/v1/images/generations",
    "image_edit": "/v1/images/edits",
    "audio_speech": "/v1/audio/speech",
    "audio_transcription": "/v1/audio/transcriptions",
    "moderation": "/v1/moderations",
    "ocr": "/v1/ocr",
}
_TEXT_MODES = frozenset({"chat", "messages", "responses"})
_PRICE_FIELDS = {
    **dict.fromkeys(_TEXT_MODES, ("text.input_per_token", "text.output_per_token")),
    "embedding": ("embeddings_input_per_token",),
    "audio_speech": ("speech_per_character",),
}


def _encode(route: Route):
    if isinstance(route, DirectRoute):
        return str(route.upstream)
    encoded = {"model": str(route.upstream), "strategy": route.strategy}
    if route.cooldown_seconds:
        encoded["cooldown_seconds"] = route.cooldown_seconds
    if route.allowed_fails is not None:
        encoded["allowed_fails"] = route.allowed_fails
    encoded["deployments"] = [
        {"key_env": m.key.env, **dict(m.destination), **m.limits.present()} for m in route.members
    ]
    return encoded


def _destination_env(family: str, parameter: str) -> str:
    if family in gateway.FAMILIES_CUSTOMER:
        return f"{gateway.ENV_PREFIX[family]}_HOST"
    return gateway._PARAMETERS[family][parameter][0]


def _credential_env(family: str) -> str:
    if family in gateway.FAMILIES_CUSTOMER:
        return f"{gateway.ENV_PREFIX[family]}_API_KEY"
    return gateway.CREDENTIAL_ENV.get(family, f"{family.upper()}_API_KEY")


@dataclass(frozen=True, slots=True)
class GatewayConfig:
    routes: Mapping[str, Route]
    modes: Mapping[str, str]
    request_timeout_s: float | None = None
    needs_policy: bool = False

    def environment(self) -> dict[str, str]:
        models = {alias: _encode(route) for alias, route in self.routes.items()}
        env = {_MODELS_ENV: json.dumps(models, separators=(",", ":"))}
        for route in self.routes.values():
            if isinstance(route, DirectRoute):
                for parameter, value in route.destination:
                    env[_destination_env(route.upstream.family, parameter)] = value
        if self.request_timeout_s is not None:
            env[_TIMEOUT_ENV] = str(self.request_timeout_s)
        return env

    def key_slots(self) -> tuple[KeySlot, ...]:
        slots = {}
        for route in self.routes.values():
            for member in route.members if isinstance(route, PoolRoute) else (route,):
                slots.setdefault(member.key.env, member.key)
        return tuple(slots.values())

    def operation(self, alias: str) -> str:
        return _MODES[self.modes[alias]]


@dataclass(frozen=True, slots=True)
class BudgetCap:
    path: str
    subject: str
    observed: str | None
    duration: str | None


@dataclass(frozen=True, slots=True)
class ObservedCost:
    path: str
    observed: str


@dataclass(frozen=True, slots=True)
class PriceRow:
    upstream: Upstream
    aliases: tuple[str, ...]
    mode: str
    price_fields: tuple[str, ...] | None


@dataclass(frozen=True, slots=True)
class Assembly:
    config: GatewayConfig | None
    findings: tuple[Finding, ...]
    caps: tuple[BudgetCap, ...]
    costs: tuple[ObservedCost, ...]
    notes: tuple[str, ...]

    def price_rows(self) -> tuple[PriceRow, ...]:
        grouped: dict[tuple[Upstream, str], list[str]] = {}
        for alias, route in (self.config.routes if self.config else {}).items():
            grouped.setdefault((route.upstream, self.config.modes[alias]), []).append(alias)
        return tuple(
            PriceRow(upstream, tuple(aliases), mode, _PRICE_FIELDS.get(mode))
            for (upstream, mode), aliases in grouped.items()
        )


_ALIAS = re.compile(r"[A-Za-z0-9_][A-Za-z0-9_.:/@+-]{0,199}")
_MODEL = re.compile(r"[A-Za-z0-9][A-Za-z0-9_.:/@+-]{0,255}")
_NUMBER = re.compile(r"[0-9]{1,12}(?:\.[0-9]{1,20})?(?:[eE]-?[0-9]{1,2})?")
_DURATION = re.compile(r"(?:[0-9]{1,6}(?:mo|s|m|h|d|w)){1,4}")


def _text(value):
    if not isinstance(value, str):
        raise ValueError
    return value


def _matching(pattern):
    def parse(value):
        if not isinstance(value, str) or not pattern.fullmatch(value):
            raise ValueError
        return value
    return parse


def _integer(low, high=2**53 - 1):
    def parse(value):
        if type(value) is not int or not low <= value <= high:
            raise ValueError
        return value
    return parse


def _number(value):
    # PyYAML reads 1e-6 as a string.
    if isinstance(value, str) and _NUMBER.fullmatch(value):
        value = float(value)
    if type(value) not in (int, float) or not 0 <= value <= 2**53 or not isfinite(value):
        raise ValueError
    return value


def _seconds(value):
    value = _number(value)
    if value <= 0:
        raise ValueError
    return value


def _amount(value):
    return str(_number(value))


def _flag(value):
    if type(value) is not bool:
        raise ValueError
    return value


def _aliases(value):
    if not isinstance(value, dict):
        raise ValueError
    result = {}
    for alias, target in value.items():
        if isinstance(target, dict) and target.keys() <= {"model", "hidden"} and not target.get("hidden"):
            target = target.get("model")
        result[alias] = target if isinstance(target, str) else None
    return result


def _budget_table(value):
    if not isinstance(value, dict):
        raise ValueError
    table = []
    for subject, entry in value.items():
        if not isinstance(entry, dict):
            raise ValueError
        cap = entry.get("max_budget", entry.get("budget_limit"))
        duration = entry.get("budget_duration", entry.get("time_period"))
        table.append((
            _matching(_ALIAS)(subject),
            None if cap is None else _amount(cap),
            None if duration is None else _matching(_DURATION)(duration),
        ))
    return tuple(table)


_FIELDS: list[Field] = []
_SHARED = (CREDENTIAL_VALUES,)
_RATE_PLACES = (ROW, INFO)


def _field(where, name, parse=None, leftover=Status.REQUIRED, reason=None, **options) -> Field:
    if reason is not None:
        options["reason"] = reason
    declared = Field(where, name, parse, leftover, **options)
    _FIELDS.append(declared)
    return declared


def _group(where, names, leftover, reason, **options) -> tuple[Field, ...]:
    return tuple(_field(where, name, None, leftover, reason, **options) for name in names.split())


def _advisory(where, names, reason, **options):
    return _group(where, names, Status.ADVISORY, reason, **options)


def _required(where, names, reason, **options):
    return _group(where, names, Status.REQUIRED, reason, **options)


_FALLBACK_REASON = (
    "Each alias serves one provider and model. Its grants, prices, and tool rules depend on that choice. "
    "Choose another alias in the client, or fail over between replicas of the same model with a pool."
)
_RETRIES = (
    "The gateway makes one attempt by default. Review retry_on_429 for OpenAI and Anthropic pools "
    "and FORGEBENCH_GATEWAY_MAX_ATTEMPTS."
)
_SINGLE_LIMIT = (
    "Per-deployment limits exist only in pools. Set team_model_limits or client_model_limits in a policy."
)
_POOL_ONLY = "This setting applies only to pools, and the starter config has no pool."
_DROP = "The gateway has no global drop switch. Check what each adapter accepts."
_CACHE = "The starter config has no cache. Configure chat_cache or embedding_cache in a policy."
_METRICS = (
    "The gateway has no callbacks. Set FORGEBENCH_GATEWAY_METRICS_TOKEN and scrape Prometheus "
    "metrics from GET /metrics."
)
_LOGS = "The gateway does not use this logging setting."
_META = "The gateway does not keep this model metadata."
_REDIS = (
    "Each worker keeps its own pool counters. To share client limits, use client_limits_db "
    "or valkey_limits_namespace in a policy."
)
_CAP = (
    "The starter config enforces no spend cap. Fill in the budget worksheet and set client_budgets "
    "or team_budgets in a policy."
)
_COST = "See the budget worksheet. Enter whole-number prices under model_prices in a policy."
_ACCESS = "The starter config cannot keep this access restriction. Set grants with forgebench-gateway keys and a policy."
_GUARD = "The gateway has no equivalent for this guardrail or hook. Replace it before cutover."
_AUTH = "The gateway has no equivalent for this authentication setting. Use forgebench-gateway keys or a grant feed."
_EXTRA_SURFACE = "The gateway does not serve this LiteLLM feature."
_DEFAULTS = "The gateway does not apply per-model request defaults. Send this parameter from the client."
_STREAM_TIMEOUT = "Review FORGEBENCH_GATEWAY_STREAM_IDLE_TIMEOUT_S. Clients can send x-litellm-stream-timeout."
_HEALTH = "The gateway does not run LiteLLM background health checks."
_DB = "The gateway does not use the LiteLLM database."
_TUNING = "The gateway has no equivalent for this tuning setting."
_REDACT = "The gateway has no equivalent for this redaction setting. Review what your logs and metrics contain."
_KEYS = "The gateway has no defaults for new keys. Apply this rule when you recreate keys."

MODEL_NAME = _field(ROW, "model_name", _text)
MODEL = _field(PARAMS, "model", _text)
PROVIDER = _field(PARAMS, "custom_llm_provider", _text)
CREDENTIAL_REF = _field(PARAMS, "litellm_credential_name", _text)
CREDENTIAL_NAME = _field(CREDENTIAL, "credential_name", _text)
API_KEY = _field(PARAMS, "api_key", secret=True, also_in=_SHARED)
API_BASE = _field(PARAMS, "api_base", _text, also_in=_SHARED)
MODE = _field(INFO, "mode", _text, Status.ADVISORY, _META)

_CLOUD = {
    "bedrock": (("region", _field(PARAMS, "aws_region_name", _text, also_in=_SHARED)),),
    "vertex": (
        ("project", _field(PARAMS, "vertex_project", _text, also_in=_SHARED)),
        ("location", _field(PARAMS, "vertex_location", _text, also_in=_SHARED)),
    ),
}
_CLOUD["bedrock_mantle"] = _CLOUD["bedrock"]
_CLOUD_FIELDS = tuple({f for pairs in _CLOUD.values() for _, f in pairs})


def _secrets(names):
    return tuple(_field(PARAMS, name, secret=True, also_in=_SHARED) for name in names.split())


_AWS_AUTH = _secrets(
    "aws_access_key_id aws_secret_access_key aws_session_token aws_profile_name aws_role_name "
    "aws_web_identity_token aws_external_id aws_session_name"
)
_OTHER_AUTH = {
    "bedrock": ("aws", _AWS_AUTH),
    "bedrock_mantle": ("aws", _AWS_AUTH),
    "vertex": ("gcp", _secrets("vertex_credentials")),
    "azure": ("azure", _secrets(
        "azure_ad_token tenant_id client_id client_secret azure_scope azure_username azure_password"
    )),
}
_OTHER_AUTH["azureai"] = _OTHER_AUTH["azure"]
_AUTH_FIELDS = tuple({f for _, group in _OTHER_AUTH.values() for f in group})

_positive = _integer(1)
_LIMITS = {
    "weight": _field(PARAMS, "weight", _integer(1, 1000)),
    "rpm": _field(PARAMS, "rpm", _positive, reason=_SINGLE_LIMIT, also_in=_RATE_PLACES),
    "tpm": _field(PARAMS, "tpm", _positive, reason=_SINGLE_LIMIT, also_in=_RATE_PLACES),
    "max_parallel_requests": _field(
        PARAMS, "max_parallel_requests", _positive,
        reason="Per-deployment concurrency limits exist only in pools. Set client_concurrency "
               "or team_concurrency in a policy.",
    ),
    "max_input_tokens": _field(INFO, "max_input_tokens", _positive, Status.ADVISORY, _META),
    "order": _field(PARAMS, "order", _integer(-(2**31), 2**31)),
    "timeout": _field(PARAMS, "timeout", _seconds),
}
_ROW_RETRIES = (
    _field(PARAMS, "num_retries", _integer(0), Status.ADVISORY, _RETRIES),
    _field(PARAMS, "max_retries", _integer(0), Status.ADVISORY, _RETRIES),
)

_WITHDRAW_ACCESS = (
    *_required(INFO, "access_groups team_id team_public_model_name access_windows", _ACCESS),
    *_required(PARAMS, "tags tag_regex", _ACCESS),
)
_WITHDRAW_FLAGS = (
    _field(INFO, "blocked", _flag, reason=_ACCESS),
    _field(PARAMS, "use_litellm_proxy", _flag),
)
_WITHDRAW_DESTINATION = (
    *_required(
        PARAMS, "aws_bedrock_runtime_endpoint aws_bedrock_project_id aws_sts_endpoint organization",
        "The starter config cannot keep this destination or account setting.", also_in=_SHARED,
    ),
    *_required(PARAMS, "model_id mock_response", "The starter config cannot keep this setting."),
)
_GLOBAL_REDIRECT = _field(LITELLM, "api_base", reason="Move this endpoint to api_base on each model_list row.")
_GLOBAL_PROXY = _field(LITELLM, "use_litellm_proxy", _flag, reason=_EXTRA_SURFACE)

STRATEGY = _field(ROUTER, "routing_strategy", _text, Status.ADVISORY, _POOL_ONLY)
COOLDOWN = _field(ROUTER, "cooldown_time", _integer(1, 3600), Status.ADVISORY, _POOL_ONLY)
ALLOWED_FAILS = _field(ROUTER, "allowed_fails", _integer(0, 100), Status.ADVISORY, _POOL_ONLY)
NO_COOLDOWN = _field(ROUTER, "disable_cooldowns", _flag, Status.ADVISORY, _POOL_ONLY)
PRE_CALL = _field(ROUTER, "enable_pre_call_checks", _flag, Status.ADVISORY, _POOL_ONLY)
_TIMEOUTS = (
    (section(ROUTER), _field(ROUTER, "timeout", _seconds)),
    (section(LITELLM), _field(LITELLM, "request_timeout", _seconds)),
)
_GLOBAL_RETRIES = (
    (section(ROUTER), _field(ROUTER, "num_retries", _integer(0), Status.ADVISORY, _RETRIES)),
    (section(LITELLM), _field(LITELLM, "num_retries", _integer(0), Status.ADVISORY, _RETRIES)),
)
ALIASES = _field(ROUTER, "model_group_alias", _aliases)

_duration = _matching(_DURATION)
ROW_CAP = _field(PARAMS, "max_budget", _amount, reason=_CAP)
ROW_DURATION = _field(PARAMS, "budget_duration", _duration, reason=_CAP)
_GLOBAL_CAPS = tuple(
    (
        _field(LITELLM, cap, _amount, reason=_CAP),
        _field(LITELLM, duration, _duration, reason=_CAP) if duration else None,
        subject,
    )
    for cap, duration, subject in (
        ("max_budget", "budget_duration", "whole proxy"),
        ("max_internal_user_budget", "internal_user_budget_duration", "each internal user"),
        ("default_max_internal_user_budget", None, "each new internal user"),
        ("max_user_budget", None, "each user"),
        ("max_end_user_budget", None, "each end user"),
        ("max_ui_session_budget", None, "each UI session"),
    )
)
_CAP_TABLES = (
    (section(ROUTER), _field(ROUTER, "provider_budget_config", _budget_table, reason=_CAP)),
    (section(LITELLM), _field(LITELLM, "tag_budget_config", _budget_table, reason=_CAP)),
)
_COSTS = tuple(
    _field(PARAMS, name, _amount, Status.HANDOFF, _COST, also_in=(INFO,))
    for name in (
        "input_cost_per_token output_cost_per_token cache_read_input_token_cost "
        "cache_creation_input_token_cost input_cost_per_character output_cost_per_character "
        "output_cost_per_reasoning_token"
    ).split()
)
_group(PARAMS, "cost_per_second input_cost_per_second output_cost_per_second input_cost_per_query",
       Status.HANDOFF, _COST)
_group(PARAMS, "tiered_pricing", Status.HANDOFF, _COST, also_in=(INFO,))

MASTER_KEY = _field(GENERAL, "master_key", secret=True, leftover=Status.HANDOFF,
                    reason="The converter does not reuse this key. See the Recreate client access section.")
DATABASE_URL = _field(GENERAL, "database_url", secret=True, leftover=Status.HANDOFF,
                      reason="Virtual keys stay in the LiteLLM database. See the Recreate client access section.")

_FALLBACKS = "fallbacks context_window_fallbacks content_policy_fallbacks default_fallbacks"
_required(ROUTER, _FALLBACKS, _FALLBACK_REASON, also_in=(LITELLM,))
_required(LITELLM, "model_fallbacks", _FALLBACK_REASON)
_required(PARAMS, "fallbacks context_window_fallbacks content_policy_fallbacks", _FALLBACK_REASON)
_required(LITELLM, "model_alias_map", "Add each alias to FORGEBENCH_GATEWAY_MODELS by hand.")

_advisory(PARAMS, "api_version", "The gateway pins the API version for each adapter.", also_in=_SHARED)
_advisory(PARAMS, "drop_params", _DROP, also_in=(LITELLM,))
_advisory(PARAMS, "stream_timeout", _STREAM_TIMEOUT, also_in=(ROUTER,))
_advisory(PARAMS, "cooldown_time", "Set one cooldown_seconds for the whole pool.", also_in=(INFO,))
_advisory(PARAMS, "merge_reasoning_content_in_choices use_chat_completions_api keepalive_seconds", _TUNING)
_required(PARAMS, "itpm otpm", _SINGLE_LIMIT, also_in=_RATE_PLACES)
_required(PARAMS, "default_api_key_tpm_limit default_api_key_rpm_limit", _SINGLE_LIMIT)
_required(PARAMS, "extra_headers extra_body", _DEFAULTS)
_required(PARAMS, "configurable_clientside_auth_params use_in_pass_through use_xai_oauth", _AUTH)
_required(ROOT, "guardrails", _GUARD, also_in=(LITELLM,))
_required(
    PARAMS,
    "temperature top_p max_tokens max_completion_tokens stop reasoning_effort thinking response_format "
    "seed presence_penalty frequency_penalty store service_tier",
    _DEFAULTS,
)
_advisory(INFO, "id base_model db_model created_at created_by updated_at updated_by "
                "max_tokens max_output_tokens supports_vision supports_function_calling supports_reasoning "
                "supports_prompt_caching supports_response_schema supports_parallel_function_calling", _META)
_advisory(INFO, "disable_background_health_check", _HEALTH)
_advisory(CREDENTIAL, "credential_info", _META)

_advisory(ROUTER, "redis_host redis_port redis_db cache_kwargs client_ttl", _REDIS)
_advisory(ROUTER, "redis_url redis_password", _REDIS, secret=True)
_advisory(ROUTER, "cache_responses caching_groups", _CACHE)
_advisory(ROUTER, "set_verbose debug_level", _LOGS)
_advisory(ROUTER, "retry_after retry_policy model_group_retry_policy max_fallbacks enable_weighted_failover",
          _RETRIES)
_advisory(ROUTER, "allowed_fails_policy routing_strategy_args polling_interval ignore_invalid_deployments "
                  "deployment_affinity_ttl_seconds model_group_affinity_config", _TUNING)
_advisory(ROUTER, "enable_health_check_routing health_check_staleness_threshold "
                  "health_check_ignore_transient_errors", _HEALTH)
_advisory(ROUTER, "alerting_config", _METRICS)
_required(ROUTER, "enable_tag_filtering tag_filtering_match_any tag_routing_prefix",
          "Review routing_tag and team_deployment_tags for team-based replica selection.")
_required(ROUTER, "default_litellm_params", _DEFAULTS)
_required(ROUTER, "default_max_parallel_requests default_priority optional_pre_call_checks routing_groups",
          "The starter config has no equivalent for this routing control.")
_required(ROUTER, "plugins", _GUARD, also_in=(GENERAL, ROOT))

_advisory(LITELLM, "success_callback failure_callback callbacks service_callback input_callback "
                   "s3_callback_params langfuse_default_tags prometheus_metrics_config "
                   "prometheus_exclude_metrics prometheus_exclude_labels custom_prometheus_metadata_labels "
                   "custom_prometheus_tags disable_streaming_logging", _METRICS)
_advisory(LITELLM, "set_verbose json_logs suppress_debug_info", _LOGS)
_advisory(LITELLM, "cache cache_params enable_caching_on_provider_specific_optional_params", _CACHE)
_advisory(LITELLM, "modify_params enable_json_schema_validation enable_preview_features "
                   "return_response_headers use_aiohttp_transport disable_aiohttp_transport "
                   "enable_anthropic_prompt_caching use_chat_completions_url_for_anthropic_messages "
                   "route_all_chat_openai_to_responses allowed_fails budget_exceeded_status_code", _TUNING)
_advisory(LITELLM, "include_cost_in_streaming_usage",
          "Set response_cost_header and cost_estimate_units_per_usd in a policy. Streams omit the cost header.")
_group(LITELLM, "cost_discount_config cost_margin_config", Status.HANDOFF, _COST)
_required(LITELLM, "turn_off_message_logging redact_user_api_key_info redact_messages_in_exceptions", _REDACT)
_required(LITELLM, "pre_call_rules post_call_rules blocked_user_list", _GUARD)
_required(LITELLM, "default_key_generate_params upperbound_key_generate_params key_generation_settings "
                   "default_internal_user_params default_team_params default_team_settings", _KEYS)
_required(LITELLM, "budget_rollover block_requests_for_models_without_pricing max_end_user_budget_id "
                   "budget_exceeded_throttle_percentage", _CAP)
_required(LITELLM, "priority_reservation", "The starter config has no equivalent for this routing control.")
_required(LITELLM, "require_auth_for_metrics_endpoint ssl_verify store_audit_logs audit_log_callbacks "
                   "public_model_groups", "Review this security or audit setting before cutover.")
_required(LITELLM, "api_key openai_key azure_key anthropic_key",
          "Move this global key to api_key on each model_list row.", secret=True)
_required(LITELLM, "vertex_project vertex_location", "Move this global setting to each model_list row.")
_required(LITELLM, "max_tokens headers organization", _DEFAULTS)

_advisory(GENERAL, "alerting alert_types alert_to_webhook_url alerting_args alerting_threshold "
                   "spend_report_frequency otel tracing", _METRICS)
_advisory(GENERAL, "database_connection_pool_limit database_connection_timeout disable_spend_logs "
                   "proxy_batch_write_at proxy_config_reload_interval_seconds store_prompts_in_spend_logs "
                   "maximum_spend_logs_retention_period user_api_key_cache_ttl ui_access_mode", _DB)
_required(GENERAL, "store_model_in_db",
          "The converter reads only this file. Export models stored in the LiteLLM database into model_list.")
_advisory(GENERAL, "background_health_checks health_check_interval health_check_details "
                   "use_shared_health_check", _HEALTH)
_advisory(GENERAL, "cancel_on_disconnect infer_model_from_keys", _TUNING)
_required(GENERAL, "custom_auth custom_auth_run_common_checks custom_sso litellm_jwtauth enable_jwt_auth "
                   "litellm_key_header_name user_header_name role_permissions", _AUTH)
_required(GENERAL, "custom_key_generate custom_key_policy custom_key_update", _KEYS)
_required(GENERAL, "key_management_system key_management_settings use_google_kms use_azure_key_vault",
          "Supply provider credentials from your secret store through the environment.")
_required(GENERAL, "allowed_ips allowed_routes trusted_proxy_ranges max_request_size_mb",
          "Apply this restriction at your ingress.")
_required(GENERAL, "global_max_parallel_requests max_parallel_requests",
          "Set client_concurrency or team_concurrency in a policy.")
_required(GENERAL, "pass_through_endpoints", _EXTRA_SURFACE, also_in=(ROOT,))
_required(GENERAL, "enforced_params forward_client_headers_to_llm_api completion_model", _DEFAULTS)
_required(GENERAL, "fail_closed_budget_enforcement disable_reset_budget", _CAP)

_required(ROOT, "include", "The converter does not follow includes. Merge the included files into this one.")
_required(ROOT, "policies policy_attachments", _GUARD)
_required(ROOT, "mcp_servers search_tools vector_store_registry prompts assistant_settings files_settings "
                "finetune_settings agents", _EXTRA_SURFACE)
_advisory(ROOT, "callback_settings", _METRICS)

SCHEMA = Schema(
    tuple(_FIELDS),
    unknown={ENVIRONMENT: (Status.ADVISORY, "The converter does not copy environment variables. Review this one.")},
)

_PREFIXES = {
    **{family: family for family in gateway.PROVIDERS - gateway.FAMILIES_CUSTOMER},
    "vertex_ai": "vertex", "azure_ai": "azureai", "nvidia_nim": "nvidia",
}
_COMPATIBLE_PREFIXES = frozenset({"hosted_vllm", "custom_openai"})
_COMPATIBLE_MODES = {
    "chat": "openai_compatible",
    "embedding": gateway.EMBEDDINGS,
    "responses": gateway.RESPONSES,
}
_FIXED_BASES = {
    **{name: (f.api_base,) for name, f in {**gateway.DIRECT_FAMILIES, **gateway.OPENAI_FAMILIES}.items()},
    "anthropic": ("https://api.anthropic.com",),
    "gemini": ("https://generativelanguage.googleapis.com", "https://generativelanguage.googleapis.com/v1beta"),
    "cohere": ("https://api.cohere.com", "https://api.cohere.ai"),
    "fireworks_ai": ("https://api.fireworks.ai/inference/v1",),
    "deepinfra": ("https://api.deepinfra.com/v1/openai",),
    "jina_ai": ("https://api.jina.ai/v1",),
    "voyage": ("https://api.voyageai.com/v1",),
}
_AZURE = {"azure": (".openai.azure.com", ("",)), "azureai": (".services.ai.azure.com", ("", "/models"))}
_URL = re.compile(r"https://([A-Za-z0-9.-]{1,253})(?::443)?(/[A-Za-z0-9._/-]*)?")
_STRATEGIES = {
    "simple-shuffle": "simple_shuffle",
    "least-busy": "least_busy",
    "latency-based-routing": "latency_based",
    "usage-based-routing": "usage_based",
    "usage-based-routing-v2": "usage_based",
}


class _Withdraw(Exception):
    pass


def _foreign_bare_model(model: str) -> bool:
    # LiteLLM infers the provider of a bare name from its catalog.
    catalog = gateway._CATALOG["providers"]
    if model in catalog.get("openai", {}):
        return False
    return any(model in rows for family, rows in catalog.items() if family != "openai") or any(
        model in models for models in gateway.DIRECT_MODELS.values()
    )


@dataclass(frozen=True, slots=True)
class _Row:
    scope: Scope
    params: Scope
    info: Scope
    upstream: Upstream
    destination: Destination
    credential: Credential
    mode: str


class _Source:
    def __init__(self, attempt: Attempt, params: Scope, shared: Scope | None):
        self.attempt, self.params, self.shared = attempt, params, shared

    def _scopes(self, f: Field) -> list[Scope]:
        return [s for s in (self.params, self.shared) if s is not None and self.attempt.has(s, f)]

    def has(self, f: Field) -> bool:
        return bool(self._scopes(f))

    def read(self, f: Field):
        values = [self.attempt.read(s, f) for s in self._scopes(f)]
        if len(set(values)) > 1:
            raise _Withdraw(f"{f.name} differs between this row and its credential_list entry.")
        return values[0] if values else None

    def use(self, f: Field, target: str):
        value = self.read(f)
        for s in self._scopes(f):
            self.attempt.use(s, f, target)
        return value


def _split_model(model: str, provider: str | None) -> tuple[str | None, str]:
    prefix, slash, rest = model.partition("/")
    if provider is not None:
        return provider, rest if slash and prefix == provider else model
    return (prefix, rest) if slash else (None, model)


def _parse_url(base: str) -> tuple[str, str]:
    if base.startswith("os.environ/"):
        raise _Withdraw("The converter does not resolve api_base from the environment. Write the URL in the config.")
    match = _URL.fullmatch(base)
    if not match:
        raise _Withdraw("api_base must be an https URL with a DNS name, the default port, and no query or credentials.")
    return match[1].lower(), (match[2] or "").rstrip("/")


def _cloud_destination(source: _Source, family: str, model: str, given: dict[str, str]) -> Destination:
    env = {}
    for parameter, (name, _) in gateway._PARAMETERS.get(family, {}).items():
        if parameter in given:
            env[name] = given[parameter]
            continue
        f = dict(_CLOUD.get(family, ())).get(parameter)
        if f is None:
            raise _Withdraw(f"This provider needs api_base to set {name}.")
        value = source.use(f, f"{family} {parameter}")
        if value is None:
            raise _Withdraw(f"This provider needs {f.name}.")
        env[name] = value
    try:
        return gateway.destination(family, env, model=model)
    except ValueError as exc:
        raise _Withdraw(f"{exc}.") from None


def _resolve(source: _Source, prefix: str | None, model: str, mode: str | None):
    base = source.read(API_BASE)
    host, path = _parse_url(base) if base is not None else ("", "")
    normalized = f"https://{host}{path}"

    if prefix is None:
        if base is None and _foreign_bare_model(model):
            raise _Withdraw("LiteLLM sends this bare model name to another provider. Add the provider prefix.")
        prefix = "openai"
    family = _PREFIXES.get(prefix)
    if family is None and prefix not in _COMPATIBLE_PREFIXES:
        raise _Withdraw("The gateway has no provider for this LiteLLM prefix.")

    if family == "openai" and model.startswith("responses/"):
        model, mode = model.removeprefix("responses/"), "responses"
    elif family == "bedrock":
        model = model.removeprefix("converse/")
        if "/" in model:
            raise _Withdraw("The gateway accepts only a plain Bedrock model ID.")

    if family in _AZURE:
        suffix, paths = _AZURE[family]
        if base is None or not host.endswith(suffix) or path not in paths:
            raise _Withdraw(f"api_base must be https://RESOURCE{suffix}.")
        source.use(API_BASE, f"{family} resource")
        return family, model, _cloud_destination(source, family, model, {"resource": host[: -len(suffix)]}), mode, False

    if base is None:
        if family is None:
            raise _Withdraw("This LiteLLM prefix needs api_base.")
        return family, model, _cloud_destination(source, family, model, {}), mode, False

    if normalized in _FIXED_BASES.get(family, ()):
        source.use(API_BASE, "the provider's fixed endpoint")
        return family, model, (), mode, False

    if family in (None, "openai"):
        if path != "/v1":
            raise _Withdraw("An OpenAI-compatible api_base must end in /v1.")
        compatible = _COMPATIBLE_MODES.get(mode or "chat")
        if compatible is None:
            raise _Withdraw("OpenAI-compatible hosts support only chat, embedding, and responses modes.")
    elif family == "anthropic":
        if path:
            raise _Withdraw("An Anthropic-compatible api_base must have no path.")
        compatible, mode = gateway.MESSAGES, "messages"
    else:
        raise _Withdraw("The gateway cannot send this provider's traffic to a custom api_base.")
    try:
        destination = gateway.customer_destination(host, compatible)
    except ValueError:
        raise _Withdraw("api_base must use a DNS name.") from None
    source.use(API_BASE, _destination_env(compatible, "host"))
    return compatible, model, destination, mode or "chat", True


def _credential(source: _Source, family: str, target: str) -> Credential:
    kind, group = _OTHER_AUTH.get(family, ("", ()))
    if any(source.has(f) for f in _AUTH_FIELDS if f not in group):
        raise _Withdraw("This row has credentials for a different provider.")
    if any(source.has(f) for f in _CLOUD_FIELDS if f not in dict(_CLOUD.get(family, ())).values()):
        raise _Withdraw("This row has a region or project setting for a different provider.")
    key = source.use(API_KEY, target)
    others = tuple(source.use(f, target) for f in group if source.has(f))
    if others and key is not None:
        raise _Withdraw("This row sets both api_key and another kind of credential.")
    if others:
        return OtherAuth(kind, others)
    return key if key is not None else Ambient()


def _native_mode(family: str, model: str, mode: str | None) -> str:
    inferred = gateway.non_chat_mode(gateway.Target(family, model, ""))
    if mode is None:
        mode = inferred or "chat"
    if mode not in _MODES or (family, _MODES[mode]) not in gateway.HANDLERS:
        raise _Withdraw("The gateway does not support this operation for this provider.")
    if family == "azure" and mode == "responses":
        raise _Withdraw("Azure Responses needs a priced policy and FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION.")
    if family == "together_ai" and mode == "chat" and model not in gateway.DIRECT_MODELS[family]:
        raise _Withdraw("The gateway does not support this Chat model.")
    return mode


def _interpret(attempt: Attempt, row: Scope, credentials: Mapping[str, Scope], key_env: str | None) -> _Row:
    params, info = child(row, PARAMS), child(row, INFO)
    shared = None
    name = attempt.use(params, CREDENTIAL_REF, "values from credential_list")
    if name is not None:
        if name not in credentials:
            raise _Withdraw("litellm_credential_name does not match an entry in credential_list.")
        entry = credentials[name]
        attempt.use(entry, CREDENTIAL_NAME, "values for the rows that name this credential")
        shared = child(entry, CREDENTIAL_VALUES)
    source = _Source(attempt, params, shared)

    for f in _WITHDRAW_ACCESS:
        if attempt.has(info if f.section == INFO else params, f):
            raise _Withdraw(f"Serving this alias would drop {f.name}. {_ACCESS}")
    for f in _WITHDRAW_FLAGS:
        scope = info if f.section == INFO else params
        if attempt.read(scope, f):
            raise _Withdraw(f"Serving this alias would ignore {f.name}.")
        attempt.use(scope, f, "no effect when false")
    for f in _WITHDRAW_DESTINATION:
        if source.has(f):
            raise _Withdraw(f"Serving this alias would ignore {f.name}.")

    model = attempt.read(params, MODEL)
    if model is None:
        raise _Withdraw("litellm_params.model is missing.")
    if "*" in model:
        raise _Withdraw("The gateway needs one exact model for each alias.")
    if model.startswith("os.environ/"):
        raise _Withdraw("The converter does not resolve model names from the environment.")
    prefix, model = _split_model(model, attempt.use(params, PROVIDER, "the provider prefix"))
    family, model, destination, mode, chosen = _resolve(source, prefix, model, attempt.read(info, MODE))
    if not _MODEL.fullmatch(model) or not gateway.supports_target(family, model):
        raise _Withdraw("The gateway does not support this model ID.")
    mode = _native_mode(family, model, mode)
    attempt.use(params, MODEL, f"{family}/{model}")
    attempt.use(info, MODE, f"the {family} prefix" if chosen else f"{_MODES[mode]} in the key checklist")
    credential = _credential(source, family, key_env or _credential_env(family))
    return _Row(row, params, info, Upstream(family, model), destination, credential, mode)


def _settle_retries(attempt: Attempt, places) -> None:
    for scope, f in places:
        count = attempt.optional(scope, f, _RETRIES)
        if count == 0:
            attempt.use(scope, f, "one attempt, the gateway default")


def _limit_places(row: _Row, f: Field) -> list[Scope]:
    # LiteLLM reads a rate limit from the row, then litellm_params, then model_info.
    return [row.scope, row.params, row.info] if f.also_in else [row.info if f.section == INFO else row.params]


@dataclass
class _Shared:
    timeout: float | None
    strategy: str
    cooldown: int
    allowed_fails: int | None
    pre_call: bool
    strategy_losses: set[tuple[Status, str]] = field(default_factory=set)


def _read_shared(attempt: Attempt) -> _Shared:
    router = section(ROUTER)
    timeout = None
    for scope, f in _TIMEOUTS:
        value = attempt.optional(scope, f, "The timeout must be a positive number of seconds.")
        if value is None:
            continue
        if timeout is None or value == timeout:
            timeout = value
            attempt.use(scope, f, _TIMEOUT_ENV)
        else:
            attempt.decline(scope, f, "router_settings.timeout takes precedence.", Status.ADVISORY)
    _settle_retries(attempt, _GLOBAL_RETRIES)

    strategy = attempt.optional(router, STRATEGY, "Unknown routing strategy. Pools use simple_shuffle.")
    cooldown = attempt.optional(router, COOLDOWN, "cooldown_seconds must be a whole number from 1 to 3600.") or 0
    fails = attempt.optional(router, ALLOWED_FAILS, "allowed_fails must be a whole number from 0 to 100.")
    if attempt.optional(router, NO_COOLDOWN, "Expected true or false."):
        if cooldown:
            attempt.decline(router, COOLDOWN, "disable_cooldowns turns this cooldown off.")
        cooldown = 0
    pre_call = bool(attempt.optional(router, PRE_CALL, "Expected true or false.", Status.REQUIRED))
    return _Shared(timeout, strategy or "simple-shuffle", cooldown, fails, pre_call)


def _read_limits(attempt: Attempt, row: _Row, pooled: bool, shared: _Shared) -> Limits:
    kept = {}
    for name, f in _LIMITS.items():
        places = [s for s in _limit_places(row, f) if attempt.has(s, f)]
        if not places:
            continue
        scope, *shadowed = places
        for other in shadowed:
            attempt.decline(other, f, f"Another {name} on this row takes precedence.", Status.ADVISORY)
        loss = _limit_loss(name, row, pooled, shared)
        if loss:
            attempt.decline(scope, f, *loss)
            continue
        value = attempt.optional(scope, f, f"The gateway does not accept this {name} value.", Status.REQUIRED)
        if value is None:
            continue
        ceiling = shared.timeout or DEFAULT_TIMEOUT
        if name == "timeout" and (value > ceiling if pooled else value != ceiling):
            attempt.decline(
                scope, f,
                f"The gateway limits this request with {_TIMEOUT_ENV}. Clients can shorten it with x-litellm-timeout.",
                Status.ADVISORY,
            )
            continue
        attempt.use(scope, f, f"deployment {name}" if pooled else _TIMEOUT_ENV)
        kept[name] = value
    return Limits(**kept)


def _limit_loss(name: str, row: _Row, pooled: bool, shared: _Shared):
    if name == "max_input_tokens":
        if not shared.pre_call:
            return _META, Status.ADVISORY
        if not pooled:
            return "max_input_tokens exists only in pools.", Status.REQUIRED
    if not pooled and name != "timeout":
        if name in ("weight", "order"):
            return "This setting has no effect with one deployment.", Status.ADVISORY
        return _LIMITS[name].reason, Status.REQUIRED
    if name in ("tpm", "max_input_tokens") and row.mode not in _TEXT_MODES:
        return f"Deployment {name} supports only text Chat, Messages, and Responses.", Status.REQUIRED
    return None


def _strategy(shared: _Shared, limits: list[Limits]) -> str:
    strategy = _STRATEGIES.get(shared.strategy)
    if strategy is None:
        if shared.strategy == "provider-budget-routing":
            shared.strategy_losses.add((Status.REQUIRED, f"Pools use simple_shuffle. {_CAP}"))
        else:
            shared.strategy_losses.add((Status.ADVISORY, "The gateway has no matching strategy. Pools use simple_shuffle."))
        return "simple_shuffle"
    if strategy == "usage_based":
        try:
            gateway.validate_usage_based([m.weight or 1 for m in limits], [m.rpm for m in limits])
        except ValueError:
            shared.strategy_losses.add((
                Status.ADVISORY,
                "usage_based needs rpm on every deployment and no weight other than 1. "
                "Pools that do not meet this use simple_shuffle.",
            ))
            return "simple_shuffle"
    return strategy


def _key_prefix(alias: str, taken: set[str]) -> str:
    stem = re.sub(r"[^A-Z0-9]+", "_", alias.upper()).strip("_")[:50] or "POOL"
    prefix, n = stem, 1
    while prefix in taken:
        n += 1
        prefix = f"{stem}_G{n}"
    taken.add(prefix)
    return f"FORGEBENCH_DEPLOYMENT_KEY_{prefix}"


def _build(attempt: Attempt, alias: str, scopes: list[Scope], credentials, shared: _Shared, taken: set[str]):
    if "*" in alias:
        raise _Withdraw("The gateway needs one exact alias for each model.")
    if not _ALIAS.fullmatch(alias):
        raise _Withdraw("The converter accepts aliases made of letters, digits, and _.:/@+- only.")
    pooled = len(scopes) > 1
    if len(scopes) > 32:
        raise _Withdraw("A pool holds at most 32 deployments.")
    prefix = _key_prefix(alias, taken) if pooled else ""
    rows = []
    for index, scope in enumerate(scopes, 1):
        attempt.use(scope, MODEL_NAME, f"alias {alias}")
        rows.append(_interpret(attempt, scope, credentials, f"{prefix}_{index}" if pooled else None))
        _settle_retries(attempt, [(rows[-1].params, f) for f in _ROW_RETRIES])
    first = rows[0]
    if not pooled:
        _read_limits(attempt, first, False, shared)
        env = _credential_env(first.upstream.family)
        return DirectRoute(first.upstream, KeySlot(env, first.credential), first.destination), first.mode

    if any((r.upstream, r.mode) != (first.upstream, first.mode) for r in rows):
        raise _Withdraw("These rows mix models or modes. A pool serves one provider and model. Give each model its own alias.")
    if first.upstream.family in gateway.FAMILIES_CUSTOMER:
        raise _Withdraw("Pools do not support compatible hosts.")
    if len({r.credential for r in rows}) != len(rows):
        raise _Withdraw("Each deployment in a pool needs its own credential.")
    limits = [_read_limits(attempt, r, True, shared) for r in rows]
    members = tuple(
        Member(KeySlot(f"{prefix}_{i}", r.credential), r.destination, m)
        for i, (r, m) in enumerate(zip(rows, limits), 1)
    )
    fails = shared.allowed_fails if shared.cooldown else None
    return PoolRoute(first.upstream, _strategy(shared, limits), members, shared.cooldown, fails), first.mode


def _load(config: GatewayConfig) -> None:
    env = {**config.environment(), "FORGEBENCH_GATEWAY_TOKEN": "migration-check-token"}
    for index, slot in enumerate(config.key_slots()):
        env[slot.env] = f"migration-check-key-{index}"
    gateway.load_routes(env)


def _sources(route: Route) -> set:
    members = route.members if isinstance(route, PoolRoute) else (route,)
    return {m.key.source for m in members if not isinstance(m.key.source, Ambient)}


def _conflict(route: Route, accepted: Mapping[str, Route]) -> str | None:
    for alias, other in accepted.items():
        if isinstance(route, DirectRoute) and isinstance(other, DirectRoute) and route.key.env == other.key.env:
            if (route.key.source, route.destination) != (other.key.source, other.destination):
                return (f"Alias {alias} already uses {route.key.env} with another credential or destination. "
                        "The gateway allows one of each per provider.")
            continue
        isolated = any(r.upstream.family in gateway.FAMILIES_CUSTOMER for r in (route, other))
        if isolated and _sources(route) & _sources(other):
            return f"Alias {alias} uses the same credential. A compatible host needs a dedicated credential."
    return None


def _copy_aliases(attempt: Attempt, routes: dict, modes: dict, declared: set[str]) -> None:
    router = section(ROUTER)
    table = attempt.optional(router, ALIASES, "Expected a mapping of alias to model_name.")
    if table is None:
        return
    skipped = False
    for alias, target in table.items():
        route = routes.get(target) if target is not None else None
        limited = isinstance(route, PoolRoute) and any(
            m.limits.rpm or m.limits.tpm or m.limits.max_parallel_requests for m in route.members
        )
        if route is None or limited or alias in declared or alias in routes or not _ALIAS.fullmatch(alias):
            skipped = True
            continue
        routes[alias], modes[alias] = route, modes[target]
    if skipped:
        attempt.decline(router, ALIASES, (
            "The converter skipped at least one alias. It skips hidden aliases, name collisions, missing targets, "
            "and pools with limits, because a copy would get separate counters."
        ))
    else:
        attempt.use(router, ALIASES, "additional aliases in FORGEBENCH_GATEWAY_MODELS")


def _settle_shared(attempt: Attempt, ledger: Ledger, shared: _Shared, routes: Mapping[str, Route]) -> None:
    router = section(ROUTER)
    if ledger.peek(router, PRE_CALL) is False:
        attempt.use(router, PRE_CALL, "no effect when false")
    pools = [r for r in routes.values() if isinstance(r, PoolRoute)]
    if not pools:
        return
    if ledger.peek(router, STRATEGY) is not None:
        for status, reason in sorted(shared.strategy_losses, key=lambda loss: loss[1]):
            attempt.decline(router, STRATEGY, reason, status)
        attempt.use(router, STRATEGY, f"pool strategy {pools[0].strategy}")
    if ledger.peek(router, NO_COOLDOWN) is not None:
        attempt.use(router, NO_COOLDOWN, "pool cooldown_seconds")
    if shared.cooldown:
        attempt.use(router, COOLDOWN, "pool cooldown_seconds")
    if shared.allowed_fails is not None:
        try:
            gateway.validate_allowed_fails(shared.allowed_fails, shared.cooldown)
            attempt.use(router, ALLOWED_FAILS, "pool allowed_fails")
        except ValueError:
            attempt.decline(router, ALLOWED_FAILS, "allowed_fails needs a positive cooldown_time.")
    if shared.pre_call:
        if any(m.limits.max_input_tokens for p in pools for m in p.members):
            attempt.use(router, PRE_CALL, "deployment max_input_tokens")
        else:
            attempt.decline(router, PRE_CALL, "No pool has a max_input_tokens value to check.")


def _collect_budgets(ledger: Ledger, served: Mapping[Scope, str]):
    caps, costs = [], []

    def cap(scope, cap_field, duration_field, subject):
        present = [f for f in (cap_field, duration_field) if f is not None and ledger.has(scope, f)]
        if present:
            duration = ledger.peek(scope, duration_field) if duration_field else None
            caps.append(BudgetCap(ledger.path(scope, present[0]), subject, ledger.peek(scope, cap_field), duration))

    for cap_field, duration_field, subject in _GLOBAL_CAPS:
        cap(section(LITELLM), cap_field, duration_field, subject)
    for scope, f in _CAP_TABLES:
        if ledger.has(scope, f):
            path = ledger.path(scope, f)
            table = ledger.peek(scope, f) or (("see source", None, None),)
            caps.extend(BudgetCap(path, *entry) for entry in table)
    for row, alias in served.items():
        cap(child(row, PARAMS), ROW_CAP, ROW_DURATION, f"alias {alias}")
        for scope in (child(row, PARAMS), child(row, INFO)):
            for f in _COSTS:
                if (amount := ledger.peek(scope, f)) is not None:
                    costs.append(ObservedCost(ledger.path(scope, f), amount))
    return tuple(caps), tuple(costs)


def assemble(ledger: Ledger) -> Assembly:
    common = ledger.attempt()
    shared = _read_shared(common)

    credentials: dict[str, Scope] = {}
    for entry in ledger.rows(CREDENTIAL):
        name = common.optional(entry, CREDENTIAL_NAME, "credential_name must be a string.")
        if name is not None:
            credentials[name] = entry

    groups: dict[str, list[Scope]] = {}
    for row in ledger.rows(ROW):
        alias = ledger.peek(row, MODEL_NAME)
        if alias is None:
            ledger.withdraw("Alias withdrawn. model_name must be a nonempty string.", row)
        else:
            groups.setdefault(alias, []).append(row)

    general = section(LITELLM)
    redirected = ledger.has(general, _GLOBAL_REDIRECT) or (
        ledger.has(general, _GLOBAL_PROXY) and ledger.peek(general, _GLOBAL_PROXY) is not False
    )
    if not redirected:
        common.use(general, _GLOBAL_PROXY, "no effect when false")

    routes: dict[str, Route] = {}
    modes: dict[str, str] = {}
    served: dict[Scope, str] = {}
    taken: set[str] = set()
    for alias, scopes in groups.items():
        attempt = ledger.attempt()
        label = f"Alias {alias} withdrawn." if _ALIAS.fullmatch(alias) else "Alias withdrawn."
        try:
            if redirected:
                raise _Withdraw("litellm_settings redirects traffic for every model. Move that setting to each row.")
            route, mode = _build(attempt, alias, scopes, credentials, shared, taken)
            try:
                _load(GatewayConfig({alias: route}, {}, shared.timeout))
            except ValueError as exc:
                raise _Withdraw(f"The gateway rejected this route. {exc}.") from None
            if conflict := _conflict(route, routes):
                raise _Withdraw(conflict)
        except Invalid as exc:
            attempt.abandon(f"{label} The converter cannot use the value at {exc.path}.", *scopes)
            continue
        except _Withdraw as exc:
            attempt.abandon(f"{label} {exc}", *scopes)
            continue
        attempt.commit()
        routes[alias], modes[alias] = route, mode
        served.update(dict.fromkeys(scopes, alias))

    referenced = {ledger.peek(child(row, PARAMS), CREDENTIAL_REF) for row in ledger.rows(ROW)}
    for name, entry in credentials.items():
        if name not in referenced:
            ledger.release("No model_list row uses this credential.", entry)

    _copy_aliases(common, routes, modes, set(groups))
    _settle_shared(common, ledger, shared, routes)
    caps, costs = _collect_budgets(ledger, served)
    common.commit()

    config = None
    if routes:
        needs_policy = bool(caps) or ledger.has(section(GENERAL), DATABASE_URL)
        config = GatewayConfig(routes, modes, shared.timeout, needs_policy)
        try:
            _load(config)
        except ValueError:
            raise MigrationError("The gateway rejected the generated config.") from None

    notes = []
    if not any(ledger.has(scope, f) for scope, f in _GLOBAL_RETRIES):
        notes.append("LiteLLM retries failed requests twice by default. The gateway makes one attempt by default.")
    if shared.timeout is None:
        notes.append(f"The gateway request timeout defaults to 300 seconds. Set {_TIMEOUT_ENV} to change it.")
    if any(r.upstream.family == gateway.MESSAGES for r in routes.values()):
        notes.append("anthropic_compatible aliases serve only /v1/messages. Move Chat clients for those aliases to Messages.")
    if any(isinstance(r, PoolRoute) and not r.cooldown_seconds for r in routes.values()):
        notes.append("Pools without cooldown_seconds do not cool down failing deployments.")
    return Assembly(config, ledger.findings(), caps, costs, tuple(notes))
