"""Translate Chat Completions for OpenAI-compatible providers.

Normalize roles, tools and content blocks for the target model. Strip client
routing controls and request usage on streams, even when the client does
not want a separate usage event. Preserve reasoning fields for follow-up
turns and return the requested model name.

An error before the first event can still trigger a retry. After the stream
has started, report errors in-band and close the connection.
"""

from __future__ import annotations

import asyncio
import json
import marshal
import re
import time
from collections.abc import AsyncIterator, Mapping
from dataclasses import dataclass
from functools import lru_cache
from typing import Any
from urllib.parse import urlsplit

import httpx

from ..gateway_core.budget import current_settlement
from ..gateway_core.errors import GatewayError, UnusableReply, transport_error_detail
from ..gateway_core.results import GatewayCompletion, GatewayStream
from ..gateway_core.results import OwnedStream as _OwnedStream
from ..gateway_core.tokens import MAX_REPEATED_BYTES, exact_key
from .request_json import decode_request as decode_reply, encode_request as _encode, request_decoder, strict_json
from . import errors, streams, transport
from .dispatch import Dispatch
from ..sse_frame import SseFrame


@dataclass(frozen=True)
class Family:
    name: str
    api_base: str  # the base URL LiteLLM's rows for this family reach
    litellm_prefix: str  # the LiteLLM provider their rows name: "openai/" (the OpenAI SDK) or "openrouter/"
    accept: str  # what LiteLLM's client for this provider sends
    stream_false: bool  # LiteLLM's httpx handler sends "stream": false on a buffered call; the OpenAI SDK sends none
    extra_keys: frozenset[str] = frozenset()  # provider-only body keys LiteLLM lifts to the top level
    pin: str | None = None  # validated IP of a registered customer endpoint


FAMILIES: dict[str, Family] = {
    "openai": Family("openai", "https://api.openai.com/v1", "openai/", "application/json", False),
    "vultr": Family("vultr", "https://api.vultrinference.com/v1", "openai/", "application/json", False),
    "openrouter": Family(
        "openrouter", "https://openrouter.ai/api/v1", "openrouter/", "*/*", True,
        frozenset({"transforms", "models", "route"}),
    ),
}

# Body keys a native call may carry; any other key hands the call back. The leaf adds model, stream and the
# credential; LiteLLM's own controls are checked and dropped (_CONTROLS).
_PASSED = frozenset({
    "messages", "temperature", "top_p", "n", "stop", "max_tokens", "max_completion_tokens", "presence_penalty",
    "frequency_penalty", "logit_bias", "logprobs", "top_logprobs", "seed", "response_format", "tools", "tool_choice",
    "parallel_tool_calls", "service_tier", "store", "prompt_cache_key", "safety_identifier",
})
_DECIDED = frozenset({"user", "reasoning_effort", "verbosity"})  # kept or dropped per model (_Request.build)
_CONTROLS = frozenset({"model", "stream", "stream_options", "api_key", "metadata", "disable_fallbacks",
                       "num_retries", "max_retries"})
# GPT-5/6 (LiteLLM's OpenAIGPT5Config): dropped by name whatever the model map says.
# Priced Chat Completions snapshots with supports_tool_choice in LiteLLM 1.105.1.
_GPT5_TOOL_SNAPSHOTS = frozenset({
    "gpt-5-2025-08-07",
    "gpt-5-mini-2025-08-07",
    "gpt-5-nano-2025-08-07",
    "gpt-5.1-2025-11-13",
    "gpt-5.2-2025-12-11",
    "gpt-5.4-2026-03-05",
    "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano-2026-03-17",
    "gpt-5.5-2026-04-23",
})
_GPT5_DROPPED = frozenset({"presence_penalty", "frequency_penalty", "stop", "logit_bias"})
# GPT-5/6 parameters LiteLLM keeps or drops by the model map's supports_*_reasoning_effort / supports_tool_choice.
_GPT5_MAP_DEPENDENT = frozenset({"top_p", "logprobs", "top_logprobs"})
_GPT5_PLAIN_EFFORT = frozenset({"medium", "high"})  # passed unchanged on every GPT-5/6 model
# Tuples, because a client can send a list or an object here, which no set can look up.
_PLAIN_ROLES = ("user", "assistant", "tool", "system")
_ROLES = (*_PLAIN_ROLES, "developer")  # _message renames the last one.
_USER_PARTS = ("text", "image_url")
_COMBINATORS = frozenset({"oneOf", "anyOf", "allOf", "enum", "const", "not"})
_OPENROUTER_CACHE_MODELS = ("claude", "gemini", "minimax", "glm", "z-ai")  # LiteLLM CacheControlSupportedModels
_OPENAI_LOOKALIKE = re.compile(r"(gpt-|o\d|chatgpt|text-|davinci|babbage|ft:)")


class HandBack(Exception):
    """The adapter cannot safely represent this request. The caller decides how to proceed."""


