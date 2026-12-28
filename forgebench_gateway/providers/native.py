"""Dispatch requests only for explicitly supported provider and API pairs."""

import os
import re
from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass, field
from functools import lru_cache, partial
from typing import TYPE_CHECKING

import anyio

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import (
    PATH_COUNT_TOKENS,
    PATH_MESSAGES,
    PATH_RESPONSES,
    PATH_RESPONSES_COMPACT,
    PATH_RESPONSES_INPUT_TOKENS,
)
from ..gateway_core.text_pricing import NO_PRICE, PricedTextFinish
from . import (
    anthropic_chat,
    anthropic_messages,
    audio_translation,
    audio_upload,
    azure_chat,
    azure_embeddings,
    bedrock_converse,
    compatible_embeddings,
    customer_gateway,
    deepgram,
    direct_chat,
    execution,
    foundry_chat,
    google_embeddings,
    image_edits,
    images,
    json_operations,
    mistral_moderation,
    mistral_transcription,
    response_compaction,
    responses,
    speech,
    text_embeddings,
    text_rerank,
    transcription,
    unit_execution,
    vertex_chat,
    vertex_express,
)
from .cohere import send_chat as cohere_chat
from .gemini import interactions
from .gemini.chat import send_chat as gemini_chat
from .openai_chat import FAMILIES, OpenAIChatSender, replay_message

if TYPE_CHECKING:
    from .prepared_request import PreparedRequest


@dataclass(frozen=True)
class Target:
    family: str
    model: str
    key: str = field(repr=False)
    destination: tuple[tuple[str, str], ...] = field(default=(), repr=False)
    timeout: float = 300.0
    replicas: tuple["Target", ...] = field(default=(), repr=False)


@lru_cache(maxsize=3)
def _standalone_adapter(mode: str):
    return OpenAIChatSender(standalone_contract=mode)


_DeploymentSender = Callable[[Target], Awaitable]


@dataclass(frozen=True, slots=True)
class PreparedDeployment:
    """Prepared before selection. Only metered requests need a token estimate."""

    call: execution.Call | None
    send: _DeploymentSender = field(repr=False)
    input_tokens: int | None = None  # Full history, only for max_input_tokens.


@dataclass(frozen=True, slots=True)
class _TextRoute:
    """A native operation that can delay credential binding until after sizing."""

    invoke: Callable[..., Awaitable]
    prepare: Callable[
        [Target, str, dict, Mapping[str, str]], tuple[str, dict, _DeploymentSender]
    ]

    def __call__(self, *args, **kwargs) -> Awaitable:
        return self.invoke(*args, **kwargs)


def _chat_request(target, body):
    adapter = _standalone_adapter(os.environ.get("GATEWAY_RESPONSE_CONTRACT", "enforce"))
    if target.family == "openai_compatible":
        family, upstream = customer_gateway.build_request(target, body)
    else:
        family, upstream = direct_chat.chat_request(
            target.family, target.model, body, stream=body.get("stream", False)
        )
    return adapter, family, upstream


def _send_chat(request, target, body, admit, execute=execution.chat):
    adapter, family, upstream = request
    return execute(
        adapter, body, family, upstream, target.key,
        stream=body.get("stream", False), timeout=target.timeout, admit=admit,
    )


def _chat(target, path, body, headers, admit, *, execute=execution.chat):
    return _send_chat(_chat_request(target, body), target, body, admit, execute)


def _prepare_chat(target, path, body, headers):
    request = _chat_request(target, body)
    _, family, upstream = request

    def send(selected):
        return _send_chat(request, selected, body, None)

    return family.name, upstream, send


def _send_messages(target, path, body, headers, admit, upstream):
    return execution.messages(
        anthropic_messages.MESSAGES,
        path,
        upstream,
        stream=body.get("stream", False),
        model=body["model"],
        key=target.key,
        admit=admit,
        client_headers=headers,
        timeout=target.timeout,
    )


