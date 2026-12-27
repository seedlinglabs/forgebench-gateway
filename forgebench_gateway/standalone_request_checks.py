"""Refuse native requests that the gateway or an alias's provider family cannot serve.

The caller has already authorized the alias. Run these checks before idempotency,
because a replay can answer a request without reaching the provider adapter.
"""

from fastapi import HTTPException, Request

from .gateway_core.results import PATH_MESSAGES, PATH_RESPONSES
from .providers import anthropic_messages, customer_gateway, response_compaction
from .providers.native import Target
from .providers.request_json import encode_request
from .standalone_http import require_unambiguous

# Destinations, credentials, limits and retries come only from operator configuration.
_ROUTING_FIELDS = frozenset({
    "api_key", "api_base", "resource", "region", "project", "location", "azure_endpoint",
    "aws_region_name", "vertex_project", "vertex_location", "base_url", "extra_headers", "models",
    "route", "deployment", "deployment_id", "routing_tag", "team_deployment_tags", "deployments",
    "strategy", "weight", "max_parallel_requests", "rpm", "tpm", "key_env", "cooldown_seconds",
    "allowed_fails", "retry_on_429", "disable_fallbacks", "num_retries", "max_retries",
    "max_attempts", "timeout", "request_timeout", "request_timeout_s", "stream_idle_timeout_s",
    "stream_idle_timeout",
})


def refuse_operator_fields(body: dict, *, teams: bool, client_limits: bool) -> None:
    """Refuse body fields that would override operator configuration.

    Set teams if the gateway assigns clients to teams, and client_limits if it
    limits or meters each client. Callers then cannot name their own identity.
    """
    if teams and ("team_id" in body or "client_id" in body):
        raise HTTPException(400, "Team membership is configured by the gateway")
    if client_limits and "client_id" in body:
        raise HTTPException(400, "Client identity is configured by the gateway")
    if not _ROUTING_FIELDS.isdisjoint(body):
        raise HTTPException(400, "Routing is configured by the gateway operator")


async def require_supported(request: Request, path: str, body: dict, target: Target, *, pooled: bool) -> None:
    """Set pooled if the alias selects from several deployments.

    Also run this before managed storage, which can answer without the adapter.
    """
    if target.family == customer_gateway.MESSAGES:
        await _require_customer_messages(request, path, body)
    elif target.family == customer_gateway.RESPONSES:
        await _require_customer_responses(request, path, body)
    elif target.family == "azure" and path == PATH_RESPONSES:
        if body.get("store") is not False:
            raise HTTPException(400, "Azure Responses requires store=false")
        if pooled or target.replicas:
            raise HTTPException(400, "Azure Responses requires a single Azure deployment")
        if request.url.query:
            raise HTTPException(400, "Azure Responses does not accept query parameters")
    if path == PATH_RESPONSES and response_compaction.is_continuation(body):
        await require_unambiguous(request, body, "Responses")


# The encoder accepts slightly deeper nesting than the strict parser. Encoding the body
# inside these extra levels leaves every request near that limit to the parser.
_NESTED_START, _NESTED_END = b'{"":' + b"[" * 16, b"]" * 16 + b"}"


def _reencodes_exactly(raw: bytes, body: dict) -> bool:
    """Whether encoding ``body`` gives back ``raw``, which then cannot repeat a member name.

    The Anthropic SDKs send the same compact JSON that the gateway does. False means
    unknown: other spacing, escapes or number formats are also valid.
    """
    nested: object = body
    for _ in range(16):
        nested = [nested]
    try:
        encoded = encode_request({"": nested})
    except (ValueError, RecursionError):
        return False
    return (
        len(encoded) == len(_NESTED_START) + len(raw) + len(_NESTED_END)
        and encoded.startswith(raw, len(_NESTED_START))
    )


async def require_plain_messages(request: Request, body: dict, name: str) -> None:
    """Refuse beta features, which can change what a request does, and ambiguous JSON."""
    if (
        request.scope.get("query_string") or "anthropic-beta" in request.headers
        or request.headers.getlist("anthropic-version") not in ([], [anthropic_messages.DEFAULT_VERSION])
    ):
        raise HTTPException(400, f"Unsupported {name} headers or query")
    # A second parse of a long history costs more than the rest of the request.
    if not _reencodes_exactly(await request.body(), body):
        await require_unambiguous(request, body, "Messages")


async def _require_customer_messages(request: Request, path: str, body: dict) -> None:
    _require_operation(request, path, PATH_MESSAGES)
    if _asks_for_replay(request):
        raise HTTPException(400, "Unsupported customer Messages headers or query")
    await require_plain_messages(request, body, "customer Messages")


async def _require_customer_responses(request: Request, path: str, body: dict) -> None:
    _require_operation(request, path, PATH_RESPONSES)
    if request.scope.get("query_string") or body.get("store") is not False:
        raise HTTPException(400, "Customer Responses requires store=false and no query")
    if _asks_for_replay(request):
        raise HTTPException(400, "Customer Responses does not support replay")
    await require_unambiguous(request, body, "Responses")


def _require_operation(request: Request, path: str, supported: str) -> None:
    if path != supported or request.scope.get("unversioned"):
        raise HTTPException(400, "Unsupported provider operation")


def _asks_for_replay(request: Request) -> bool:
    return (
        "idempotency-key" in request.headers
        or request.headers.getlist("x-stainless-retry-count") not in ([], ["0"])
    )