class UnknownChatModel(HandBack):
    """The requested model is absent from the OpenAI Chat catalog."""


@lru_cache(maxsize=1)
def _openai_registry() -> frozenset[str]:
    """OpenAI Chat model IDs in the bundled catalog."""
    from ..provider_snapshot import read_snapshot

    rows = (read_snapshot().get("providers") or {}).get("openai") or {}
    return frozenset(k for k, v in rows.items() if isinstance(v, dict) and v.get("mode") == "chat")


# Search and audio models charge for more than tokens. The chat models take other parameters.
_NEW_MODEL = re.compile(r"gpt-[5-9](?:\.[0-9]+)?(?:-[a-z0-9]+)*")
_SPECIAL_MODEL = re.compile("search|audio|realtime|live|image|transcribe|tts|video|chat")
_EFFORTS = frozenset({"minimal", "low", "medium", "high", "xhigh", "max"})


def new_model(upstream: str) -> bool:
    """Whether a model that is not in the catalog is an ordinary text model by its name.

    The catalog decides which parameters a model takes and keeps out models with other
    charges. A new model gets no parameter dropped or renamed on a guess: what OpenAI's
    current text models refuse is refused here, and OpenAI checks the rest.
    """
    return (
        _NEW_MODEL.fullmatch(upstream) is not None and _SPECIAL_MODEL.search(upstream) is None
        and upstream not in _openai_registry()
    )


def _snapshot_function_choice(tools: Any, choice: Any) -> bool:
    if not isinstance(tools, list):
        return False
    names = set()
    for tool in tools:
        if not isinstance(tool, dict) or tool.get("type") != "function":
            return False
        function = tool.get("function")
        name = function.get("name") if isinstance(function, dict) else None
        if not isinstance(name, str) or not name:
            return False
        names.add(name)
    return choice in ("auto", "none", "required") or any(
        choice == {"type": "function", "function": {"name": name}} for name in names
    )


# LiteLLM 1.105.1 preserves temperature=0 with explicit non-reasoning
# on these priced Chat models. Do not infer support from a version prefix.
_SCHEMA_NO_REASONING = frozenset({
    "gpt-5.1", "gpt-5.1-2025-11-13", "gpt-5.2", "gpt-5.2-2025-12-11",
    "gpt-5.4", "gpt-5.4-2026-03-05", "gpt-5.4-mini", "gpt-5.4-mini-2026-03-17",
    "gpt-5.4-nano", "gpt-5.4-nano-2026-03-17", "gpt-5.5", "gpt-5.5-2026-04-23",
    "gpt-5.6-sol", "gpt-5.6-terra", "gpt-5.6-luna",
})


def _strict_schema_request(upstream: str, payload: Mapping[str, Any]) -> bool:
    if upstream not in _SCHEMA_NO_REASONING or payload.keys() - _CONTROLS - {
        "messages", "response_format", "reasoning_effort", "temperature", "user",
        "max_tokens", "max_completion_tokens",
    }:
        return False
    if "max_tokens" in payload and "max_completion_tokens" in payload:
        return False
    temperature = payload.get("temperature", 0)
    if type(temperature) not in (int, float) or temperature != 0:
        return False
    fmt = payload.get("response_format")
    if not isinstance(fmt, dict) or set(fmt) != {"type", "json_schema"} or fmt["type"] != "json_schema":
        return False
    spec = fmt["json_schema"]
    return (
        isinstance(spec, dict)
        and not spec.keys() - {"name", "description", "schema", "strict"}
        and isinstance(spec.get("name"), str)
        and re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", spec["name"]) is not None
        and isinstance(spec.get("description", ""), str)
        and spec.get("strict") is True
        and isinstance(spec.get("schema"), dict)
        and spec["schema"].get("type") == "object"
    )


def _gpt5(upstream: str) -> bool:
    """LiteLLM's ``is_gpt_reasoning_series_name``."""
    return ("gpt-5" in upstream or "gpt-6" in upstream) and "gpt-5-chat" not in upstream.split("/")[-1]


# --- the request ---------------------------------------------------------------------------------------------


def _strip_key(value: Any, key: str) -> Any:
    """``value`` without ``key`` at any depth (LiteLLM's ``filter_value_from_dict``), copying only what changes."""
    out = value
    if isinstance(value, dict):
        if key in value:
            out = value.copy()
            del out[key]
        for name, child in value.items():
            if type(child) is not str and isinstance(child, (dict, list)) and name != key:
                clean = _strip_key(child, key)
                if clean is not child:
                    if out is value:
                        out = value.copy()
                    out[name] = clean
    elif isinstance(value, list):
        for index, child in enumerate(value):
            if type(child) is not str and isinstance(child, (dict, list)):
                clean = _strip_key(child, key)
                if clean is not child:
                    if out is value:
                        out = value.copy()
                    out[index] = clean
    return out


