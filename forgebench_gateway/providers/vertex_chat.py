"""Vertex AI Gemini and partner chat with an operator-selected location and access token."""

import re
from typing import Any

from ..gateway_core.errors import GatewayError
from ..gateway_core.results import GatewayCompletion, GatewayStream
from . import anthropic_chat, anthropic_messages, azure_chat, foundry_chat, transport
from .cloud_messages import cloud_messages_body
from .gemini.chat import _MODEL, _decode, _encode
from .gemini.stream import GeminiStream

_PROJECT = re.compile(r"(?:[a-z][a-z0-9-]{4,28}[a-z0-9]|[1-9][0-9]{0,18})")
_REGION = re.compile(r"[a-z]+-[a-z]+[1-9][0-9]*")


# Exact chat IDs from the pinned LiteLLM 1.105.1 map. Keep revisions in
# publisher URLs and publisher-qualified Model Garden IDs in OpenAPI JSON.
# Wire defaults, also used before admission. LiteLLM falls back to 4096 for
# revision IDs. Keep bare Sonnet 4.6 at the Vertex map's 64000 rather than
# inheriting the generic Anthropic entry's 128000.
_CLAUDE_LIMITS = {
    "claude-fable-5": 128000,
    "claude-fable-5-1": 128000,
    "claude-fable-5-1@default": 4096,
    "claude-fable-5@default": 4096,
    "claude-haiku-4-5": 64000,
    "claude-haiku-4-5@20251001": 4096,
    "claude-opus-4-5": 64000,
    "claude-opus-4-5@20251101": 4096,
    "claude-opus-4-6": 128000,
    "claude-opus-4-6@default": 4096,
    "claude-opus-4-7": 128000,
    "claude-opus-4-7@default": 4096,
    "claude-opus-4-8": 128000,
    "claude-opus-4-8@default": 4096,
    "claude-opus-5": 128000,
    "claude-opus-5-5": 128000,
    "claude-opus-5-5@default": 4096,
    "claude-opus-5@default": 4096,
    "claude-sonnet-4-6": 64000,
    "claude-sonnet-4-6@default": 4096,
    "claude-sonnet-5": 128000,
    "claude-sonnet-5-5": 128000,
    "claude-sonnet-5-5@default": 4096,
    "claude-sonnet-5@default": 4096,
}
_CLAUDE_SAMPLING = {
    "claude-haiku-4-5",
    "claude-opus-4-5",
    "claude-opus-4-6",
    "claude-sonnet-4-6",
}
_MISTRAL = {
    "codestral-2",
    "codestral-2@001",
    "codestral@2405",
    "codestral@latest",
    "mistral-large@2407",
    "mistral-large@latest",
    "mistral-medium-3",
    "mistral-medium-3@001",
    "mistral-small-2503",
    "mistral-small-2503@001",
    "mistralai/codestral-2",
    "mistralai/codestral-2@001",
    "mistralai/mistral-medium-3",
    "mistralai/mistral-medium-3@001",
}
_OPENAPI = {
    "deepseek-ai/deepseek-r1-0528-maas",
    "deepseek-ai/deepseek-v3.1-maas",
    "deepseek-ai/deepseek-v3.2-maas",
    "google/gemma-4-26b-a4b-it-maas",
    "meta/llama-3.3-70b-instruct-maas",
    "meta/llama-4-maverick-17b-128e-instruct-maas",
    "meta/llama-4-scout-17b-16e-instruct-maas",
    "minimaxai/minimax-m2-maas",
    "moonshotai/kimi-k2-thinking-maas",
    "openai/gpt-oss-120b-maas",
    "openai/gpt-oss-20b-maas",
    "qwen/qwen3-235b-a22b-instruct-2507-maas",
    "qwen/qwen3-coder-480b-a35b-instruct-maas",
    "qwen/qwen3-next-80b-a3b-instruct-maas",
    "qwen/qwen3-next-80b-a3b-thinking-maas",
    "xai/grok-4.1-fast-non-reasoning",
    "xai/grok-4.1-fast-reasoning",
    "xai/grok-4.20-non-reasoning",
    "xai/grok-4.20-reasoning",
    "xai/grok-4.3",
    "xai/grok-4.6",
    "xai/grok-4.7",
    "zai-org/glm-4.7-maas",
    "zai-org/glm-5-maas",
    "zai-org/glm-5.2-maas",
}

