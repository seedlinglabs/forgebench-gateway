"""Build Chat requests for operator-selected providers and models.

The bundled catalog comes from LiteLLM 1.105.1. Each adapter further limits
the models and parameters it can translate.
"""

import re
from collections.abc import Mapping
from functools import lru_cache
from types import MappingProxyType
from typing import Any

from ..gateway_core.errors import ConfigurationError
from ..provider_snapshot import read_snapshot
from .openai_chat import (
    FAMILIES as _SHARED_FAMILIES,
    Family,
    HandBack,
    OpenAIChatSender,
    _clean_tools,
    _message,
    _strip_key,
)

@lru_cache(maxsize=1)
def text_models() -> dict[str, frozenset[str]]:
    """Models listed as Chat in the pinned provider catalog."""
    try:
        return {
            family: frozenset(model for model, row in rows.items() if row["mode"] == "chat")
            for family, rows in read_snapshot()["providers"].items()
        }
    except (KeyError, AttributeError, TypeError) as exc:
        raise ConfigurationError("Missing or invalid bundled model catalog") from exc


def supports_openai_bridge(model: str) -> bool:
    """Translate only to text Chat models with a compatible request builder."""
    return model in text_models().get("openai", ()) and (
        model in OPENAI_REASONING_MODELS
        or (
            not re.match(r"o\d", model) and "search" not in model and "audio" not in model
            and model not in {"gpt-4", "gpt-3.5-turbo-16k"}
        )
    )


FAMILIES = MappingProxyType(
    {
        "xai": Family("xai", "https://api.x.ai/v1", "xai/", "*/*", True),
        "groq": Family("groq", "https://api.groq.com/openai/v1", "groq/", "*/*", True),
        "deepseek": Family(
            "deepseek", "https://api.deepseek.com/beta", "deepseek/", "*/*", True
        ),
        "mistral": Family(
            "mistral", "https://api.mistral.ai/v1", "mistral/", "*/*", False
        ),
        "moonshot": Family(
            "moonshot",
            "https://api.moonshot.ai/v1",
            "moonshot/",
            "application/json",
            False,
        ),
        "minimax": Family(
            "minimax", "https://api.minimax.io/v1", "minimax/", "*/*", True
        ),
        "zai": Family(
            "zai", "https://api.z.ai/api/paas/v4", "zai/", "application/json", False
        ),
        "nvidia": Family(
            "nvidia",
            "https://integrate.api.nvidia.com/v1",
            "nvidia_nim/",
            "application/json",
            False,
        ),
        "together_ai": Family(
            "together_ai", "https://api.together.ai/v1", "together_ai/", "*/*", True
        ),
        "sarvam": Family(
            "sarvam", "https://api.sarvam.ai/v2", "sarvam/", "application/json", False
        ),
    }
)

MODELS = MappingProxyType(
    {
        "xai": frozenset({"grok-4.6", "grok-4.5", "grok-4.3"}),
        "groq": frozenset(
            {"llama-3.3-70b-versatile", "openai/gpt-oss-120b", "llama-3.1-8b-instant"}
        ),
        "deepseek": frozenset({"deepseek-v4-flash", "deepseek-v4-pro"}),
        "mistral": frozenset(
            {"mistral-large-2512", "mistral-small-2603", "codestral-2508"}
        ),
        "moonshot": frozenset({"kimi-k3.1-pro", "kimi-k3.1-pro-highspeed", "kimi-k3"}),
        "minimax": frozenset({"MiniMax-M3", "MiniMax-M3.1-Flash"}),
        "zai": frozenset(
            {"glm-5.3", "glm-5.3-flash", "glm-5.2", "glm-5.1", "glm-5", "glm-4.7"}
        ),
        "nvidia": frozenset(
            {
                "moonshotai/kimi-k3.1-pro",
                "z-ai/glm-5.3-flash",
                "minimaxai/minimax-m3.1-flash",
                "mistralai/mistral-large-4-1t-a52b",
                "nvidia/nemotron-3-ultra-550b-a55b",
                "nvidia/nemotron-3.5-super-vl-120b-a12b",
                "nvidia/nemotron-3.5-lightning-30b-a3b",
                "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning",
                "nvidia/nemotron-3.5-bolt-e4b",
            }
        ),
        "together_ai": frozenset({"meta-llama/Llama-3.3-70B-Instruct-Turbo"}),
        "sarvam": frozenset({"sarvam-105b", "sarvam-105b-conversations"}),
    }
)