def _plain_calls(calls: Any) -> bool:
    """Whether these are ordinary tool calls, with no other keys at any depth."""
    if type(calls) is not list:
        return False
    for call in calls:
        if type(call) is not dict or len(call) != 3 or type(call.get("id")) is not str or type(call.get("type")) is not str:
            return False
        function = call.get("function")
        if (
            type(function) is not dict or len(function) != 2
            or type(function.get("name")) is not str or type(function.get("arguments")) is not str
        ):
            return False
    return True


def _plain_text_parts(parts: Any) -> bool:
    if type(parts) is not list:
        return False
    for part in parts:
        if type(part) is not dict or len(part) != 2 or part.get("type") != "text" or type(part.get("text")) is not str:
            return False
    return True


def _translate_messages(messages: list) -> tuple[list[dict[str, Any]], list[int]]:
    """Apply ``_message`` to each message, and list the ones that may still hold a cache_control key."""
    out = []
    rest = []
    for message in messages:
        # A message holding only these fields has nothing to translate or strip.
        if type(message) is dict and message.get("role") in _PLAIN_ROLES:
            size, content = len(message), message.get("content")
            if type(content) is str:
                if size == 2 or size == 3 and (
                    type(message.get("tool_call_id")) is str or _plain_calls(message.get("tool_calls"))
                ):
                    out.append(message)
                    continue
            elif content is None:
                if (
                    size == 3 and message["role"] == "assistant" and "content" in message
                    and _plain_calls(message.get("tool_calls"))
                ):
                    out.append({k: v for k, v in message.items() if k != "content"})
                    continue
            elif size == 2 and message["role"] != "tool" and _plain_text_parts(content):
                out.append(message)
                continue
        rest.append(len(out))
        out.append(_message(message))
    return out, rest


def _strip_messages(messages: list[dict[str, Any]], unchecked: list[int]) -> None:
    if unchecked:
        for index, clean in zip(unchecked, _strip_key([messages[i] for i in unchecked], "cache_control")):
            messages[index] = clean


def _user_part(part: Any) -> dict[str, Any]:
    if not isinstance(part, dict) or part.get("type") not in _USER_PARTS:
        raise HandBack("a content part LiteLLM transforms (file, audio, ...)")
    if part["type"] == "image_url":
        image = part.get("image_url")
        if isinstance(image, str):
            return {**part, "image_url": {"url": image}}
        if isinstance(image, dict) and "format" in image:
            return {**part, "image_url": {k: v for k, v in image.items() if k != "format"}}
    return part


_SDK_NULLS = frozenset({"refusal", "annotations", "audio", "function_call", "tool_calls"})


# replay_message may drop these. It also cleans tool_calls.
_REPLAY_FIELDS = (_SDK_NULLS | {"parsed", "provider_specific_fields"}) - {"tool_calls"}


def _replay_call(call: Any, position: int) -> Any:
    if not isinstance(call, dict):
        return call
    function = call.get("function")
    has_parsed = isinstance(function, dict) and "parsed_arguments" in function
    if "index" not in call and not has_parsed:
        return call
    sent = call.copy()
    # Only a redundant stream index is metadata. Keep malformed indices for validation.
    if type(call.get("index")) is int and call["index"] == position:
        del sent["index"]
    if has_parsed:
        sent["function"] = {k: v for k, v in function.items() if k != "parsed_arguments"}
    return sent


def replay_message(message: dict[str, Any], *, direct_openai: bool = False) -> dict[str, Any]:
    """Reuse an SDK assistant reply without sending its parsed copies or unset fields."""
    if message.get("role") != "assistant":
        return message
    if _REPLAY_FIELDS.isdisjoint(message):
        calls = message.get("tool_calls", [])
        if type(calls) is list:
            for call in calls:
                if (
                    type(call) is not dict or "index" in call
                    or type(function := call.get("function")) is not dict or "parsed_arguments" in function
                ):
                    break
            else:
                return message
    sent = {
        k: v for k, v in message.items()
        if k != "parsed" and not (k in _SDK_NULLS and v is None) and not (k == "annotations" and v == [])
    }
    if direct_openai and "provider_specific_fields" in sent:
        # Older proxies wrap an unset refusal even on plain text replies.
        if sent["provider_specific_fields"] in ({}, {"refusal": None}):
            del sent["provider_specific_fields"]
    if isinstance(calls := sent.get("tool_calls"), list):
        sent["tool_calls"] = [_replay_call(call, i) for i, call in enumerate(calls)]
    return sent


