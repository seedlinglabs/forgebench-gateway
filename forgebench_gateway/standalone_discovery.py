"""Model and key discovery endpoints for the standalone gateway.

Every answer comes from startup configuration and the caller's grants, never from a provider.
"""

from __future__ import annotations

import re
from collections.abc import Awaitable, Callable, Container, Mapping, Set
from functools import cache

from fastapi import Depends, FastAPI, HTTPException, Request
from fastapi.responses import JSONResponse, RedirectResponse, Response
from starlette.datastructures import QueryParams

from .gateway_core.access_policy import AccessPolicy
from .gateway_core.client_keys import ClientAccess
from .provider_snapshot import read_snapshot
from .providers import customer_gateway, direct_chat, execution, google_embeddings
from .providers.native import Target
from .standalone_admission import RequestAdmission
from .standalone_config import Route, destinations


MODELS_PATH = "/v1/models"
MODEL_PATH = MODELS_PATH + "/{model_id:path}"
MODEL_INFO_PATH = "/v1/model/info"
MODEL_GROUP_INFO_PATH = "/v1/model_group/info"
CHAT_PARAMS_PATH = "/v1/utils/supported_openai_params"
KEY_INFO_PATH = "/v1/key/info"
# These require the same operation grant as the listing.
DETAIL_PATHS = frozenset({MODEL_PATH, MODEL_INFO_PATH, MODEL_GROUP_INFO_PATH, CHAT_PARAMS_PATH})

Authenticate = Callable[[Request], Awaitable[ClientAccess | None]]
AliasCheck = Callable[[ClientAccess | None, str], bool]
TokenRates = Callable[[ClientAccess | None, str], Mapping[str, float]]
# LiteLLM model groups carry these two rates. Cache rates appear in model info only.
_GROUP_RATES = ("input_cost_per_token", "output_cost_per_token")

# Mode names from LiteLLM's model_prices_and_context_window.json, plus "messages".
# These families have one native operation whatever the model is called.
_FAMILY_MODES = {
    customer_gateway.EMBEDDINGS: "embedding",
    customer_gateway.RESPONSES: "responses",
    customer_gateway.MESSAGES: "messages",
    "bedrock_mantle": "responses",
    "deepgram": "audio_transcription",
    "deepinfra": "embedding",
    "elevenlabs": "audio_speech",
}
# Azure deployment names are operator-defined. Only infer a mode from a known
# model identifier in a provider's own namespace.
_MODEL_MODES = {
    family: tuple((re.compile(pattern), mode) for pattern, mode in modes)
    for family, modes in {
        "openai": (
            (r"text-embedding-.+", "embedding"),
            (r"gpt-image-.+|chatgpt-image-latest|dall-e-[23]", "image_generation"),
            (r"tts-1(?:-.+)?|gpt-4o-mini-tts(?:-.+)?", "audio_speech"),
            (r"whisper-1|gpt-transcribe|gpt-4o-(?:mini-)?transcribe(?:-.+)?", "audio_transcription"),
            (r"omni-moderation-.+", "moderation"),
        ),
        "fireworks_ai": (
            (r"nomic-ai/nomic-embed-text-v1(?:\.5)?|thenlper/gte-(?:base|large)|WhereIsAI/UAE-Large-V1", "embedding"),
            (r"accounts/fireworks/models/qwen3-embedding-(?:0p6|4|8)b", "embedding"),
            (r"(?:accounts/fireworks/models|fireworks)/qwen3-reranker-(?:0p6|4|8)b", "rerank"),
        ),
        "groq": ((r"whisper-large-v3(?:-turbo)?", "audio_transcription"),),
        "cohere": (
            (r"embed-(?:(?:english|multilingual)-(?:light-)?)?v[0-9]+\.[0-9]+", "embedding"),
            (r"rerank-(?:(?:english|multilingual)-)?v[0-9]+\.[0-9]+(?:-fast|-pro)?", "rerank"),
        ),
        "jina_ai": ((r"jina-embeddings-.+", "embedding"), (r"jina-reranker-.+", "rerank")),
        "mistral": (
            (r"(?:mistral|codestral)-embed(?:-.+)?", "embedding"),
            (r"mistral-moderation-.+", "moderation"),
            (r"mistral-ocr-.+", "ocr"),
            (r"voxtral-mini-(?:2602|latest)", "audio_transcription"),
        ),
        "together_ai": (
            (r"(?:BAAI|baai)/bge-(?:(?:base|large)-en-v1\.5|m3)", "embedding"),
        ),
        "voyage": ((r"voyage-.+", "embedding"), (r"rerank-.+", "rerank")),
    }.items()
}