_ALLOWED = frozenset(
    {
        "model",
        "messages",
        "stream",
        "stream_options",
        "temperature",
        "top_p",
        "stop",
        "max_tokens",
        "max_completion_tokens",
        "presence_penalty",
        "frequency_penalty",
        "seed",
        "response_format",
        "user",
        "tools",
        "tool_choice",
        "parallel_tool_calls",
        "store",
        "safety_identifier",
        "prompt_cache_key",
        "service_tier",
        "reasoning_effort",
        "verbosity",
    }
)


def _validate(body: Mapping[str, Any], stream: bool) -> None:
    if (
        set(body) - _ALLOWED
        or type(stream) is not bool
        or body.get("stream", stream) is not stream
    ):
        raise HandBack("unsupported direct chat options")
    options = body.get("stream_options", {})
    if (
        not isinstance(options, dict)
        or set(options) - {"include_usage", "include_obfuscation"}
        or any(type(v) is not bool for v in options.values())
    ):
        raise HandBack("unsupported stream options")
    if body.get("reasoning_effort") not in (None, "low", "medium", "high", "max"):
        raise HandBack("unsupported reasoning effort")
    messages = body.get("messages")
    if not isinstance(messages, list) or not messages:
        raise HandBack("missing messages")
    for message in messages:
        if not isinstance(message, dict) or message.get("role") not in (
            "user",
            "system",
            "developer",
            "assistant",
            "tool",
        ):
            raise HandBack("unsupported message")
        if not isinstance(message.get("content"), str) and not (
            message.get("role") == "assistant"
            and message.get("content") is None
            and message.get("tool_calls")
        ):
            raise HandBack("only text and function conversations are supported")
    tools = body.get("tools", [])
    if not isinstance(tools, list) or any(
        not isinstance(tool, dict)
        or tool.get("type") != "function"
        or not isinstance(tool.get("function"), dict)
        for tool in tools
    ):
        raise HandBack("only function tools are supported")


def _mistral_messages(messages: list[dict]) -> list[dict]:
    """Use nine ASCII letters or digits for each call and its matching results."""
    history = []
    fields = []
    for message in messages:
        out = {k: v for k, v in message.items() if k != "reasoning_content"}
        if "tool_calls" in out:
            calls = out["tool_calls"]
            if not isinstance(calls, list) or not all(
                isinstance(c, dict) for c in calls
            ):
                raise HandBack("invalid Mistral tool calls")
            out["tool_calls"] = [c.copy() for c in calls]
            fields.extend((call, "id") for call in out["tool_calls"])
        if out.get("role") == "tool":
            fields.append((out, "tool_call_id"))
        history.append(out)

    # Reserve existing IDs first, even when their calls come later in the history.
    ids = {}
    for obj, field in fields:
        key = obj.get(field)
        if not isinstance(key, str) or not key or key == "null":
            raise HandBack("missing Mistral tool call ID")
        ids[key] = key

    if not ids:
        return history
    candidates = (f"t{i:08d}" for i in range(len(ids)))
    available = (key for key in candidates if key not in ids)
    for key in ids:
        if len(key) != 9 or not key.isascii() or not key.isalnum():
            ids[key] = next(available)
    for obj, field in fields:
        obj[field] = ids[obj[field]]
    return history