def _message(message: Any) -> dict[str, Any]:
    if not isinstance(message, dict) or message.get("role") not in _ROLES:
        raise HandBack("a message LiteLLM does not pass as is")
    role, content = message["role"], message.get("content")
    if role == "developer":
        return {"role": "system", "content": content}  # LiteLLM keeps only the content
    out = message
    if None in message.values():
        if role != "assistant" or [k for k, v in message.items() if v is None] != ["content"]:
            raise HandBack("a null message field")
        out = {k: v for k, v in message.items() if k != "content"}
    if isinstance(content, list):
        if role == "tool":
            raise HandBack("tool-result parts, which LiteLLM rearranges")
        if role == "user":
            out = {**out, "content": [_user_part(p) for p in content]}
        elif not all(isinstance(p, dict) and p.get("type") == "text" for p in content):
            raise HandBack("non-text parts outside a user message")
    return out


def _move_cache_control(message: dict[str, Any]) -> dict[str, Any]:
    """OpenRouter: a message's ``cache_control`` moved into its last content block (LiteLLM's
    ``_move_cache_control_to_content``)."""
    if "cache_control" not in message:
        return message
    out = {k: v for k, v in message.items() if k != "cache_control"}
    control, content = message["cache_control"], message.get("content")
    if control is None:
        return out
    if isinstance(content, list):
        if content:
            out["content"] = [*content[:-1], {**content[-1], "cache_control": control}]
    else:
        out["content"] = [{"type": "text", "text": content, "cache_control": control}]
    return out


# JSON Schema applicators. "pattern" inside a default, example or extension is data.
_SCHEMA_MAPS = frozenset({"properties", "patternProperties", "dependentSchemas", "definitions", "$defs"})
_SCHEMA_LISTS = frozenset({"items", "prefixItems", "allOf", "anyOf", "oneOf"})
_SCHEMA_SINGLE = frozenset({
    "items", "additionalItems", "additionalProperties", "contains", "if", "then", "else", "not",
    "propertyNames", "unevaluatedItems", "unevaluatedProperties",
})


def _valid_pattern(value: Any) -> bool:
    if not isinstance(value, str):
        return True
    try:
        re.compile(value)
    except (re.error, RecursionError):
        return False
    except OverflowError as exc:
        raise HandBack("regex exceeds Python's repetition limit") from exc
    return True


def _clean_schema(schema: Any, depth: int = 0) -> Any:
    """Match LiteLLM 1.105.1's regex cleanup on OpenAI-compatible tool parameters."""
    if not isinstance(schema, dict):
        return schema
    if depth > 128:
        raise HandBack("deeply nested tool schema")
    out = {}
    for key, value in schema.items():
        if key == "pattern" and not _valid_pattern(value):
            continue
        if key in _SCHEMA_MAPS and isinstance(value, dict):
            value = {
                name: _clean_schema(child, depth + 1) for name, child in value.items()
                if key != "patternProperties" or _valid_pattern(name)
            }
        elif key in _SCHEMA_LISTS and isinstance(value, list):
            value = [_clean_schema(child, depth + 1) for child in value]
        elif key in _SCHEMA_SINGLE:
            value = _clean_schema(value, depth + 1)
        out[key] = value
    return out


def _validate_function_replay(body):
    """Require a matching result for each tool call in a batch."""
    names = {tool["function"]["name"] for tool in body["tools"]}
    seen, pending = set(), set()
    for message in body["messages"]:
        if message["role"] == "tool":
            call_id = message["tool_call_id"]
            if call_id not in pending:
                raise HandBack("unmatched function result")
            pending.remove(call_id)
            continue
        if pending:
            raise HandBack("interrupted function replay")
        for call in message.get("tool_calls", []):
            call_id = call["id"]
            if call_id in seen or call["function"]["name"] not in names:
                raise HandBack("duplicate or undeclared function call")
            seen.add(call_id)
            pending.add(call_id)
    if pending:
        raise HandBack("incomplete function replay")


def _clean_tools(tools: Any, *, openai_host: bool) -> list:
    if not isinstance(tools, list):
        raise HandBack("tools is not a list")
    out = []
    for tool in tools:
        if not isinstance(tool, dict):
            raise HandBack("a tool that is not an object")
        function = tool.get("function")
        parameters = function.get("parameters") if isinstance(function, dict) else None
        if isinstance(parameters, dict):
            if openai_host and _COMBINATORS.intersection(parameters):
                raise HandBack("a top-level schema combinator LiteLLM flattens")
            tool = {**tool, "function": {**function, "parameters": _clean_schema(parameters)}}
        out.append(tool)
    return out


@lru_cache(maxsize=64)
def _tools_unchanged(key: bytes) -> bool:
    tools = marshal.loads(key)
    try:
        return _strip_key(_clean_tools(tools, openai_host=True), "cache_control") == tools
    except (HandBack, RecursionError):
        return False  # The caller cleans its own copy and raises the error.


def _clean_openai_tools(tools: Any) -> list:
    """``_clean_tools`` without cache_control, remembering definitions that need no changes."""
    key = exact_key(tools)
    if key is not None and len(key) <= MAX_REPEATED_BYTES and _tools_unchanged(key):
        return list(tools)
    cleaned = _clean_tools(tools, openai_host=True)
    # Key names appear in the bytes as they are. The search is quicker than a walk.
    if key is not None and b"cache_control" not in key:
        return cleaned
    return _strip_key(cleaned, "cache_control")


