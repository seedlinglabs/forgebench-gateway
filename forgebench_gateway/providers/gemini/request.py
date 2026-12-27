"""Text and function chat requests for Gemini 2.5, 3 and latest aliases on AI Studio and Vertex.

Adapted from LiteLLM 1.105.1 (see LICENSE.litellm), llms/vertex_ai/gemini/
{transformation,vertex_and_google_ai_studio_gemini}.py and
litellm_core_utils/prompt_templates/factory.py. No media fetches or implicit caching.
"""

import json
from copy import deepcopy
from itertools import groupby

from ..strict_schema import StrictScalarFormat, closed_object_schema

from . import translate_functions

_GEMMA_2 = frozenset({"gemini-gemma-2-27b-it", "gemini-gemma-2-9b-it"})

# LiteLLM 1.105.1 treats these Developer aliases as Gemini 3+ on the wire.
_DEVELOPER_LATEST = frozenset(
    {
        "gemini-flash-latest",
        "gemini-flash-lite-latest",
        "gemini-pro-latest",
    }
)


def _is_modern(model: str) -> bool:
    # The pinned Developer translator also applies v1alpha and temperature
    # 1.0 to these exact catalog IDs, regardless of Gemma's generation.
    return (
        model.startswith("gemini-3")
        or model in _DEVELOPER_LATEST
        or model in _GEMMA_2
    )


_PLACEHOLDER = "c2tpcF90aG91Z2h0X3NpZ25hdHVyZV92YWxpZGF0b3I="
_GENERATION = {
    "temperature": "temperature",
    "top_p": "top_p",
    "top_k": "top_k",
    "seed": "seed",
    "max_tokens": "max_output_tokens",
    "max_completion_tokens": "max_output_tokens",
    "n": "candidate_count",
    "logprobs": "responseLogprobs",
    "top_logprobs": "logprobs",
    "frequency_penalty": "frequency_penalty",
    "presence_penalty": "presence_penalty",
}
_ALLOWED = set(_GENERATION) | {
    "model",
    "messages",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "reasoning_effort",
    "stop",
    "service_tier",
}


def _texts(content):
    if isinstance(content, str):
        return [content]
    if not isinstance(content, list) or any(
        item.get("type") != "text"
        or not isinstance(item.get("text"), str)
        or item.keys() - {"type", "text"}
        for item in content
    ):
        raise ValueError("Expected text content")
    return [item["text"] for item in content]


def _frozen(value):
    """A hashable form of a JSON value. Two forms are equal exactly when the values are."""
    if isinstance(value, dict):
        return frozenset([(key, _frozen(item)) for key, item in value.items()])
    if isinstance(value, list):
        return tuple([_frozen(item) for item in value])
    return value


# Up to this many parts, comparing them all is quicker than hashing.
_FEW_PARTS = 16


class _TurnCalls:
    """Appends the calls of one model turn to its parts, except calls it already has."""

    def __init__(self, parts):
        self.parts = parts
        self.seen = set()
        self.read = 0  # Parts already in seen.

    def add(self, functions):
        for part in functions:
            if not self._has(part["function_call"]):
                self.parts.append(part)

    def _has(self, call):
        parts = self.parts
        if len(parts) > _FEW_PARTS and self.seen is not None:
            try:
                for part in parts[self.read:]:
                    if "function_call" in part:
                        self.seen.add(_frozen(part["function_call"]))
                self.read = len(parts)
                return _frozen(call) in self.seen
            except (RecursionError, TypeError):  # Arguments nested too deeply to walk here.
                self.seen = None
        return any(part.get("function_call") == call for part in parts)