def build_request(
    family_name: str, model: str, body: Mapping[str, Any], *, stream: bool
) -> dict[str, Any]:
    """Translate an allow-listed standalone request or refuse before opening a connection."""
    if family_name not in MODELS or model not in MODELS[family_name]:
        raise HandBack("unverified direct chat model")
    _validate(body, stream)
    response_format = body.get("response_format")
    if family_name == "groq" and response_format is not None:
        # LiteLLM emulates streams and converts Llama schemas to synthetic tool calls.
        if stream or "tools" in body or body.get("tool_choice") is not None:
            raise HandBack(
                "Groq structured output requires a non-streaming, tool-free request"
            )
        if response_format != {"type": "json_object"}:
            schema = (
                response_format.get("json_schema")
                if isinstance(response_format, dict)
                else None
            )
            if not (
                model == "openai/gpt-oss-120b"
                and isinstance(schema, dict)
                and isinstance(schema.get("name"), str)
                and isinstance(schema.get("schema"), dict)
                and response_format == {"type": "json_schema", "json_schema": schema}
            ):
                raise HandBack("unsupported Groq response format")
    if family_name == "moonshot" and body.get("tool_choice") == "required":
        # Check before the shared builder removes tool_choice for missing/empty tools.
        # The reference adds a user prompt, which cannot guarantee a tool call.
        raise HandBack("Moonshot cannot enforce a required tool call")

    out = OpenAIChatSender.build_request(
        FAMILIES[family_name], model, body, stream=stream
    )
    if family_name in {
        "xai",
        "groq",
        "deepseek",
        "mistral",
        "moonshot",
        "nvidia",
        "together_ai",
    }:
        for key in ("messages", "tools"):
            if key in out:
                out[key] = _strip_key(out[key], "cache_control")
    if family_name == "together_ai":
        # Together replays reasoning_content but omits LiteLLM's assistant metadata.
        for i, message in enumerate(out["messages"]):
            if message["role"] == "assistant":
                out["messages"][i] = {
                    k: v
                    for k, v in message.items()
                    if k not in {"thinking_blocks", "provider_specific_fields"}
                }
    if family_name == "moonshot" and model == "kimi-k3":
        out.pop("temperature", None)
        for i, message in enumerate(out["messages"]):
            if (
                message["role"] == "assistant"
                and message.get("tool_calls")
                and not message.get("reasoning_content")
            ):
                out["messages"][i] = {**message, "reasoning_content": " "}

    if family_name != "xai" and (family_name, model) not in {
        ("moonshot", "kimi-k3"),
        ("groq", "openai/gpt-oss-120b"),
    }:
        effort = out.pop("reasoning_effort", None)
        if effort and family_name == "deepseek":
            out["thinking"] = {"type": "enabled"}
        if effort and family_name == "mistral" and model == "mistral-small-2603":
            out["reasoning_effort"] = "high"

    if (
        family_name in {"xai", "groq", "mistral", "moonshot", "nvidia", "sarvam"}
        and "max_completion_tokens" in out
    ):
        out["max_tokens"] = out.pop("max_completion_tokens")
    if family_name in {"xai", "mistral", "nvidia", "zai"}:
        for key in ("store", "prompt_cache_key", "safety_identifier", "service_tier"):
            out.pop(key, None)
    if family_name in {"mistral", "nvidia"}:
        out.pop("stream_options", None)

    if family_name == "xai":
        if body.get("user") is not None:
            out["user"] = body["user"]
        if out.get("tools") == []:
            out.pop("tools")
        out.pop("stop", None)
        out.pop("frequency_penalty", None)
    elif family_name == "mistral":
        out["messages"] = _mistral_messages(out["messages"])
        if isinstance(out.get("tool_choice"), dict):
            out.pop("tool_choice")
        elif out.get("tool_choice") == "required":
            out["tool_choice"] = "any"
        for key in ("presence_penalty", "frequency_penalty"):
            out.pop(key, None)
        if "seed" in out:
            out["random_seed"] = out.pop("seed")
    elif family_name == "zai":
        # The reference drops this field, which would remove the caller's only output cap.
        limit = out.pop("max_completion_tokens", None)
        if limit is not None:
            out.setdefault("max_tokens", limit)
        for key in (
            "response_format",
            "parallel_tool_calls",
            "presence_penalty",
            "frequency_penalty",
            "seed",
        ):
            out.pop(key, None)
    elif family_name == "sarvam":
        if body.get("tool_choice") is not None:
            out["tool_choice"] = body["tool_choice"]
        for i, message in enumerate(body["messages"]):
            if message["role"] == "developer":
                out["messages"][i] = dict(message)
    return out


OPENAI_REASONING_MODELS = frozenset({"o3", "o3-2025-04-16", "o4-mini"})


def _finish_openai_chat(
    out: dict[str, Any], model: str, stream: bool
) -> dict[str, Any]:
    if "max_tokens" in out:
        if "max_completion_tokens" in out:
            raise HandBack("conflicting output limits")
        out["max_completion_tokens"] = out.pop("max_tokens")
    limit = out.get("max_completion_tokens")
    if limit is not None and (type(limit) is not int or limit <= 0):
        raise HandBack("invalid output limit")
    out["model"] = model
    if stream:
        out["stream"] = True
        out["stream_options"] = {**out.get("stream_options", {}), "include_usage": True}
    elif "stream_options" in out:
        raise HandBack("stream options require streaming")
    else:
        out.pop("stream", None)
    return out