@dataclass(frozen=True)
class _Request:
    family: Family
    upstream: str

    def build(self, payload: Mapping[str, Any], *, stream: bool) -> dict[str, Any]:
        """The body LiteLLM would send the provider, or :class:`HandBack`."""
        family, upstream = self.family, self.upstream
        # Omit unset top-level options just as the reference client does. Preserve
        # nested nulls (assistant content, nullable schemas, tool arguments).
        if any(v is None for v in payload.values()):
            payload = {k: v for k, v in payload.items() if v is not None}
        unknown = set(payload) - _PASSED - _DECIDED - _CONTROLS - family.extra_keys
        if unknown:
            raise HandBack(f"parameters outside the allow-list: {sorted(unknown)}")
        if "stream_options" in payload and not isinstance(payload["stream_options"], dict):
            raise HandBack("invalid stream_options")
        openai_wire = family.litellm_prefix == "openai/"
        openai_host = family.name == "openai"
        fresh = openai_host and new_model(upstream)
        gpt5 = openai_wire and (fresh or _gpt5(upstream))
        if openai_host:
            # LiteLLM picks its parameter rules by registry membership and name; outside the snapshot both are unknown.
            if upstream not in _openai_registry() and not fresh:
                raise UnknownChatModel("an OpenAI model outside the pinned registry snapshot")
            if re.match(r"o\d", upstream):
                raise HandBack("o-series: LiteLLM's o-series rules")
            if gpt5 and "search" in upstream:
                raise HandBack("GPT-5 search: LiteLLM's search parameter list")
            if upstream in ("gpt-4", "gpt-3.5-turbo-16k"):
                raise HandBack("no response_format on this model")
        elif openai_wire and (gpt5 or _OPENAI_LOOKALIKE.match(upstream)):
            raise HandBack("an OpenAI-named model on another host: LiteLLM's registry decides its rules")
        catalog = openai_host  # LiteLLM's is_openai_catalog_model: only registry models take user

        body = {k: v for k, v in payload.items() if k not in _CONTROLS and k not in _DECIDED}
        effort = payload.get("reasoning_effort")
        if effort is not None and not isinstance(effort, str):
            raise HandBack("a reasoning_effort object")
        if gpt5:
            # The original gpt-5 snapshot always reasons. Later releases have
            # different defaults, so don't extrapolate these rules to them.
            if effort == "none":
                if not _strict_schema_request(upstream, payload):
                    raise HandBack("unverified non-reasoning request")
            elif upstream == "gpt-5":
                for key in _GPT5_MAP_DEPENDENT:
                    body.pop(key, None)
                if body.get("temperature") != 1:
                    body.pop("temperature", None)
            elif (
                any(k in payload for k in _GPT5_MAP_DEPENDENT) or payload.get("temperature") not in (None, 1)
            ):
                raise HandBack("GPT-5/6 sampling parameters LiteLLM keeps or drops by its model map")
            if effort not in (None, "none") and effort not in _GPT5_PLAIN_EFFORT and not (
                fresh and effort in _EFFORTS
            ) and not (                upstream == "gpt-5" and effort in ("max", "low")
            ):
                raise HandBack("a GPT-5/6 effort LiteLLM checks against its model map")
            if upstream != "gpt-5" and payload.get("tools") and "tool_choice" in payload:
                if not (fresh or upstream in _GPT5_TOOL_SNAPSHOTS) or not _snapshot_function_choice(
                    payload["tools"], payload["tool_choice"]
                ):
                    raise HandBack("tool_choice, which LiteLLM keeps by its model map")
            for key in _GPT5_DROPPED:
                body.pop(key, None)
            if "max_tokens" in body:
                limit = body.pop("max_tokens")
                body.setdefault("max_completion_tokens", limit)
            for key in ("reasoning_effort", "verbosity"):
                if payload.get(key) is not None:
                    body[key] = payload[key]
        elif family.name == "openrouter":
            if effort is not None:
                body["reasoning_effort"] = "xhigh" if effort == "max" else effort
        elif not catalog and effort is not None:
            body["reasoning_effort"] = effort  # LiteLLM's OpenAIUnknownModelConfig forwards it
        if catalog and payload.get("user") is not None:
            body["user"] = payload["user"]  # only OpenAI's registry models take user

        messages = payload.get("messages")
        if not isinstance(messages, list) or not messages:
            raise HandBack("no messages")
        messages, unchecked = _translate_messages(messages)
        tools = body.get("tools")
        if openai_host and tools is not None:
            tools = body["tools"] = _clean_openai_tools(tools)
        elif openai_wire and tools is not None:
            tools = body["tools"] = _clean_tools(tools, openai_host=openai_host)
        if family.name == "openrouter":
            if any(s in upstream.lower() for s in _OPENROUTER_CACHE_MODELS):
                messages = [_move_cache_control(m) for m in messages]
            else:
                _strip_messages(messages, unchecked)
                if tools:
                    body["tools"] = _strip_key(tools, "cache_control")
        elif openai_host:
            _strip_messages(messages, unchecked)
        if not body.get("tools") and not body.get("functions"):
            body.pop("tool_choice", None)

        body.pop("messages")
        out: dict[str, Any] = {"model": upstream, "messages": messages, **body}
        if stream:
            out["stream"] = True
            out["stream_options"] = {**(payload.get("stream_options") or {}), "include_usage": True}
        elif family.stream_false:
            out["stream"] = False
            if "stream_options" in payload:
                out["stream_options"] = payload["stream_options"]
        if family.name == "openrouter":
            out.setdefault("usage", {"include": True})
        return out