@cache
def _responses_models() -> frozenset[str]:
    # Pro and Codex names alone do not determine the supported API.
    rows = read_snapshot().get("providers", {}).get("openai", {})
    return frozenset(model for model, row in rows.items() if row.get("mode") == "responses")


def non_chat_mode(target: Target) -> str | None:
    """Return a specific non-Chat operation only for a recognized target."""
    if mode := _FAMILY_MODES.get(target.family):
        return mode
    if target.family in ("gemini", "vertex") and google_embeddings.EMBEDDING_MODEL.fullmatch(target.model):
        return "embedding"
    if target.family == "openai" and target.model in _responses_models():
        return "responses"
    patterns = _MODEL_MODES.get(target.family, ())
    return next((mode for pattern, mode in patterns if pattern.fullmatch(target.model)), None)


def shared_chat_params(
    routes: Mapping[str, Route], admission: RequestAdmission,
    withheld_params: Callable[[str], frozenset[str]], alias: str,
) -> frozenset[str]:
    """Require every possible destination to admit ordinary text Chat."""
    from .providers import chat_parameters

    if admission.units_only:
        raise HTTPException(400, "Operation requires token admission")
    contracts = []
    for target in destinations(routes[alias]):
        if (
            admission.token_hook is not None and target.family == "openai"
            and target.model in direct_chat.OPENAI_SEARCH_MODELS
        ):
            raise HTTPException(400, "Search requires unbudgeted standalone chat")
        # Some Chat encoders accept arbitrary IDs, including embedding models.
        options = None if non_chat_mode(target) else chat_parameters.supported_params(target)
        if options is None:
            raise HTTPException(400, "Native Chat parameters unavailable for this model")
        contracts.append(options)
    return frozenset.intersection(*contracts) - withheld_params(alias)


def _alias_mode(targets: tuple[Target, ...]) -> str | None:
    """The operation an alias serves instead of Chat, if every destination is known to agree."""
    modes = {non_chat_mode(target) for target in targets}
    return modes.pop() if len(modes) == 1 else None


def _model_entry(alias: str, route: Route) -> dict[str, str | int]:
    # Strict SDK validation requires an integer even for an undated alias.
    targets = destinations(route)
    entry = {"id": alias, "object": "model", "owned_by": targets[0].family, "created": 0}
    # LiteLLM's agent launchers offer every alias without a mode as a Chat model.
    if (mode := _alias_mode(targets)) is not None:
        entry["mode"] = mode
    return entry


class ModelNotConfigured(HTTPException):
    """The same refusal for an unknown alias and one outside the caller's grants."""

    def __init__(self, headers: Mapping[str, str] | None = None) -> None:
        super().__init__(404, "Model is not configured", headers=headers)


def wants_anthropic(request: Request) -> bool:
    return "anthropic-version" in request.headers


def _anthropic_model_entry(alias: str) -> dict[str, str | None]:
    # Discovery describes configured aliases. Upstream retirement dates and limits are unknown.
    return {
        "type": "model", "id": alias, "display_name": alias, "lifecycle": "active",
        "created_at": "1970-01-01T00:00:00Z", "max_input_tokens": None, "max_tokens": None,
    }


def _single_param(query: QueryParams, name: str) -> str | None:
    values = query.getlist(name)
    if len(values) > 1:
        raise HTTPException(400, f"Expected a single {name}")
    return values[0] if values else None