def _messages(target, path, body, headers, admit):
    return _send_messages(target, path, body, headers, admit, {**body, "model": target.model})


def _prepare_messages(target, path, body, headers):
    upstream = {**body, "model": target.model}

    def send(selected):
        return _send_messages(selected, path, body, headers, None, upstream)

    return target.family, upstream, send


def _with_destination(send, target):
    options = dict(target.destination)
    if target.family == "azure":
        # Chat and Embeddings already use their pinned paths.
        options.pop("api_version", None)
    return partial(send, **options)


async def _buffered(send, target, path, body, headers, admit, *, embedding_reuse=None):
    if target.destination:
        send = _with_destination(send, target)
    return await unit_execution.execute(
        send,
        target.family,
        path,
        body,
        model=target.model,
        key=target.key,
        timeout=target.timeout,
        admit=admit,
        embedding_reuse=embedding_reuse,
    )


async def _customer_embeddings(target, path, body, headers, admit):
    # Reject invalid inputs before reserving any client or team budget.
    send = compatible_embeddings.prepare_customer(
        body, model=target.model, key=target.key, timeout=target.timeout
    )
    return await _buffered(send, target, path, body, headers, admit)


async def _speech(target, path, body, headers, admit):
    request = speech.prepare_speech(target.family, body, model=target.model, key=target.key)

    async def send(_body, *, model, key, timeout):
        return await speech.send_prepared(request, key=key, timeout=timeout)

    return await _buffered(send, target, path, body, headers, admit)


def _translated_body(target, path, body):
    if target.family == "anthropic" and path == execution.CHAT:
        body = anthropic_chat.with_limit(body, target.model)
    if target.family == "vertex" and path == execution.CHAT:
        body = vertex_chat.with_limit(body, target.model)
    return body


def _send_translated(send, target, path, body, admit):
    if target.destination:
        send = _with_destination(send, target)
    if target.replicas:
        send = partial(send, replicas=target.replicas)
    return execution.native_request(
        send,
        path,
        target.family,
        body,
        model=target.model,
        key=target.key,
        timeout=target.timeout,
        admit=admit,
    )


def _translated(send) -> _TextRoute:
    def invoke(target, path, body, headers, admit):
        return _send_translated(send, target, path, _translated_body(target, path, body), admit)

    def prepare(target, path, body, headers):
        payload = _translated_body(target, path, body)

        def dispatch(selected):
            return _send_translated(send, selected, path, payload, None)

        return target.family, {**payload, "model": target.model}, dispatch

    return _TextRoute(invoke, prepare)


async def _interactions(target, path, body, headers, admit):
    return await interactions.send_stateless(
        body, model=target.model, key=target.key, timeout=target.timeout
    )


async def _responses_input_tokens(target, path, body, headers, admit):
    send = responses.prepare_input_tokens(
        body, model=target.model, key=target.key, timeout=target.timeout
    )
    if admit is None:
        return await send()
    call = execution.Call.from_request(
        path, body["model"], target.family, False, {**body, "model": target.model}
    )
    return await execution.execute(call, admit, send)


async def _customer_messages(target, path, body, headers, admit):
    from . import customer_messages

    send = customer_messages.prepare(body, target=target)
    if admit is None:
        return await send()
    call = execution.Call.from_request(
        path, body["model"], target.family, body.get("stream", False), {**body, "model": target.model}
    )
    return await execution.execute(call, admit, send)


def _replayable(target, path, body):
    """Normalize SDK output before admission and dispatch on supported routes."""
    if path == execution.CHAT and target.family != "openai_compatible":
        messages = body["messages"]
        if not any(message.get("role") == "assistant" for message in messages):
            return body
        direct_openai = target.family == "openai"
        return {
            **body,
            "messages": [replay_message(m, direct_openai=direct_openai) for m in messages],
        }
    if target.family not in ("openai", "azure") or path != PATH_RESPONSES:
        return body
    # Azure takes plain input items without output status or annotations.
    plain = target.family == "azure"
    if not plain:
        body = responses.without_client_metadata(body)
    return {**body, "input": responses.replay_output(body.get("input"), plain=plain)}


