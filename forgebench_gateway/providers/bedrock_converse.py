"""Bedrock Converse chat with a route-supplied Bedrock bearer key."""

import json
import re
import time
import uuid
from typing import Any
from urllib.parse import quote

from ..gateway_core.errors import GatewayError, UnusableReply
from ..gateway_core.results import GatewayCompletion, GatewayStream
from . import errors, transport

_FIELDS = {
    "model",
    "messages",
    "stream",
    "stream_options",
    "n",
    "temperature",
    "top_p",
    "stop",
    "max_tokens",
    "max_completion_tokens",
    "tools",
    "tool_choice",
}
_REASONS = {
    "end_turn": "stop",
    "stop_sequence": "stop",
    "max_tokens": "length",
    "tool_use": "tool_calls",
    "content_filtered": "content_filter",
    "guardrail_intervened": "content_filter",
}
_INVALID = (KeyError, TypeError, ValueError, AttributeError, RecursionError)


def _require(condition):
    if not condition:
        raise ValueError


def _identifier(value):
    _require(re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", value))
    return value


def _text(content):
    if isinstance(content, str):
        content = [{"type": "text", "text": content}]
    _require(isinstance(content, list) and content)
    blocks = []
    for part in content:
        _require(part.keys() == {"type", "text"} and part["type"] == "text")
        _require(isinstance(part["text"], str) and part["text"].strip())
        blocks.append({"text": part["text"]})
    return blocks


def _tools(tools, choice):
    _require(isinstance(tools, list) and tools)
    config = {"tools": []}
    names = set()
    for tool in tools:
        _require(tool.keys() == {"type", "function"} and tool["type"] == "function")
        fn = tool["function"]
        _require(not fn.keys() - {"name", "description", "parameters"})
        name = _identifier(fn["name"])
        _require(name not in names)
        names.add(name)
        # Bedrock requires an object schema even for a function with no arguments.
        schema = fn.get("parameters", {})
        if schema == {}:
            schema = {"type": "object"}
        _require(schema.get("type") == "object")
        schema = {"properties": {}, "required": [], **schema}
        spec = {"name": name, "description": name, "inputSchema": {"json": schema}}
        if "description" in fn:
            _require(isinstance(fn["description"], str) and fn["description"].strip())
            spec["description"] = fn["description"]
        config["tools"].append({"toolSpec": spec})
    if choice in ("auto", "required"):
        config["toolChoice"] = {"auto" if choice == "auto" else "any": {}}
    elif choice is not None:
        _require(choice.keys() == {"type", "function"} and choice["type"] == "function")
        fn = choice["function"]
        _require(fn.keys() == {"name"} and fn["name"] in names)
        config["toolChoice"] = {"tool": {"name": fn["name"]}}
    return config


def _history(messages, has_tools):
    _require(isinstance(messages, list) and messages)
    system, history = [], []
    pending = {}
    for msg in messages:
        role = msg["role"]
        if role == "tool":
            _require(not msg.keys() - {"role", "content", "tool_call_id", "name"})
            call_id = msg["tool_call_id"]
            name = pending.pop(call_id)
            _require("name" not in msg or msg["name"] == name)
            result = {"toolUseId": call_id, "content": _text(msg["content"])}
            if history[-1]["role"] == "assistant":
                history.append({"role": "user", "content": []})
            history[-1]["content"].append({"toolResult": result})
            continue
        _require(not pending)
        if role == "system":
            _require(not history and msg.keys() == {"role", "content"})
            system.extend(_text(msg["content"]))
            continue
        _require(role in ("user", "assistant"))
        _require(role == "user" or history)
        if "tool_calls" in msg:
            _require(has_tools and role == "assistant")
            _require(not msg.keys() - {"role", "content", "tool_calls"})
            blocks = [] if msg.get("content") in (None, "") else _text(msg["content"])
            calls = msg["tool_calls"]
            _require(isinstance(calls, list) and calls)
            for call in calls:
                _require(
                    call.keys() == {"id", "type", "function"}
                    and call["type"] == "function"
                )
                call_id = _identifier(call["id"])
                _require(call_id not in pending)
                fn = call["function"]
                _require(
                    fn.keys() == {"name", "arguments"}
                    and isinstance(fn["arguments"], str)
                )
                args = json.loads(fn["arguments"])
                _require(isinstance(args, dict))
                pending[call_id] = _identifier(fn["name"])
                blocks.append(
                    {
                        "toolUse": {
                            "toolUseId": call_id,
                            "name": pending[call_id],
                            "input": args,
                        }
                    }
                )
        else:
            _require(msg.keys() == {"role", "content"})
            blocks = _text(msg["content"])
        history.append({"role": role, "content": blocks})
    _require(history and not pending)
    return history, system


def _encode(body):
    _require(not body.keys() - _FIELDS and type(body.get("stream", False)) is bool)
    if "stream_options" in body:
        options = body["stream_options"]
        _require(
            body.get("stream")
            and not options.keys() - {"include_usage"}
            and type(options.get("include_usage", True)) is bool
        )
    _require(isinstance(body["model"], str) and body["model"].strip())
    _require(type(body.get("n", 1)) is int and body.get("n", 1) == 1)
    _require("tool_choice" not in body or "tools" in body)
    messages, system = _history(body["messages"], "tools" in body)
    request = {"messages": messages}
    if system:
        request["system"] = system
    if "tools" in body:
        request["toolConfig"] = _tools(body["tools"], body.get("tool_choice"))
    config = {}
    for source, target in (("temperature", "temperature"), ("top_p", "topP")):
        if source in body:
            value = body[source]
            _require(type(value) in (int, float) and 0 <= value <= 1)
            config[target] = value
    for field in ("max_tokens", "max_completion_tokens"):
        if field in body:
            _require(
                "maxTokens" not in config
                and type(body[field]) is int
                and body[field] > 0
            )
            config["maxTokens"] = body[field]
    if "stop" in body:
        stops = body["stop"]
        if isinstance(stops, str):
            stops = [stops]
        _require(isinstance(stops, list) and 1 <= len(stops) <= 4)
        _require(all(isinstance(stop, str) and stop for stop in stops))
        config["stopSequences"] = stops
    request["inferenceConfig"] = config
    return json.dumps(request, allow_nan=False, ensure_ascii=False).encode()


def _usage(data):
    raw, output = data["inputTokens"], data["outputTokens"]
    read = data.get("cacheReadInputTokens", 0)
    # cacheDetails partitions the write count. Never add it to the aggregate.
    breakdown = data.get("cacheDetails", [])
    _require(isinstance(breakdown, list))
    by_ttl = {}
    for item in breakdown:
        ttl, count = item["ttl"], item["inputTokens"]
        _require(isinstance(ttl, str) and ttl and ttl not in by_ttl)
        _require(type(count) is int and count >= 0)
        by_ttl[ttl] = count
    subtotal = sum(by_ttl.values())
    write = data.get("cacheWriteInputTokens", subtotal)
    _require(all(type(v) is int and v >= 0 for v in (raw, output, read, write)))
    _require(not breakdown or subtotal == write)
    prompt = raw + read + write
    total = data.get("totalTokens", prompt + output)
    _require(type(total) is int and total == prompt + output)
    usage = {
        "prompt_tokens": prompt,
        "completion_tokens": output,
        "total_tokens": total,
    }
    # Metering distinguishes an unreported counter from an explicit zero.
    details = {}
    if "cacheReadInputTokens" in data:
        details["cached_tokens"] = read
    if "cacheWriteInputTokens" in data or "cacheDetails" in data:
        details["cache_creation_tokens"] = write
    if "1h" in by_ttl:
        details["cache_creation_token_details"] = {
            "ephemeral_1h_input_tokens": by_ttl["1h"]
        }
    if details:
        usage["prompt_tokens_details"] = details
    return usage


def _decode(raw, alias, tools):
    data = json.loads(raw)
    errors.raise_reported_error(data, "Invalid Bedrock Converse response")
    reason = _REASONS[data["stopReason"]]
    message = data["output"]["message"]
    _require("error" not in data and message["role"] == "assistant")
    parts = message["content"]
    _require(isinstance(parts, list) and parts)
    text, calls = [], []
    names = {tool["function"]["name"] for tool in tools}
    seen = set()
    for part in parts:
        if part.keys() == {"text"}:
            _require(isinstance(part["text"], str))
            text.append(part["text"])
        else:
            _require(part.keys() == {"toolUse"})
            use = part["toolUse"]
            _require(use["name"] in names)
            call_id = _identifier(use["toolUseId"])
            _require(call_id not in seen and isinstance(use["input"], dict))
            seen.add(call_id)
            fn = {
                "name": _identifier(use["name"]),
                "arguments": json.dumps(use["input"], allow_nan=False),
            }
            calls.append({"id": call_id, "type": "function", "function": fn})
    _require(bool(calls) == (reason == "tool_calls"))
    reply = {"role": "assistant", "content": "".join(text) if text else None}
    if calls:
        reply["tool_calls"] = calls
    return {
        "id": f"chatcmpl-{uuid.uuid4().hex}",
        "created": int(time.time()),
        "model": alias,
        "object": "chat.completion",
        "usage": _usage(data["usage"]),
        "choices": [{"index": 0, "finish_reason": reason, "message": reply}],
    }


async def send_chat(
    body: dict[str, Any], *, model: str, key: str, timeout: float, region: str
) -> GatewayCompletion | GatewayStream:
    try:
        _require(re.fullmatch(r"[a-z]{2}(?:-gov)?-[a-z]{1,20}-[1-9]", region))
        _require(re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,2047}", model))
        _require(re.fullmatch(r"[A-Za-z0-9+/=_.-]+", key))
        content = _encode(body)
    except _INVALID as exc:
        raise GatewayError(
            400, "Invalid or unsupported Bedrock Converse request"
        ) from exc
    url = f"https://bedrock-runtime.{region}.amazonaws.com/model/{quote(model, safe='')}/converse"
    headers = {
        "authorization": f"Bearer {key}",
        "content-type": "application/json",
        "accept": "application/json",
    }
    if body.get("stream"):
        from .bedrock_stream import VerifiedBedrockStream

        headers["accept"] = "application/vnd.amazon.eventstream"
        opened = await transport.open_stream(
            url + "-stream",
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=(key,),
            translate=VerifiedBedrockStream(body, key),
        )
        return GatewayStream(
            chunks=opened,
            served_model=body["model"],
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    return await _send_buffered(url, headers, content, timeout, key, body["model"], body.get("tools", []))


async def _send_buffered(url, headers, content, timeout, key, alias, tools):
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    try:
        result = _decode(response.content, alias, tools)
    except _INVALID as exc:
        raise UnusableReply("Invalid Bedrock Converse response") from exc
    return GatewayCompletion(
        body=result,
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