# --- the answer ----------------------------------------------------------------------------------------------


def _with_reasoning_content(container: Any) -> None:
    """Expose reasoning under the field used by the Gemini translator."""
    if not isinstance(container, dict) or "reasoning_content" in container:
        return
    if isinstance(container.get("reasoning"), str):
        container["reasoning_content"] = container["reasoning"]


def _error_event(message: str, code: Any) -> bytes:
    """Represent a stream failure with an ``error`` object and no ``choices``."""
    event = {"error": {"message": message, "type": None, "param": None, "code": str(code)}}
    return b"data: " + json.dumps(event, separators=(",", ":")).encode() + b"\n\n"


def _provider_error(value: Any) -> tuple[int, str]:
    error = value.get("error") if isinstance(value, dict) else None
    if not isinstance(error, dict):
        return 502, str(error)
    code = error.get("code")
    status = code if isinstance(code, int) and 400 <= code <= 599 else 502
    return status, str(error.get("message") or error)


_encode_event = json.JSONEncoder(separators=(",", ":"), ensure_ascii=False).encode


def _replace_event_data(raw: bytes, event: dict) -> bytes:
    """Preserve SSE envelope fields such as id and event, even for folded JSON."""
    payload = b"data: " + _encode_event(event).encode()
    if raw.startswith(b"data:") and raw.endswith(b"\n\n") and b"\n" not in raw[:-2]:
        return payload + b"\n\n"
    output = []
    for line in raw.splitlines(keepends=True):
        if line.lstrip().startswith(b"data:"):
            if payload:
                output.append(payload + line[len(line.rstrip(b"\r\n")):])
                payload = b""
        else:
            output.append(line)
    return b"".join(output)


class _Relay:
    """The provider's SSE as the leaf returns it (module docstring); feed and finish as ``transport.Translator``."""

    __slots__ = ("_ended", "_events", "_from", "_model", "_secrets", "_started", "_to", "_upstream")

    def __init__(self, model: str, *, secrets: tuple[str, ...]) -> None:
        self._events = streams.SseEvents(request_decoder())
        self._model = model
        self._secrets = secrets
        self._upstream: str | None = None
        self._from: bytes | None = None
        self._to = b'"model":' + json.dumps(model).encode()
        self._started = False
        self._ended = False

    def feed(self, chunk: bytes) -> bytes:
        # Most reads hold one compact delta. Skip the frame when only its prefix can change.
        if (self._started and not self._ended and self._events.whole(chunk) and chunk.find(b'"error"') < 0
                and chunk.find(b"\\u00") < 0  # A name can be written with escapes.
                and (out := self._compact(chunk)) is not None):
            return out
        return self._emit(self._events.feed(chunk))

    def finish(self) -> bytes:
        tail = self._events.finish()
        return self._emit([tail] if tail is not None else [])

    def _emit(self, frames: list[SseFrame]) -> bytes:
        try:
            return self._translate_frames(frames)
        except (RecursionError, UnicodeEncodeError) as exc:
            error = UnusableReply("the provider's stream event could not be decoded")
            error.delivered = exc.delivered
            raise error from exc

    def _translate_frames(self, frames: list[SseFrame]) -> bytes:
        out: list[bytes] = []
        try:
            self._append(frames, out)
        except Exception as exc:
            exc.delivered = b"".join(out)  # See streams.each_event.
            raise
        return b"".join(out)

    def _append(self, frames: list[SseFrame], out: list[bytes]) -> None:
        for frame in frames:
            if self._ended:
                break
            raw = frame.raw
            # A leading data field guarantees a payload. Keep it lazy for the
            # compact translation path, which only needs the wire bytes.
            if not raw.startswith(b"data:") and frame.data is None:
                continue  # a comment (": OPENROUTER PROCESSING") or an empty event: LiteLLM sends neither
            if (raw.find(b'"error"') >= 0 or raw.find(b"\\u00") >= 0) and isinstance(event := frame.event, dict) and "error" in event:
                status, message = _provider_error(event)
                if not self._started:
                    raise errors.stream_error(status, errors.mask(message, self._secrets))
                out.append(_error_event(errors.mask(message, self._secrets), status))
                self._ended = True  # LiteLLM ends the stream at its error event, with no [DONE]
                continue
            self._started = True
            out.append(self._translate(frame))

    def _compact(self, raw: bytes) -> bytes | None:
        # Compact OpenAI deltas put the model before any nested object or array.
        # Only edit that prefix and the terminal usage field. A nested tool,
        # annotation or vendor payload can have its own model and usage.
        if self._from and raw.startswith(b"data: {") and raw.find(b'"reasoning"') < 0:
            index = raw.find(self._from)
            if (index >= 7 and raw.find(b"{", 7, index) < 0 and raw.find(b"[", 7, index) < 0
                    and (raw.find(b'"usage"') < 0 or raw.endswith(b',"usage":null}\n\n'))):
                if raw.endswith(b',"usage":null}\n\n'):
                    raw = raw[:-len(b',"usage":null}\n\n')] + b"}\n\n"
                return raw.replace(self._from, self._to, 1) if self._from != self._to else raw
        return None

    def _translate(self, frame: SseFrame) -> bytes:
        raw = frame.raw
        if (out := self._compact(raw)) is not None:
            return out
        event = frame.event
        if event is None:
            return raw
        changed = False
        upstream = event.get("model")
        if isinstance(upstream, str):
            if upstream != self._upstream:
                self._upstream = upstream
                self._from = b'"model":' + json.dumps(upstream).encode()
            if upstream != self._model:
                event["model"] = self._model
                changed = True
        if "usage" in event and event["usage"] is None:
            del event["usage"]
            changed = True
        choices = event.get("choices") or []
        if not isinstance(choices, list):
            raise UnusableReply("the provider's stream event has invalid choices")
        for choice in choices:
            delta = choice.get("delta") if isinstance(choice, dict) else None
            if isinstance(delta, dict) and "reasoning" in delta:
                _with_reasoning_content(delta)
                changed = True
        return _replace_event_data(raw, event) if changed else raw


