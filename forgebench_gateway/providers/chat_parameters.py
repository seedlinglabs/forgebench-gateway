"""Offline discovery of optional parameters handled by native Chat adapters."""

from collections.abc import Callable
from functools import lru_cache
from typing import TYPE_CHECKING

from ..gateway_core.errors import GatewayError
from . import (
    anthropic_chat,
    azure_chat,
    bedrock_converse,
    cohere,
    direct_chat,
    foundry_chat,
    openai_chat,
    vertex_chat,
    vertex_express,
)
from .gemini import chat as gemini_chat

if TYPE_CHECKING:
    from .native import Target


# Probe a representative, nontrivial value. In particular, n=1 and
# temperature=1 would count adapters that only accept their defaults.
_TOOL = {"type": "function", "function": {"name": "lookup"}}
_PROBES = {
    "temperature": 0.5,
    "top_p": 0.5,
    "top_k": 16,
    "n": 2,
    "stop": ["END"],
    "max_tokens": 32,
    "max_completion_tokens": 32,
    "presence_penalty": 0.5,
    "frequency_penalty": 0.5,
    "seed": 7,
    "logit_bias": {"100": -1},
    "logprobs": True,
    "top_logprobs": 2,
    "tools": [_TOOL],
    "tool_choice": "auto",
    "parallel_tool_calls": False,
    "response_format": {"type": "json_object"},
    "reasoning_effort": "medium",
    "verbosity": "low",
    "service_tier": "flex",
    "store": True,
    "user": "example-user",
    "safety_identifier": "example-user",
    "prompt_cache_key": "example-cache",
    "web_search_options": {"search_context_size": "low"},
}
# Claude accepts a strict schema but has no equivalent of json_object.
_FAMILY_PROBES = {
    "anthropic": {
        "response_format": {
            "type": "json_schema",
            "json_schema": {
                "name": "answer",
                "strict": True,
                "schema": {"type": "object", "properties": {}, "required": [], "additionalProperties": False},
            },
        },
    },
}
_CONTEXT = {
    "tool_choice": {"tools": [_TOOL]},
    "parallel_tool_calls": {"tools": [_TOOL]},
    "top_logprobs": {"logprobs": True},
}
_REJECTED = (openai_chat.HandBack, GatewayError, ValueError)
_Builder = Callable[[dict], bytes | dict]


def _builder(family: str, model: str) -> _Builder | None:
    if family == "openai" or family in direct_chat.FAMILIES:
        return lambda body: direct_chat.chat_request(
            family, model, body, stream=body.get("stream", False)
        )[1]
    if family == "anthropic":
        return lambda body: anthropic_chat.direct_request(body, model)
    if family == "bedrock":
        return bedrock_converse._encode
    if family == "vertex" and model in vertex_chat._CLAUDE_LIMITS:
        return lambda body: vertex_chat._claude_content(body, model)
    if family == "gemini":
        gemini_chat._url(model, False)
    elif family == "vertex":
        # Partner Chat has additional allowlists inside send_chat.
        if not vertex_chat._MODEL.fullmatch(model):
            return None
    elif family == "vertex_express":
        vertex_express._url(model, False)

    encode = {
        "azure": azure_chat._encode,
        "azureai": foundry_chat._encode,
        "cohere": cohere._encode,
        "gemini": gemini_chat._encode,
        "vertex": gemini_chat._encode,
        "vertex_express": gemini_chat._encode,
    }.get(family)
    if encode is not None:
        return lambda body: encode(body, model, body.get("stream", False))
    # Generic relay families lack a model-specific native parameter contract.
    return None


def supported_params(target: "Target") -> frozenset[str] | None:
    """Report representative native Chat options for an already resolved target.

    A parameter must affect the encoded request or be handled by the native
    stream translator. This describes the local adapter in ordinary text Chat.
    Mode-specific values, combinations, and upstream acceptance are separate.
    """
    return for_model(target.family, target.model)


@lru_cache(maxsize=1024)
def for_model(family: str, model: str) -> frozenset[str] | None:
    # Cache adapter behavior only. The caller checks live grants every time.
    # Never put a Target, a credential, or a caller-visible alias in the cache.
    if not model or model != model.strip():
        return None
    try:
        build = _builder(family, model)
    except _REJECTED:
        return None
    if build is None:
        return None
    return probe(build, family=family, model=model, overrides=_FAMILY_PROBES.get(family))


def probe(
    build: _Builder, *, family: str, model: str, capped: bool = False, overrides: dict | None = None,
) -> frozenset[str] | None:
    """Test the normal text forms against the configured local encoder."""
    body = {"model": model, "messages": [{"role": "user", "content": "Hello"}]}
    if capped:
        body["max_tokens"] = 16
    try:
        baseline = build(body)
    except _REJECTED:
        return None
    supported = set()
    gemini = family in {"gemini", "vertex", "vertex_express"} and (
        family != "vertex" or model not in vertex_chat._CLAUDE_LIMITS
    )
    for name, value in {**_PROBES, **(overrides or {})}.items():
        # Gemini can send these switches but its Chat response omits logprobs.
        if gemini and name in {"logprobs", "top_logprobs"}:
            continue
        context = _CONTEXT.get(name)
        try:
            base = {**body, **context} if context else body
            before = build(base) if context else baseline
            if capped and name == "max_completion_tokens":
                # The gateway requires exactly one cap. Compare two values of
                # the same option to avoid mistaking a dropped cap for support.
                base = {k: v for k, v in base.items() if k != "max_tokens"}
                before = build({**base, name: 16})
            if build({**base, name: value}) != before:
                supported.add(name)
        except _REJECTED:
            continue

    streamed = {**body, "stream": True}
    try:
        before = build(streamed)
    except _REJECTED:
        return frozenset(supported)
    supported.add("stream")

    # Claude and Bedrock apply include_usage in their stream translators.
    # Other adapters may forward obfuscation even when they force usage.
    local_usage = family in {"anthropic", "bedrock"} or (
        family == "vertex" and model in vertex_chat._CLAUDE_LIMITS
    )
    options = (
        {"include_usage": False} if local_usage else {"include_obfuscation": False}
    )
    try:
        if build({**streamed, "stream_options": options}) != before or local_usage:
            supported.add("stream_options")
    except _REJECTED:
        pass
    return frozenset(supported)