def _assistant(message, parts, names, modern, turn):
    if message.get("images") or message.get("function_call"):
        raise ValueError("Unsupported assistant content")
    if message.get("reasoning_content") is not None:
        parts.append({"thought": True, "text": message["reasoning_content"]})
    for block in message.get("thinking_blocks") or []:
        if block["type"] != "thinking":
            raise ValueError("Unsupported thinking block")
        if block.get("signature") is not None:
            text = block["thinking"]
            try:
                payload = json.loads(text)
            except ValueError:
                payload = None
            if isinstance(payload, dict):
                raise ValueError("Structured thinking is unsupported")
            parts.append({"thoughtSignature": block["signature"], "text": text})

    calls = message.get("tool_calls") or []
    if calls:
        names.clear()
    signed = set()
    functions = []
    for call in calls:
        if call.get("type", "function") != "function":
            raise ValueError("Expected a function call")
        function = call["function"]
        call_id = call["id"]
        clean_id, _, embedded = call_id.partition("__thought__")
        signature = (
            (call.get("provider_specific_fields") or {}).get("thought_signature")
            or (function.get("provider_specific_fields") or {}).get("thought_signature")
            or embedded
        )
        args = (
            json.loads(function["arguments"])
            if function.get("arguments")
            else {"type": "object"}
        )
        if not isinstance(args, dict) or not clean_id or not function["name"]:
            raise ValueError("Invalid function call")
        names[call_id] = function["name"]
        invoke = {"name": function["name"], "args": args}
        if modern:
            invoke["id"] = clean_id
        part = {"function_call": invoke}
        if signature:
            signed.add(signature)
            part["thoughtSignature"] = signature
        elif modern and not functions:
            part["thoughtSignature"] = _PLACEHOLDER
        functions.append(part)

    fields = message.get("provider_specific_fields") or {}
    if fields.keys() - {"thought_signatures"}:
        raise ValueError("Unsupported assistant metadata")
    signatures = fields.get("thought_signatures") or []
    content = message.get("content")
    if content is not None:
        for text in _texts(content):
            part = {"text": text}
            if isinstance(content, str) and signatures and signatures[0] not in signed:
                part["thoughtSignature"] = signatures[0]
            parts.append(part)
    turn.add(functions)


def _result(message, names, modern):
    call_id = message["tool_call_id"]
    name = names.get(call_id) or message.get("name")
    text = "".join(_texts(message["content"]))
    if not name or text[:11].lower() == "data:image/":
        raise ValueError("Expected a named text tool result")
    try:
        parsed = json.loads(text) if text.lstrip().startswith("{") else None
    except ValueError:
        parsed = None
    result = {
        "name": name,
        "response": parsed if isinstance(parsed, dict) else {"content": text},
    }
    if modern:
        result["id"] = call_id.partition("__thought__")[0]
    return {"function_response": result}


_MESSAGE_FIELDS = frozenset({
    "role", "content", "name", "tool_call_id", "tool_calls", "images",
    "reasoning_content", "thinking_blocks", "provider_specific_fields",
})


def _history(messages, modern):
    if not isinstance(messages, list) or not messages:
        raise ValueError("Expected messages")
    system, turns, contents = [], [], []
    for msg in messages:
        if not msg.keys() <= _MESSAGE_FIELDS:
            raise ValueError("Unsupported message fields")
        if msg["role"] == "system":
            system.append({"text": "".join(_texts(msg["content"]))})
        else:
            turns.append(msg)
    names = {}
    for role, group in groupby(turns, key=lambda msg: msg["role"]):
        parts = []
        turn = _TurnCalls(parts)
        for msg in group:
            if role == "user":
                content = msg["content"]
                parts.extend(
                    {"text": s}
                    for s in _texts(content)
                    if s or isinstance(content, str)
                )
            elif role == "assistant":
                _assistant(msg, parts, names, modern, turn)
            elif role == "tool":
                parts.append(_result(msg, names, modern))
            else:
                raise ValueError("Unsupported message role")
        if parts:
            contents.append(
                {"role": "model" if role == "assistant" else "user", "parts": parts}
            )
    data = {
        "contents": contents
        or [{"role": "user", "parts": [{"text": " " if turns else "."}]}]
    }
    if system:
        data["system_instruction"] = {"parts": system}
    return data


def _thinking(effort, model, modern):
    if isinstance(effort, dict):
        effort = effort["effort"]
    minimum = 512 if "flash-lite" in model else 1 if "flash" in model else 128
    budgets = {
        "none": 0,
        "disable": 0,
        "minimal": minimum,
        "low": 1024,
        "medium": 2048,
        "high": 4096,
    }
    enabled = bool(budgets[effort])
    if modern:
        level = "minimal" if "flash" in model else "low"
        if effort in ("low", "medium", "high"):
            level = effort
        return {"thinkingLevel": level, "includeThoughts": enabled}
    return {"thinkingBudget": budgets[effort], "includeThoughts": enabled}