def _relay_chunks(
    opened: transport.ProviderStream, model: str, secrets: tuple[str, ...], *, metrics=None,
) -> AsyncIterator[bytes]:
    """Relay the stream and end it with an error event if the provider's connection breaks."""
    def broken(exc: httpx.HTTPError) -> bytes:
        detail = errors.mask(transport_error_detail(exc), secrets)
        return _error_event(f"provider stream for {model} broke: {detail}", 500)

    if metrics is None and opened.end_errors_with(broken):
        return opened
    return _relay_with(opened, broken, metrics)


async def _relay_with(opened: transport.ProviderStream, broken, metrics) -> AsyncIterator[bytes]:
    """Relay the stream and release the in-flight gauge when it closes."""
    if metrics is not None:
        metrics.gateway_inflight_inc()
    try:
        async for chunk in opened:
            yield chunk
    except httpx.HTTPError as exc:
        yield broken(exc)
    finally:
        if metrics is not None:
            metrics.gateway_inflight_dec()
        await opened.aclose()


# --- the adapter ---------------------------------------------------------------------------------------------


class OpenAIChatSender:
    """Send Chat requests with optional metrics and response checks."""

    _stream_relay = _Relay
    _contract_modes = ("off", "observe", "enforce")

    def __init__(self, base_url: str | None = None, *, standalone_contract: str | None) -> None:
        self.base_url = base_url.rstrip("/") if base_url else None
        if standalone_contract not in self._contract_modes:
            raise ValueError("Invalid GATEWAY_RESPONSE_CONTRACT")
        self.standalone_contract = standalone_contract

    def _metrics(self):
        return None

    @staticmethod
    def _metric_model(model: str) -> str:
        return model

    def _enforce_contract(self, payload, completion: GatewayCompletion) -> None:
        from ..gateway_core import contracts

        contracts.enforce_contract(payload, completion.body, self.standalone_contract, headers=completion.headers)

    def _stream_contract(self):
        from ..gateway_core import contracts

        return self.standalone_contract, contracts.contract_stream

    @staticmethod
    def build_request(family: Family, upstream: str, payload: Mapping[str, Any], *, stream: bool) -> dict[str, Any]:
        return _Request(family, upstream).build(payload, stream=stream)

    def _url(self, family: Family) -> str:
        if self.base_url is None:
            return f"{family.api_base}/chat/completions"
        return f"{self.base_url}{urlsplit(family.api_base).path}/chat/completions"

    def _headers(self, family: Family, key: str | None = None) -> dict[str, str]:
        headers = {"content-type": "application/json", "accept": family.accept}
        if key is not None:
            headers["authorization"] = f"Bearer {key}"
        return headers

    async def send_chat(
        self, payload: dict[str, Any], family: Family, upstream: dict[str, Any] | Dispatch, key: str,
        *, timeout: float, verify_wire_json: bool = False,
    ) -> GatewayCompletion:
        metrics = self._metrics()

        model, secrets = payload["model"], (key,)
        content = upstream.content if isinstance(upstream, Dispatch) else _encode(upstream)
        if metrics is not None:
            metrics.gateway_inflight_inc()
        try:
            response = await transport.send(
                self._url(family), headers=self._headers(family, key), content=content,
                timeout=timeout, secrets=secrets, **({"pin": family.pin} if family.pin else {}),
            )
        except GatewayError as exc:
            if metrics is not None:
                metrics.record_gateway_request(self._metric_model(model), exc.status_code)
            raise
        finally:
            if metrics is not None:
                metrics.gateway_inflight_dec()
        if metrics is not None:
            metrics.record_gateway_request(self._metric_model(model), response.status_code)
        wire_json_verified = False
        receipt = current_settlement()
        try:
            if verify_wire_json or receipt is not None:
                try:
                    body = strict_json(response.content)
                except (ValueError, RecursionError):
                    # Preserve the existing response and spend behavior, but never
                    # disclose a price derived from ambiguous wire counters.
                    if receipt is not None:
                        receipt.ambiguous = True
                else:
                    wire_json_verified = True
            if not wire_json_verified:
                body = decode_reply(response.content)
        except (ValueError, RecursionError) as exc:
            raise UnusableReply(f"non-JSON response from the provider: {exc}") from exc
        if not isinstance(body, dict):
            raise UnusableReply("the provider's response is not a JSON object")
        if "error" in body and not body.get("choices"):
            status, message = _provider_error(body)
            raise GatewayError(status, errors.mask(message, secrets), headers=dict(response.headers), upstream=True)
        # Charge for measured usage at configured rates. Ignore provider-supplied costs.
        body.pop("_studio_response_cost_usd", None)
        body["model"] = model
        choices = body.get("choices")
        if isinstance(choices, list):
            for choice in choices:
                if isinstance(choice, dict):
                    _with_reasoning_content(choice.get("message"))
        completion = GatewayCompletion(
            body=body, served_model=model, fallback_count=0, retry_count=0,
            headers=transport.header_dict(response), wire_json_verified=wire_json_verified,
        )
        self._enforce_contract(payload, completion)
        return completion

    def compose(self, family: Family, upstream: dict[str, Any]) -> Dispatch:
        return self.compose_encoded(family, _encode(upstream), upstream.get("model"))

    def compose_encoded(self, family: Family, content: bytes, model: str | None) -> Dispatch:
        return Dispatch(self._url(family), tuple(self._headers(family).items()), content, model, family.pin)

    async def send_stream(
        self, payload: Mapping[str, Any], family: Family, upstream: dict[str, Any] | Dispatch, key: str,
        *, timeout: float,
    ) -> GatewayStream:
        """Use the original model and tools in payload when interpreting the provider stream."""
        metrics = self._metrics()

        model, secrets = payload["model"], (key,)
        from .. import response_contract

        mode, check = self._stream_contract()
        # Enforce can hold role-only events while waiting for a meaningful delta.
        # Include that wait in the original standalone first-response budget.
        deadline = None
        if self.standalone_contract == "enforce" and not response_contract.declares_tools(payload):
            deadline = asyncio.get_running_loop().time() + timeout
        relay = self._stream_relay(model, secrets=secrets)
        opened_at = time.perf_counter()
        try:
            dispatch = upstream if isinstance(upstream, Dispatch) else self.compose(family, upstream)
            opened = await transport.open_stream(
                dispatch.url, headers=dict(dispatch.headers, authorization=f"Bearer {key}"), content=dispatch.content,
                timeout=timeout, translate=relay, secrets=secrets, **({"pin": dispatch.pin} if dispatch.pin else {}),
            )
        except GatewayError as exc:
            if metrics is not None:
                metrics.record_gateway_request(self._metric_model(model), exc.status_code)
            raise
        if metrics is not None:
            metrics.record_gateway_request(self._metric_model(model), opened.response.status_code)
            metrics.observe_chat_stage("gateway_ttft", time.perf_counter() - opened_at, stream=True)
        relay_chunks = _relay_chunks(opened, model, secrets, metrics=metrics)
        chunks = relay_chunks
        owner = opened
        if mode != "off" and not response_contract.declares_tools(payload):
            if deadline is None:
                chunks = await check(chunks, payload, mode)
            else:
                try:
                    async with asyncio.timeout_at(deadline):
                        chunks = await check(chunks, payload, mode)
                except TimeoutError as exc:
                    raise errors.transport_error(exc, secrets=secrets, accepted=True) from exc
            # Enforce may already have advanced the relay before the caller takes ownership.
            if mode == "enforce":
                owner = relay_chunks
        return GatewayStream(chunks=_OwnedStream(chunks, owner), served_model=model, fallback_count=0, retry_count=0,
                             headers=dict(opened.response.headers))