def _prepare_responses(target, path, body, headers, *, allow_reasoning=False):
    send = responses.prepare_stateless(
        body, family=target.family, model=target.model, allow_reasoning=allow_reasoning,
    )
    # Only estimates read this body. The prepared send holds the encoded request.
    return target.family, responses.sized_body({**body, "model": target.model}), send


async def _compacted_window(prepare, target, path, body, admit):
    if target.family != "openai" or target.destination or target.replicas:
        raise GatewayError(400, "Compacted windows require a single direct OpenAI target")
    window = prepare(body, model=target.model, key=target.key, timeout=target.timeout)
    if admit is None:
        return await window.send()
    call = execution.Call.from_request(
        path, body["model"], target.family, body.get("stream", False), window.request,
        encrypted=window.encrypted,
    )
    return await execution.execute(call, admit, window.send)


async def _responses_compact(target, path, body, headers, admit):
    return await _compacted_window(responses.prepare_compact, target, path, body, _priced(admit))


async def _responses(target, path, body, headers, admit):
    if response_compaction.is_continuation(body):
        return await _compacted_window(responses.prepare_continuation, target, path, body, admit)
    provider, upstream, send = _prepare_responses(
        target, path, _replayable(target, path, body), headers,
        allow_reasoning=not target.destination and not target.replicas,
    )
    if admit is None:
        return await send(target)
    call = execution.Call.from_request(
        path, body["model"], provider, body.get("stream", False), upstream,
        encrypted=responses.reasoning_text(upstream["input"]),
    )
    return await execution.execute(call, admit, partial(send, target))


async def _customer_responses(target, path, body, headers, admit):
    send = customer_gateway.prepare_responses(body, target=target)
    if admit is None:
        return await send()
    call = execution.Call.from_request(
        path, body["model"], target.family, body.get("stream", False), {**body, "model": target.model}
    )
    return await execution.execute(call, admit, send)


def _priced(admit):
    """Refuse a send unless admission reserved it at an exact catalog price."""
    if admit is None:
        raise GatewayError(400, NO_PRICE)

    async def admit_priced(call):
        finish = await admit(call)
        if isinstance(finish, PricedTextFinish):
            return finish
        with anyio.CancelScope(shield=True):
            await finish(execution.Outcome("failed", None, 400))
        raise GatewayError(400, NO_PRICE)

    return admit_priced


async def _azure_responses(target, path, body, headers, admit):
    if "api_version" not in dict(target.destination):
        raise GatewayError(400, "Azure Responses requires an operator-configured v1 target")
    admit = _priced(admit)

    # The Responses adapter is needed only when the operator opts in.
    from .azure_responses import prepare_responses

    body = _replayable(target, path, body)
    send = prepare_responses(body, target=target)
    call = execution.Call.from_request(
        path, body["model"], target.family, body.get("stream", False),
        {**body, "model": target.model},
    )

    return await execution.execute(call, admit, send)


_CHAT = _TextRoute(_chat, _prepare_chat)
_RESPONSES = _TextRoute(_responses, _prepare_responses)

