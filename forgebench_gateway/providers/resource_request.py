"""Shared HTTP constraints for OpenAI resources and input counting."""

from starlette.requests import Request
from starlette.routing import Match

from ..gateway_core.results import PATH_RESPONSES_INPUT_TOKENS

RESPONSE_RESOURCE = "/v1/responses/{response_id}"


def response_resource_routes(router, *, reserved=(PATH_RESPONSES_INPUT_TOKENS,), **options):
    """Keep reserved operations from matching as IDs, even for wrong verbs and mounted routers."""
    names = frozenset(path.rsplit("/", 1)[1] for path in reserved)

    class ResponseResourceRoute(router.route_class):
        def matches(self, scope):
            match, child = super().matches(scope)
            if match is not Match.NONE and child["path_params"]["response_id"] in names:
                return Match.NONE, {}
            return match, child

    def register(endpoint):
        for verb, summary in (("DELETE", "Delete"), ("GET", "Retrieve")):
            router.add_api_route(
                RESPONSE_RESOURCE, endpoint, methods=[verb], route_class_override=ResponseResourceRoute,
                summary=f"{summary} a stored foreground response", **options,
            )
        return endpoint

    return register


_RETRY_COUNT = b"x-stainless-retry-count"
_FORBIDDEN_HEADERS = frozenset({
    b"openai-organization", b"openai-project", b"openai-beta", b"openai-api-key",
    b"x-api-key", b"x-openai-api-key",
    b"x-model", b"x-provider", b"x-route", b"x-deployment",
    b"x-forgebench-application", b"x-forgebench-device-id", b"x-forgebench-harness",
    b"x-forgebench-fallback-models", b"x-forgebench-fallbacks", b"x-forgebench-funding",
    b"x-forgebench-gateway-key", b"x-forgebench-model", b"x-forgebench-profile", b"x-forgebench-project",
    b"x-forgebench-paid-fallback-max-usd", b"x-forgebench-provider-key",
    b"x-forgebench-requested-model", b"x-forgebench-route", b"x-forgebench-smart-routing",
    b"x-forgebench-task",
})


def require_first_send(request: Request) -> None:
    """Refuse a write marked as a retry. A first send carries no count or exactly one zero."""
    counts = [
        value for name, value in request.headers.raw
        if name.lower().replace(b"_", b"-") == _RETRY_COUNT
    ]
    if counts not in ([], [b"0"]):
        raise ValueError("A managed write cannot be retried")


def validate_headers(request: Request, *, create: bool, listing: bool = False) -> None:
    """Refuse caller-controlled routing and replay options on the managed route."""
    if not listing and request.scope.get("query_string"):
        raise ValueError("Managed resources do not accept query parameters")
    if create:
        require_first_send(request)
    seen = set()
    for raw_name, value in request.headers.raw:
        name = raw_name.lower().replace(b"_", b"-")
        if name in _FORBIDDEN_HEADERS or name.startswith(b"x-litellm-") or b"idempotency" in name:
            raise ValueError("Unsupported managed resource header")
        if (name == b"authorization" or name.startswith((b"openai-", b"x-forgebench-"))) and (
            name in seen or b"," in value
        ):
            raise ValueError("Ambiguous managed resource header")
        seen.add(name)


_COUNT_OVERRIDE_HEADERS = (_FORBIDDEN_HEADERS - {b"x-api-key"}) | {
    b"x-client-id", b"x-team-id", b"extra-headers", b"x-extra-headers",
}
_COUNT_OVERRIDE_PREFIXES = (b"openai-", b"x-openai-", b"x-forgebench-", b"x-litellm-")


def validate_input_tokens_headers(request: Request) -> None:
    """Refuse header overrides while accepting the gateway's own credentials.

    Compaction has the same constraints: one credential, no routing and no replay.
    It is billable, so its caller must also apply require_first_send.
    """
    if request.scope.get("query_string"):
        raise ValueError("Input token counting does not accept query parameters")
    credential_seen = False
    for raw_name, value in request.headers.raw:
        name = raw_name.lower().replace(b"_", b"-")
        if (
            name in _COUNT_OVERRIDE_HEADERS
            or name.startswith(_COUNT_OVERRIDE_PREFIXES)
            or b"idempotency" in name
        ):
            raise ValueError("Unsupported input token count header")
        if name in (b"authorization", b"x-api-key"):
            if credential_seen or name != raw_name.lower() or b"," in value:
                raise ValueError("Ambiguous gateway credential")
            credential_seen = True