def _anthropic_model_page(
    query: QueryParams, granted: list[str], listable: Callable[[str], bool],
) -> dict:
    """Return the page of listable aliases next to the cursor, in configuration order.

    Cursors resolve against every granted alias, so one that starts cooling between
    pages stays valid. Unknown and ungranted cursors get the same refusal.
    """
    after, before = _single_param(query, "after_id"), _single_param(query, "before_id")
    if after is not None and before is not None:
        raise HTTPException(400, "Expected either after_id or before_id")
    cursor = after if after is not None else before
    if cursor is not None:
        try:
            position = granted.index(cursor)
        except ValueError:
            raise HTTPException(400, "Unknown pagination cursor") from None
        granted = granted[:position] if after is None else granted[position + 1:]
    lifecycle = query.getlist("lifecycle[]") + query.getlist("lifecycle")
    if len(lifecycle) > 3 or any(stage not in {"active", "deprecated", "retired"} for stage in lifecycle):
        raise HTTPException(400, "Invalid lifecycle filter")
    if lifecycle and "active" not in lifecycle:
        granted = []
    aliases = [alias for alias in granted if listable(alias)]

    limit = _single_param(query, "limit")
    if limit is None:
        size = 20
    elif re.fullmatch(r"[1-9][0-9]{0,2}|1000", limit):
        size = int(limit)
    else:
        raise HTTPException(400, "Expected a limit from 1 to 1000")
    page = aliases[:size] if before is None else aliases[-size:]
    return {
        "data": [_anthropic_model_entry(alias) for alias in page],
        "has_more": len(page) < len(aliases),
        "first_id": page[0] if page else None,
        "last_id": page[-1] if page else None,
    }


def install_list(
    app: FastAPI, authenticate: Authenticate, routes: Mapping[str, Route],
    policy: AccessPolicy, all_cooling: AliasCheck,
) -> None:
    @app.get(MODELS_PATH)
    async def models(
        request: Request, response: Response, healthy_only: bool = False,
        access: ClientAccess | None = Depends(authenticate),
    ):
        """List granted aliases, optionally excluding pools with all replicas in cooldown.

        An anthropic-version header selects Anthropic format and pagination for the same aliases.
        """
        response.headers["Cache-Control"] = "private, no-store"
        granted = [alias for alias in routes if policy.model_allowed(access, alias)]

        def listable(alias: str) -> bool:
            return not (healthy_only and all_cooling(access, alias))

        if wants_anthropic(request):
            return _anthropic_model_page(request.query_params, granted, listable)
        return {
            "object": "list",
            "data": [_model_entry(alias, routes[alias]) for alias in granted if listable(alias)],
        }


def install_key_info(
    app: FastAPI, authenticate: Authenticate, routes: Mapping[str, Route],
    policy: AccessPolicy, operations: Set[str], members: Container[str] | None,
) -> None:
    """Describe the caller's own grants. With members, only those client IDs may ask."""
    listed_operations = sorted(operations)

    @app.get(KEY_INFO_PATH)
    async def key_info(request: Request):
        access = await authenticate(request)
        if members is not None and access.client_id not in members:
            raise HTTPException(403, "Gateway team membership unavailable")
        if request.scope.get("query_string"):
            raise HTTPException(400, "Key info does not accept query parameters")
        async for chunk in request.stream():
            if chunk:
                raise HTTPException(400, "Key info does not accept a request body")
        aliases = []
        if policy.operation_refusal(access, MODELS_PATH) is None:
            aliases = sorted(alias for alias in routes if policy.model_allowed(access, alias))
        return JSONResponse(
            {"info": {
                "models": aliases,
                "operations": [
                    path for path in listed_operations if policy.operation_refusal(access, path) is None
                ],
            }},
            headers={"Cache-Control": "private, no-store"},
        )

    # Refuse path selectors and suppress redirects that would echo a query.
    @app.get(KEY_INFO_PATH + "/{extra:path}", include_in_schema=False)
    async def key_info_subpath():
        raise HTTPException(404, "Not Found")