# Explicit global buffered and streaming requests verified against LiteLLM 1.105.1.
# Never change an operator-selected region to follow a reference redirect.
_OPENAPI_GLOBAL = {
    "deepseek-ai/deepseek-v3.2-maas",
    "google/gemma-4-26b-a4b-it-maas",
    "qwen/qwen3-235b-a22b-instruct-2507-maas",
    "qwen/qwen3-coder-480b-a35b-instruct-maas",
    "qwen/qwen3-next-80b-a3b-instruct-maas",
    "qwen/qwen3-next-80b-a3b-thinking-maas",
    "zai-org/glm-4.7-maas",
    "zai-org/glm-5-maas",
    "zai-org/glm-5.2-maas",
}

# Qualified aliases use the same verified regional resources as their bare
# counterparts. Strip the publisher once when building the path below.
_MISTRAL_STREAM = {
    "mistralai/codestral-2",
    "mistralai/codestral-2@001",
    "mistralai/mistral-medium-3",
    "mistralai/mistral-medium-3@001",
    "codestral-2",
    "codestral-2@001",
    "codestral@2405",
    "codestral@latest",
    "mistral-large@2407",
    "mistral-large@latest",
    "mistral-medium-3",
    "mistral-medium-3@001",
    "mistral-small-2503",
    "mistral-small-2503@001",
}

# Regional OpenAPI SSE requests verified with LiteLLM 1.105.1 and usage
# enabled. Other IDs redirected to global or lacked a verified stream route.
_OPENAPI_STREAM = {
    "deepseek-ai/deepseek-r1-0528-maas",
    "deepseek-ai/deepseek-v3.1-maas",
    "meta/llama-3.3-70b-instruct-maas",
    "meta/llama-4-maverick-17b-128e-instruct-maas",
    "meta/llama-4-scout-17b-16e-instruct-maas",
    "minimaxai/minimax-m2-maas",
    "moonshotai/kimi-k2-thinking-maas",
    "openai/gpt-oss-120b-maas",
    "openai/gpt-oss-20b-maas",
}


# LiteLLM 1.105.1 vertex_ai entries with both supports_function_calling
# and supports_tool_choice, verified on both regional OpenAPI routes.
_OPENAPI_TOOLS = {
    "deepseek-ai/deepseek-r1-0528-maas",
    "deepseek-ai/deepseek-v3.1-maas",
    "meta/llama-3.3-70b-instruct-maas",
    "meta/llama-4-maverick-17b-128e-instruct-maas",
    "meta/llama-4-scout-17b-16e-instruct-maas",
    "minimaxai/minimax-m2-maas",
    "moonshotai/kimi-k2-thinking-maas",
}


def _encode_partner_tools(body, model, stream):
    invalid = GatewayError(400, "Unsupported Vertex partner function request")
    if model not in _OPENAPI_TOOLS or not body.get("tools"):
        raise invalid
    foundry_chat._validate_sampling_and_stream_options(body, stream)
    try:
        # Shared OpenAI function validation, null assistant content removal
        # and mandatory stream usage. Keep Vertex's narrower message surface.
        content = azure_chat._encode(body, model, stream)
    except GatewayError as exc:
        raise invalid from exc
    for tool in body["tools"]:
        function = tool["function"]
        if (
            tool.keys() != {"type", "function"}
            or function.keys() - {"name", "description", "parameters"}
            or not isinstance(function.get("description", ""), str)
        ):
            raise invalid
    for message in body["messages"]:
        allowed = {"role", "content"}
        if message["role"] == "assistant":
            allowed.add("tool_calls")
            for call in message.get("tool_calls", []):
                if (
                    call.keys() != {"id", "type", "function"}
                    or call["function"].keys() != {"name", "arguments"}
                    or not call["function"]["name"].strip()
                ):
                    raise invalid
        elif message["role"] == "tool":
            allowed.add("tool_call_id")
        elif message["role"] not in ("user", "system"):
            raise invalid
        if message.keys() - allowed:
            raise invalid
    return content


def with_limit(body, model):
    """Apply Vertex Claude defaults and sampling rules before admission or direct send."""
    if not isinstance(model, str) or model not in _CLAUDE_LIMITS:
        return body
    if model.partition("@")[0] not in _CLAUDE_SAMPLING and (
        "top_p" in body or body.get("temperature", 1) != 1
    ):
        raise GatewayError(400, "Unsupported Vertex Claude sampling parameters")
    if not {"max_tokens", "max_completion_tokens"} & body.keys():
        return {**body, "max_tokens": _CLAUDE_LIMITS[model]}
    return body


def supports_global(model: str) -> bool:
    return isinstance(model, str) and model in _CLAUDE_LIMITS


def supports_global_chat(model: str) -> bool:
    # The global OpenAPI endpoint supports additional Chat models.
    return supports_global(model) or (
        isinstance(model, str) and model in _OPENAPI_GLOBAL
    )