def gemini_schema_format(body):
    # Only explicit schemas require schema validation.
    fmt = body["response_format"]
    return isinstance(fmt, dict) and fmt.get("type") == "json_schema"


# Express and service-account routes may share an ID but accept different schemas.
_STRICT_COMMON = frozenset({
    "gemini-3.1-flash-lite", "gemini-3-flash-preview", "gemini-3.1-pro-preview",
    "gemini-3.5-flash", "gemini-3.5-flash-lite", "gemini-3.6-flash",
    "gemini-3.7-flash", "gemini-3.8-flash",
})
_STRICT_VERTEX = _STRICT_COMMON | {"gemini-3.1-pro-preview-customtools"}
_STRICT_ROUTES = {
    "": _STRICT_COMMON | {"gemini-2.5-flash"},
    "vertex-": _STRICT_VERTEX | {"gemini-3.8-flash-cyber"},
    "vertex-express-": _STRICT_VERTEX | {
        "gemini-2.5-flash", "gemini-2.5-flash-lite", "gemini-2.5-pro",
    },
}

# Standalone routes accept any closed object schema on these chat models. The
# pinned catalog lists each with supports_response_schema, and LiteLLM sends
# their schemas as response_json_schema. It converts them for the latest aliases.
_SCHEMA_MODELS = frozenset({"gemini-3.1-flash-lite-preview"}).union(*_STRICT_ROUTES.values())
# Fields the OpenAI SDK's parse() and stream() helpers add to a reply.
_SDK_NULLS = ("refusal", "annotations", "audio", "function_call")


def _direct_params(body):
    """Use the original text and arguments, ignoring parsed SDK copies."""
    messages = body["messages"]
    if not isinstance(messages, list):
        raise ValueError("Expected messages")
    params = {k: v for k, v in body.items() if v is not None}
    if params.get("response_format") == {"type": "text"}:
        del params["response_format"]
    # Only top-level message fields change here and in Gemma's role conversion.
    # Tool translation makes its own copy before rewriting the schemas.
    params["messages"] = []
    for original in messages:
        message = original.copy()
        if message["role"] == "assistant":
            message.pop("parsed", None)
            for field in _SDK_NULLS:
                if field in message and message[field] is None:
                    del message[field]
        params["messages"].append(message)
    return params


def _direct_schema(body, model):
    if model not in _SCHEMA_MODELS:
        raise ValueError("Unsupported response format")
    return closed_object_schema(body["response_format"])


def _strict_schema(body, model):
    # Pinned against LiteLLM 1.105.1 on both Developer and Vertex.
    messages = body["messages"]
    options = body.get("stream_options")
    fmt = body["response_format"]
    output = StrictScalarFormat(fmt)
    if not (
        any(
            model in models and body.get("model", model) == prefix + model
            for prefix, models in _STRICT_ROUTES.items()
        )
        and not body.keys() - {
            "model", "messages", "max_tokens", "stream", "stream_options", "response_format"
        }
        and type(body.get("max_tokens")) is int and body["max_tokens"] > 0
        and type(body.get("stream", False)) is bool
        and (
            "stream_options" not in body
            or (
                body.get("stream") is True and isinstance(options, dict)
                and options.keys() == {"include_usage"}
                and type(options["include_usage"]) is bool
            )
        )
        and isinstance(messages, list) and len(messages) == 1
        and messages[0].keys() == {"role", "content"}
        and messages[0]["role"] == "user"
        and isinstance(messages[0]["content"], str) and messages[0]["content"]
        and output.is_valid()
        # Only Gemini reserves these property names.
        and output.props.keys().isdisjoint(("strict", "$ref", "$defs", "definitions"))
    ):
        raise ValueError("Unsupported response format")
    return output.schema