HANDLERS = {
    ("gemini", interactions.PATH): _interactions,
    ("mistral", mistral_moderation.PATH): partial(
        _buffered, mistral_moderation.send_moderation
    ),
    **{
        (family, "/v1/embeddings"): partial(
            _buffered, partial(compatible_embeddings.send_embeddings, family)
        )
        for family in ("deepinfra", "fireworks_ai", "jina_ai", "together_ai")
    },
    ("openai", audio_upload.TRANSLATIONS): partial(
        _buffered, audio_translation.send_translation
    ),
    ("openai", "/v1/images/edits"): partial(_buffered, image_edits.send_edits),
    ("azureai", execution.CHAT): _translated(foundry_chat.send_chat),
    ("openai_compatible", execution.CHAT): _chat,
    (customer_gateway.EMBEDDINGS, "/v1/embeddings"): _customer_embeddings,
    (customer_gateway.MESSAGES, PATH_MESSAGES): _customer_messages,
    (customer_gateway.RESPONSES, PATH_RESPONSES): _customer_responses,
    ("azure", "/v1/embeddings"): partial(_buffered, azure_embeddings.send_embeddings),
    **{
        (family, "/v1/embeddings"): partial(
            _buffered, partial(google_embeddings.send_embeddings, family)
        )
        for family in ("vertex", "gemini")
    },
    ("anthropic", execution.CHAT): _translated(anthropic_chat.send_chat),
    **{
        (family, "/v1/embeddings"): partial(
            _buffered, partial(text_embeddings.send_embeddings, family)
        )
        for family in ("cohere", "voyage")
    },
    **{
        (family, "/v1/rerank"): partial(
            _buffered, partial(text_rerank.send_rerank, family)
        )
        for family in ("fireworks_ai", "jina_ai", "voyage")
    },
    ("azure", execution.CHAT): _translated(azure_chat.send_chat),
    ("azure", PATH_RESPONSES): _azure_responses,
    ("bedrock", execution.CHAT): _translated(bedrock_converse.send_chat),
    ("vertex_express", execution.CHAT): _translated(vertex_express.send_chat),
    ("vertex", execution.CHAT): _translated(vertex_chat.send_chat),
    ("bedrock_mantle", PATH_RESPONSES): _RESPONSES,
    ("mistral", audio_upload.PATH): partial(
        _buffered, mistral_transcription.send_transcription
    ),
    ("deepgram", audio_upload.PATH): partial(_buffered, deepgram.send_transcription),
    **{
        (family, audio_upload.PATH): partial(
            _buffered, partial(transcription.send_transcription, family)
        )
        for family in ("openai", "groq")
    },
    ("xai", PATH_RESPONSES): _RESPONSES,
    ("openrouter", PATH_RESPONSES): _RESPONSES,
    ("openai", PATH_RESPONSES): _RESPONSES,
    ("openai", PATH_RESPONSES_INPUT_TOKENS): _responses_input_tokens,
    ("openai", PATH_RESPONSES_COMPACT): _responses_compact,
    ("cohere", execution.CHAT): _translated(cohere_chat),
    ("gemini", execution.CHAT): _translated(gemini_chat),
    **{(family, execution.CHAT): _CHAT for family in direct_chat.FAMILIES},
    **{(family, execution.CHAT): _CHAT for family in FAMILIES},
    ("anthropic", PATH_MESSAGES): _TextRoute(_messages, _prepare_messages),
    ("anthropic", PATH_COUNT_TOKENS): _messages,
    **{
        pair: partial(_buffered, partial(json_operations.send_json, *pair))
        for pair in json_operations.ENDPOINTS
    },
    ("openai", "/v1/images/generations"): partial(_buffered, images.send_images),
    ("openai", "/v1/audio/speech"): _speech,
    ("elevenlabs", "/v1/audio/speech"): _speech,
}
PROVIDERS = frozenset(family for family, _ in HANDLERS)
PATHS = frozenset(path for _, path in HANDLERS)
_TOKEN_PATHS = frozenset({
    execution.CHAT, PATH_MESSAGES, PATH_COUNT_TOKENS, PATH_RESPONSES, PATH_RESPONSES_INPUT_TOKENS,
    PATH_RESPONSES_COMPACT,
})