def openai_reasoning_request(
    model: str, body: Mapping[str, Any], *, stream: bool
) -> dict[str, Any]:
    """Text and function chat using LiteLLM 1.105.1 o-series rules."""
    if model not in OPENAI_REASONING_MODELS:
        raise HandBack("unverified OpenAI reasoning model")
    _validate(body, stream)
    out = {k: v for k, v in body.items() if v is not None}
    # O-series drops these controls. Only an explicit default is safe to omit.
    if out.get("verbosity") == "medium":
        del out["verbosity"]
    if out.get("tools") and out.get("parallel_tool_calls") is True:
        del out["parallel_tool_calls"]
    if "tool_choice" in out and not out.get("tools"):
        if out["tool_choice"] not in ("auto", "none"):
            raise HandBack("tool_choice requires tools")
        del out["tool_choice"]
    if (
        out.keys()
        & {
            "top_p",
            "presence_penalty",
            "frequency_penalty",
            "parallel_tool_calls",
            "verbosity",
            "stop",
        }
        or out.get("reasoning_effort") == "max"
    ):
        raise HandBack("unsupported o-series option")
    if "temperature" in out and (
        type(out["temperature"]) is bool or out["temperature"] != 1
    ):
        raise HandBack("o-series requires temperature 1")
    if "tools" in out:
        out["tools"] = _strip_key(
            _clean_tools(out["tools"], openai_host=True), "cache_control"
        )

    # The pinned map reports no system support for these three IDs. Its
    # o-series transform preserves developer messages, unlike ordinary GPT.
    messages = []
    for message in out["messages"]:
        if message["role"] == "system":
            messages.append({"role": "user", "content": message["content"]})
        elif message["role"] == "developer":
            messages.append(message)
        else:
            messages.append(_message(message))
    out["messages"] = _strip_key(messages, "cache_control")
    return _finish_openai_chat(out, model, stream)


OPENAI_SEARCH_MODELS = frozenset({"gpt-5-search-api", "gpt-5-search-api-2025-10-14"})


def openai_search_request(
    model: str, body: Mapping[str, Any], *, stream: bool
) -> dict[str, Any]:
    """Pinned search-only Chat Completions subset for unmetered standalone use."""
    if model not in OPENAI_SEARCH_MODELS:
        raise HandBack("unverified OpenAI search model")
    out = {k: v for k, v in body.items() if v is not None}
    if out.keys() - {
        "model",
        "messages",
        "stream",
        "stream_options",
        "max_tokens",
        "max_completion_tokens",
        "web_search_options",
        "service_tier",
        "safety_identifier",
        "response_format",
        "user",
        "store",
        "verbosity",
    }:
        raise HandBack("unsupported search option")
    _validate({k: v for k, v in out.items() if k != "web_search_options"}, stream)
    if any(
        m.keys() - {"role", "content", "cache_control"} or m["role"] == "tool"
        for m in out["messages"]
    ):
        raise HandBack("search requires plain text messages")
    options = out.get("web_search_options", {})
    if (
        not isinstance(options, dict)
        or options.keys() - {"search_context_size"}
        or options.get("search_context_size", "medium") not in ("low", "medium", "high")
    ):
        raise HandBack("unsupported web search options")
    out["messages"] = _strip_key([_message(m) for m in out["messages"]], "cache_control")
    return _finish_openai_chat(out, model, stream)


def chat_request(
    family_name: str, model: str, body: Mapping[str, Any], *, stream: bool
) -> tuple[Family, dict[str, Any]]:
    """Return the connection settings and upstream body for one standalone Chat request.

    Dispatch sends this body and parameter discovery probes it, so the options a
    model advertises follow the same rules as its calls.
    """
    if family_name in FAMILIES:
        return FAMILIES[family_name], build_request(family_name, model, body, stream=stream)
    family = _SHARED_FAMILIES[family_name]
    if family_name == "openai" and model in OPENAI_SEARCH_MODELS:
        return family, openai_search_request(model, body, stream=stream)
    if family_name == "openai" and model in OPENAI_REASONING_MODELS:
        return family, openai_reasoning_request(model, body, stream=stream)
    return family, OpenAIChatSender.build_request(family, model, body, stream=stream)