def _request(body, model, *, direct=False):
    if model in _GEMMA_2:
        if body.keys() - {
            "model",
            "messages",
            "stream",
            "stream_options",
            "temperature",
            "top_p",
            "top_k",
            "max_tokens",
            "max_completion_tokens",
            "stop",
        }:
            raise ValueError("Unsupported Gemma 2 parameter")
        # LiteLLM folds leading system text into the first user turn.
        messages = body["messages"]
        if not isinstance(messages, list):
            raise ValueError("Expected Gemma 2 messages")
        seen_user = False
        for message in messages:
            role = message["role"]
            if message.keys() - {"role", "content"} or not _texts(message["content"]):
                raise ValueError("Expected text-only Gemma 2 history")
            if role == "system" and not seen_user:
                message["role"] = "user"
            elif role == "user":
                seen_user = True
            elif role != "assistant" or not seen_user:
                raise ValueError("Unsupported Gemma 2 role")
        if not seen_user:
            raise ValueError("Expected a Gemma 2 user turn")
    elif model == "gemini-robotics-er-2-preview":
        if body.keys() - {
            "model",
            "messages",
            "stream",
            "stream_options",
            "max_tokens",
            "temperature",
            "top_p",
        }:
            raise ValueError("Unsupported Robotics request")
    elif model in _DEVELOPER_LATEST:
        # Reject unsupported controls instead of silently dropping them.
        unsupported = {
            "frequency_penalty",
            "presence_penalty",
            "parallel_tool_calls",
            "logprobs",
            "top_logprobs",  # Response translators omit log probabilities.
        }
        if body.keys() - _ALLOWED or body.keys() & unsupported:
            raise ValueError("Unsupported Gemini latest parameter")
        effort = body.get("reasoning_effort")
        if isinstance(effort, dict) and effort.keys() != {"effort"}:
            raise ValueError("Unsupported Gemini reasoning options")
    elif body.keys() - _ALLOWED or not model.startswith(
        ("gemini-2.5-", "gemini-3-", "gemini-3.")
    ):
        raise ValueError("Unsupported Gemini request or model")
    modern = _is_modern(model)
    data = _history(body["messages"], modern)
    config = {}
    for key, value in body.items():
        if key in ("frequency_penalty", "presence_penalty") and (
            modern or model == "gemini-2.5-pro-preview-06-05"
        ):
            continue
        if key in _GENERATION:
            config[_GENERATION[key]] = value
    if modern:
        config.setdefault("temperature", 1.0)
    if "stop" in body:
        stop = body["stop"]
        if not isinstance(stop, (list, str)):
            raise ValueError("Unsupported stop")
        config["stop_sequences"] = [stop] if isinstance(stop, str) else stop
    if "reasoning_effort" in body:
        config["thinkingConfig"] = _thinking(body["reasoning_effort"], model, modern)
    if "response_format" in body:
        if body["response_format"] != {"type": "json_object"}:
            schema = _direct_schema if direct else _strict_schema
            config["response_json_schema"] = schema(body, model)
        config["response_mime_type"] = "application/json"
    if config:
        data["generationConfig"] = config
    if "service_tier" in body:
        if body["service_tier"] != "default":
            raise ValueError("Unsupported service tier")
        data["serviceTier"] = "standard"
    if body.get("tools"):
        tools = body["tools"]
        if not isinstance(tools, list) or any(
            tool.get("type") != "function" or not tool["function"]["name"]
            for tool in tools
        ):
            raise ValueError("Expected function tools")
        data["tools"] = translate_functions(tools)
    if "tool_choice" in body:
        choice = body["tool_choice"]
        if isinstance(choice, dict) and choice.get("type") == "function":
            calling = {
                "mode": "ANY",
                "allowed_function_names": [choice["function"]["name"]],
            }
        else:
            calling = {
                "mode": {"auto": "AUTO", "none": "NONE", "required": "ANY"}[choice]
            }
        data["toolConfig"] = {"functionCallingConfig": calling}
    return data


def gemini_request(body: dict, model: str, *, direct: bool = False) -> dict:
    """Return a new generateContent request, raising ValueError for unsupported shapes.

    The direct flag selects how to validate explicit schemas.
    """
    try:
        if direct:
            params = _direct_params(body)
        elif "response_format" in body and gemini_schema_format(body):
            params = deepcopy(body)
        else:
            params = {k: deepcopy(v) for k, v in body.items() if v is not None}
        return _request(params, model.rsplit("/", 1)[-1], direct=direct)
    except (TypeError, AttributeError, KeyError, IndexError, RecursionError) as exc:
        raise ValueError("Unsupported Gemini request") from exc