def supports_target(family: str, model: str) -> bool:
    if family not in PROVIDERS or not model or model != model.strip():
        return False
    if family in (customer_gateway.EMBEDDINGS, customer_gateway.RESPONSES, customer_gateway.MESSAGES):
        return model.isprintable()
    if family == "vertex_express":
        return model in vertex_express.MODELS
    if family == "azure":
        return bool(re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}", model))
    if family == "bedrock_mantle":
        return model in responses.MANTLE_MODELS
    if family == "together_ai":
        return True  # Arbitrary operator embedding IDs, pinned IDs for chat.
    if family == "groq" and model in {"whisper-large-v3", "whisper-large-v3-turbo"}:
        return True
    # A family may also accept non-chat IDs (e.g. Mistral OCR).
    if family in direct_chat.MODELS and not any(
        f == family for f, _ in json_operations.ENDPOINTS
    ):
        return model in direct_chat.MODELS[family]
    return True


# SDKs may serialize omitted Chat options as null. Keep unknown keys visible
# to strict adapters and preserve nested nulls in messages and tool schemas.
_NULLABLE_CHAT_OPTIONS = frozenset({
    "audio", "frequency_penalty", "logit_bias", "logprobs", "max_completion_tokens",
    "max_tokens", "metadata", "modalities", "n", "parallel_tool_calls", "prediction",
    "presence_penalty", "prompt_cache_key", "prompt_cache_retention", "reasoning_effort",
    "response_format", "safety_identifier", "seed", "service_tier", "stop", "store",
    "stream", "stream_options", "temperature", "tool_choice", "tools", "top_logprobs",
    "top_p", "user", "verbosity", "web_search_options",
})


def _omit_null_options(target, path, body):
    if path != execution.CHAT or target.family == "openai_compatible" or None not in body.values():
        return body
    return {k: v for k, v in body.items() if v is not None or k not in _NULLABLE_CHAT_OPTIONS}


def _validated_handler(target, path, body, admit, unit_admit):
    # Search may incur per-query charges even without web_search_options.
    # Neither admission contract can reserve or settle these charges.
    if (
        target.family == "openai"
        and target.model in direct_chat.OPENAI_SEARCH_MODELS
        and (path != execution.CHAT or admit is not None or unit_admit is not None)
    ):
        raise GatewayError(400, "Search requires unbudgeted standalone chat")
    if target.replicas and (target.family != "azure" or path != execution.CHAT):
        raise GatewayError(400, "Ordered replicas require Azure chat")
    handler = HANDLERS.get((target.family, path))
    if handler is None:
        raise GatewayError(400, "Unsupported provider operation")
    if path == interactions.PATH and (admit is not None or unit_admit is not None):
        raise GatewayError(400, "Interactions settlement is unavailable")
    if path in (execution.CHAT, PATH_MESSAGES, PATH_COUNT_TOKENS):
        messages = body.get("messages")
        if (
            not isinstance(messages, list)
            or not messages
            or not all(isinstance(m, dict) for m in messages)
        ):
            raise GatewayError(400, "Expected messages")
    stream = body.get("stream", False)
    if type(stream) is not bool or (
        stream
        and path
        not in (execution.CHAT, PATH_MESSAGES, PATH_RESPONSES, interactions.PATH)
    ):
        raise GatewayError(400, "Invalid stream option")
    if path in _TOKEN_PATHS and admit is None and unit_admit is not None:
        raise GatewayError(400, "Operation requires token admission")
    return handler


def _text_content(content, *, messages=False) -> bool:
    if isinstance(content, str) or content is None:
        return True
    if not isinstance(content, list):
        return False
    for part in content:
        if not isinstance(part, dict):
            return False
        kind = part.get("type")
        if kind == "text" and isinstance(part.get("text"), str):
            continue
        if messages and kind == "tool_use":
            continue
        if messages and kind == "tool_result" and _text_content(part.get("content")):
            continue
        return False
    return True