def install_details(
    app: FastAPI, authenticate: Authenticate, routes: Mapping[str, Route],
    policy: AccessPolicy, chat_params: Callable[[str], frozenset[str]], token_rates: TokenRates,
) -> None:
    """Install after the inference routes so their requests never scan these patterns."""

    def chat_options(alias: str) -> frozenset[str] | None:
        """Keep non-Chat aliases visible without advertising Chat options or token rates."""
        try:
            return chat_params(alias)
        except HTTPException as exc:
            if exc.status_code != 400:
                raise
            return None

    @app.get(CHAT_PARAMS_PATH)
    async def supported_openai_params(request: Request):
        """Describe native text Chat options shared by all destinations of one permitted alias."""
        access = await authenticate(request)
        if refusal := policy.member_refusal(access, execution.CHAT):
            raise HTTPException(403, refusal)
        model = request.query_params.get("model", "")
        if len(request.query_params.multi_items()) != 1 or not model.strip():
            raise HTTPException(400, "Expected one model alias")
        if model not in routes or not policy.model_allowed(access, model):
            raise ModelNotConfigured()
        options = chat_params(model)
        return JSONResponse(
            {"supported_openai_params": sorted(options)},
            headers={"Cache-Control": "private, no-store"},
        )

    @app.get(MODEL_INFO_PATH)
    async def model_info(request: Request):
        """List the caller's aliases without publishing upstream deployment data."""
        access = await authenticate(request)
        query = request.query_params.multi_items()
        if query and (len(query) != 1 or query[0][0] != "litellm_model_id" or not query[0][1].strip()):
            raise HTTPException(400, "Expected a single litellm_model_id alias")
        async for chunk in request.stream():
            if chunk:
                raise HTTPException(400, "Model info does not accept a request body")
        aliases = (query[0][1],) if query else routes
        can_discover_chat = policy.member_refusal(access, execution.CHAT) is None
        entries = []
        for alias in aliases:
            if alias not in routes or not policy.model_allowed(access, alias):
                continue
            rates = token_rates(access, alias) if can_discover_chat else {}
            if rates and chat_options(alias) is None:
                rates = {}
            # The gateway address and every credential belong to the operator.
            # Construct the response from public names only, even for shared tokens.
            entries.append({
                "model_name": alias,
                "litellm_params": {"model": alias},
                "model_info": {"id": alias, "db_model": False, **rates},
            })
        if query and not entries:
            raise ModelNotConfigured({"Cache-Control": "private, no-store"})
        return JSONResponse({"data": entries}, headers={"Cache-Control": "private, no-store"})

    @app.get(MODEL_GROUP_INFO_PATH)
    async def model_group_info(request: Request):
        """List public model groups with the Chat options available to the caller."""
        access = await authenticate(request)
        query = request.query_params.multi_items()
        if query and (len(query) != 1 or query[0][0] != "model_group" or not query[0][1].strip()):
            raise HTTPException(400, "Expected a single model_group alias")
        async for chunk in request.stream():
            if chunk:
                raise HTTPException(400, "Model group info does not accept a request body")

        aliases = (query[0][1],) if query else routes
        can_discover_chat = policy.member_refusal(access, execution.CHAT) is None
        entries = []
        for alias in aliases:
            route = routes.get(alias)
            if route is None or not policy.model_allowed(access, alias):
                continue
            targets = destinations(route)
            providers = sorted({target.family for target in targets})
            options = chat_options(alias) if can_discover_chat else None
            entry = {
                "model_group": alias,
                "providers": providers,
                "supported_openai_params": sorted(options) if options is not None else [],
            }
            if options is not None:
                entry["mode"] = "chat"
                rates = token_rates(access, alias)
                entry.update({name: rates[name] for name in _GROUP_RATES if name in rates})
            else:
                # A customer's Chat relay has a fixed mode, but its supported parameters are opaque.
                mode = "chat" if providers == ["openai_compatible"] else _alias_mode(targets)
                if mode is not None:
                    entry["mode"] = mode
            entries.append(entry)

        return JSONResponse({"data": entries}, headers={"Cache-Control": "private, no-store"})

    @app.get(MODEL_PATH)
    async def retrieve_model(request: Request, model_id: str):
        if not model_id:
            # Preserve the listing's trailing-slash redirect.
            return RedirectResponse(str(request.url.replace(path=request.url.path.rstrip("/"))))
        access = await authenticate(request)
        route = routes.get(model_id)
        if route is None or not policy.model_allowed(access, model_id):
            raise ModelNotConfigured()
        if wants_anthropic(request):
            return JSONResponse(
                _anthropic_model_entry(model_id), headers={"Cache-Control": "private, no-store"},
            )
        return _model_entry(model_id, route)