def _base(project: str, location: str, model: str) -> str:
    if not isinstance(project, str) or not _PROJECT.fullmatch(project):
        raise GatewayError(400, "Invalid Vertex project")
    if location == "global" and supports_global_chat(model):
        return (
            f"https://aiplatform.googleapis.com/v1/projects/{project}/locations/global"
        )
    if (
        not isinstance(location, str)
        or len(location + "-aiplatform") > 63
        or not _REGION.fullmatch(location)
    ):
        raise GatewayError(400, "Invalid Vertex region")
    return (
        f"https://{location}-aiplatform.googleapis.com/v1/projects/{project}"
        f"/locations/{location}"
    )


def _claude_content(body, model):
    try:
        request = anthropic_chat._request(
            with_limit(body, model), model.partition("@")[0]
        )
        data = cloud_messages_body(
            "vertex_ai",
            request,
            supports_mid_conversation_system=False,
            supports_cache_ttl=False,
        )
        if data is None:
            raise ValueError
        return anthropic_messages._encode(data)
    except anthropic_chat._INVALID as exc:
        raise GatewayError(400, "Unsupported Vertex Claude request") from exc


async def send_chat(
    body: dict[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
    project: str,
    location: str,
) -> GatewayCompletion | GatewayStream:
    """Send one admitted request with the supplied bearer token."""
    if (
        not isinstance(body, dict)
        or not isinstance(body.get("model"), str)
        or not body["model"].strip()
    ):
        raise GatewayError(400, "Expected Vertex model alias")
    alias = body["model"]
    stream = body.get("stream", False)
    if type(stream) is not bool:
        raise GatewayError(400, "Expected boolean stream flag")
    base = _base(project, location, model)
    if not isinstance(model, str):
        raise GatewayError(400, "Invalid Vertex model ID")
    if not isinstance(key, str) or not re.fullmatch(r"[A-Za-z0-9._~+/-]+=*", key):
        raise GatewayError(400, "Invalid Vertex access token")
    headers = {
        "authorization": f"Bearer {key}",
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    # LiteLLM llms/vertex_ai/{vertex_llm_base,vertex_ai_partner_models/main,
    # vertex_model_garden/main}.
    if model in _CLAUDE_LIMITS:
        method = "streamRawPredict" if stream else "rawPredict"
        url = f"{base}/publishers/anthropic/models/{model}:{method}"
        return await anthropic_chat._send_messages(
            body, alias, key, timeout, url, headers, _claude_content(body, model),
            verify_usage=True,
        )
    if model in _OPENAPI or model in _MISTRAL:
        mistral = model in _MISTRAL
        stream_models = _MISTRAL_STREAM if mistral else _OPENAPI_STREAM
        if location == "global":
            stream_models = _OPENAPI_GLOBAL
        if stream and model not in stream_models:
            raise GatewayError(400, "Unsupported Vertex partner stream")
        if body.keys() - {
            "model",
            "messages",
            "stream",
            "stream_options",
            "max_tokens",
            "temperature",
            "top_p",
            "tools",
            "tool_choice",
        }:
            raise GatewayError(400, "Unsupported Vertex partner request")
        if mistral:
            # Publisher appears once in the path. Only the URL takes @version.
            resource = model.removeprefix("mistralai/")
            method = "streamRawPredict" if stream else "rawPredict"
            url = f"{base}/publishers/mistralai/models/{resource}:{method}"
            model = resource.partition("@")[0]
        else:
            url = f"{base}/endpoints/openapi/chat/completions"
        if "stream" not in body:
            body = dict(body, stream=False)
        # LiteLLM omits stream_options on Mistral publisher requests.
        # Still require valid usage in the response for accounting.
        if "tools" in body or "tool_choice" in body:
            content = _encode_partner_tools(body, model, stream)
        else:
            content = foundry_chat._encode(body, model, stream, request_usage=not mistral)
        if stream:
            return await foundry_chat._send_stream(
                alias, key, timeout, url, headers, content,
                require_usage=True, require_final_usage=location == "global",
            )
        return await foundry_chat._send_buffered(
            alias, key, timeout, url, headers, content
        )
    if not _MODEL.fullmatch(model):
        raise GatewayError(400, "Unsupported Vertex Gemini model ID")
    method = "streamGenerateContent?alt=sse" if stream else "generateContent"
    url = f"{base}/publishers/google/models/{model}:{method}"
    content = _encode(body, model, stream, direct=True)
    if stream:
        opened = await transport.open_stream(
            url,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=(key,),
            translate=GeminiStream(model, alias=alias, secrets=(key,)),
        )
        return GatewayStream(
            chunks=opened,
            served_model=alias,
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    return GatewayCompletion(
        body=_decode(response.content, alias, key),
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