def _text_deployment_request(path, body) -> bool:
    # Some admission views deliberately omit media. Inspect the protocol
    # fields before conversion, without treating arbitrary tool schemas as input.
    if body.get("modalities") not in (None, ["text"]) or body.get("audio") is not None:
        return False
    if path == PATH_RESPONSES:
        return isinstance(body.get("instructions", ""), str) and responses.is_text_input(
            body.get("input"), allow_output_parts=True,
        ) and not responses.images(body)
    if path == PATH_MESSAGES and not _text_content(body.get("system")):
        return False
    return all(
        message.get("audio") is None and _text_content(message.get("content"), messages=path == PATH_MESSAGES)
        for message in body["messages"]
    )


def prepare_deployment(
    target: Target, path: str, body: dict, headers: Mapping[str, str],
    admit: execution.Admit | None, unit_admit: unit_execution.UnitAdmit | None,
    *, tpm_limited: bool = True, input_limited: bool = False,
    check_upstream: Callable[[dict, dict], None] | None = None,
) -> PreparedDeployment:
    """Validate before selection and size at most once for TPM and admission.

    ``check_upstream`` compares the request with the one built for the provider.
    """
    limited = tpm_limited or input_limited
    body = _omit_null_options(target, path, body)
    handler = _validated_handler(target, path, body, admit, unit_admit)
    body = _replayable(target, path, body)
    if not isinstance(handler, _TextRoute) or (limited and not _text_deployment_request(path, body)):
        raise GatewayError(
            400, "Deployment TPM and max_input_tokens support only text Chat, Messages and Responses requests",
        )
    provider, upstream, send = handler.prepare(target, path, body, headers)
    if check_upstream is not None:
        check_upstream(body, upstream)
    if not limited and admit is None:
        return PreparedDeployment(None, send)
    try:
        call = execution.Call.from_request(path, body["model"], provider, body.get("stream", False), upstream)
        input_tokens = execution.full_input_tokens(call, upstream) if input_limited else None
    except (TypeError, ValueError, RecursionError, OverflowError) as exc:
        message = "Cannot estimate this request"
        if limited:
            message = "Deployment TPM and max_input_tokens cannot estimate this request"
        raise GatewayError(400, message) from exc

    if admit is None:
        return PreparedDeployment(call, send, input_tokens)

    def admitted(selected):
        return execution.execute(call, admit, partial(send, selected))

    return PreparedDeployment(call, admitted, input_tokens)


async def invoke(
    target: Target,
    path: str,
    body: dict,
    headers,
    admit: execution.Admit | None,
    unit_admit: unit_execution.UnitAdmit | None = None,
    *,
    chat_execute=None,
    embedding_reuse=None,
):
    body = _omit_null_options(target, path, body)
    handler = _validated_handler(target, path, body, admit, unit_admit)
    if path in _TOKEN_PATHS:
        if path == execution.CHAT:
            body = _replayable(target, path, body)
        if chat_execute is not None and path == execution.CHAT:
            return await handler(target, path, body, headers, admit, execute=chat_execute)
        return await handler(target, path, body, headers, admit)
    if unit_admit is None and admit is not None:
        raise GatewayError(400, "Operation requires unit-specific admission")
    if embedding_reuse is not None and target.family == "openai" and path == "/v1/embeddings" and not target.destination:
        return await handler(target, path, body, headers, unit_admit, embedding_reuse=embedding_reuse)
    return await handler(target, path, body, headers, unit_admit)


async def invoke_prepared(target: Target, request: "PreparedRequest", headers, admit: execution.Admit | None):
    """Send a request that RequestEngine accepted for this target. It needs no further checks."""
    if request.call.path == PATH_MESSAGES:
        return await execution.prepared_messages(
            anthropic_messages.MESSAGES, request, target.key,
            client_headers=headers, timeout=target.timeout, admit=admit,
        )
    adapter = _standalone_adapter(os.environ.get("GATEWAY_RESPONSE_CONTRACT", "enforce"))
    return await execution.prepared_chat(
        adapter, request, FAMILIES[target.family], target.key, timeout=target.timeout, admit=admit,
    )
