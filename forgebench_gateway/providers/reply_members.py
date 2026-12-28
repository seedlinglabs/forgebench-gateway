"""The members of a provider reply that an alias with a tool allowlist passes on.

A blocked call could hide in a member that no check reads, or in one such as "Name"
beside a permitted "name", which some clients match without regard to case. So leave
out every member that is not listed here. To pass a new one on, add it to its table:

- text: a string or null.
- scalar: anything but an object or a list.
- opaque: unchanged, whatever it holds. Only for data in which no client looks for a call.

The tables follow the public API references of Anthropic, OpenAI and Azure OpenAI as of
December 2026. Each rule returns its value itself if nothing had to be left out, and
raises ValueError if a listed member has another type.
"""

import logging
from collections.abc import Callable
from typing import Any

logger = logging.getLogger(__name__)

Rule = Callable[[Any], Any]
_MAX_REPORTED = 256
_reported: set[str] = set()


def _report(place: str, name: str) -> None:
    """Log each name once. The provider chooses names, so bound their length and number."""
    name = name[:64]
    if name not in _reported and len(_reported) < _MAX_REPORTED:
        _reported.add(name)
        logger.warning("Left unknown member %s out of a checked reply's %s", ascii(name), place)


def text(value: Any) -> Any:
    if value is None or isinstance(value, str):
        return value
    raise ValueError("Expected text")


def scalar(value: Any) -> Any:
    if isinstance(value, (dict, list)):
        raise ValueError("Expected a single value")
    return value


def opaque(value: Any) -> Any:
    return value


def only(place: str, members: dict[str, Rule]) -> Rule:
    """Keep these members of an object."""
    def keep(value: Any) -> Any:
        if not isinstance(value, dict):
            raise ValueError("Expected an object")
        changed = None
        for name, item in value.items():
            rule = members.get(name)
            if rule is None:
                _report(place, name)
                changed = changed or {}
                continue
            kept = rule(item)
            if kept is not item:
                changed = changed or {}
                changed[name] = kept
        if changed is None:
            return value
        return {name: changed.get(name, item) for name, item in value.items() if name in members}
    return keep


def each(rule: Rule) -> Rule:
    def keep(value: Any) -> Any:
        if not isinstance(value, list):
            raise ValueError("Expected a list")
        kept = [rule(item) for item in value]
        return value if all(new is old for new, old in zip(kept, value)) else kept
    return keep


def by_type(rules: dict[str, Rule]) -> Rule:
    """Choose the rule by the object's own type."""
    def keep(value: Any) -> Any:
        rule = rules.get(value["type"]) if isinstance(value, dict) and isinstance(value.get("type"), str) else None
        if rule is None:
            raise ValueError("Unexpected type")
        return rule(value)
    return keep


# Anthropic Messages. checked_messages decides which kinds of block, delta and event can pass at all.
# Left out on purpose: incomplete_content, a beta list that can hold unfinished tool calls.
_BLOCK = by_type({
    "text": only("text block", {"type": text, "text": text, "citations": opaque}),
    "thinking": only("thinking block", {"type": text, "thinking": text, "signature": text}),
    "redacted_thinking": only("redacted_thinking block", {"type": text, "data": text}),
    "tool_use": only("tool_use block", {
        "type": text, "id": text, "name": text, "input": opaque,
        "caller": opaque, "toolset_name": text,  # Already checked: the client runs the call.
    }),
})
_DELTA = by_type({
    "text_delta": only("text_delta", {"type": text, "text": text}),
    "citations_delta": only("citations_delta", {"type": text, "citation": opaque}),
    "thinking_delta": only("thinking_delta", {"type": text, "thinking": text, "estimated_tokens": scalar}),
    "signature_delta": only("signature_delta", {"type": text, "signature": text}),
    "input_json_delta": only("input_json_delta", {"type": text, "partial_json": text}),
})
_STOP = {"stop_reason": text, "stop_sequence": text, "stop_details": opaque, "container": opaque}
_REPORTS = {"usage": opaque, "context_management": opaque, "input_transformations": opaque}

message = only("message", {
    "id": text, "type": text, "role": text, "model": text, "content": each(_BLOCK),
    "diagnostics": opaque, **_STOP, **_REPORTS,
})
message_event = by_type({
    "ping": only("ping", {"type": text}),
    "message_start": only("message_start", {"type": text, "message": message}),
    "content_block_start": only("content_block_start", {"type": text, "index": scalar, "content_block": _BLOCK}),
    "content_block_delta": only("content_block_delta", {
        "type": text, "index": scalar, "delta": _DELTA, "replayed": scalar,
    }),
    "content_block_stop": only("content_block_stop", {"type": text, "index": scalar, "incomplete": scalar}),
    "message_delta": only("message_delta", {"type": text, "delta": only("message_delta delta", _STOP), **_REPORTS}),
    "message_stop": only("message_stop", {"type": text}),
})

# Buffered Chat from OpenAI and Azure OpenAI. checked_chat_stream builds streamed events from known members only.
_CALL = only("tool call", {
    "id": text, "type": text, "index": scalar,
    "function": only("function", {"name": text, "arguments": text}),
})


def _calls(value: Any) -> Any:
    return None if value is None else each(_CALL)(value)


chat_completion = only("Chat completion", {
    "id": text, "object": text, "created": scalar, "model": text, "service_tier": text, "system_fingerprint": text,
    "usage": opaque, "metadata": opaque, "moderation": opaque,
    "prompt_filter_results": opaque, "prompt_annotations": opaque,  # Azure.
    "choices": each(only("choice", {
        "index": scalar, "finish_reason": text, "logprobs": opaque,
        "content_filter_results": opaque, "content_filter_offsets": opaque,  # Azure.
        "message": only("Chat message", {
            "role": text, "content": text, "refusal": text, "tool_calls": _calls,
            "function_call": scalar,  # Already checked: null.
            "annotations": opaque, "audio": opaque,
            "reasoning_content": text, "reasoning": text,  # Azure, and the older name that openai_chat copies.
        }),
    })),
})
