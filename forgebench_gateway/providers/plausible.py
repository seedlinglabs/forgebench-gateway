"""Decide whether a provider's token counts can be true for the request it answered.

Counts that cannot be true prove nothing, so their hold stays pending for review. Real
usage must never end up here. The ceilings are therefore far above what a request can
use, and any request that can bring in input from outside its body gets only the
highest one.
"""

from __future__ import annotations

import re
from collections.abc import Mapping
from dataclasses import replace
from typing import Any

# More than any model's context window. No single request gets past it, whatever it holds.
MOST_TOKENS = 1 << 24
# A provider can add instructions, tool templates and retrieved text to the input. Some
# do not count reasoning towards the output limit. This covers both several times over.
_MARGIN = 1 << 17
# Search models read the web without being asked.
_SEARCHING = re.compile("search|compound|sonar")
_OUTSIDE_FIELDS = frozenset((
    "previous_response_id", "conversation", "prompt", "container", "mcp_servers", "web_search_options",
    "cached_content", "cachedContent",
))
_INLINE = frozenset({
    None, "text", "input_text", "output_text", "refusal", "thinking", "redacted_thinking", "tool_use",
    "tool_result", "message", "function_call", "function_call_output", "reasoning",
})


def _self_contained(body: Mapping[str, Any]) -> bool:
    """Whether every input token comes from the text of this body. False if in doubt."""
    if not _OUTSIDE_FIELDS.isdisjoint(body) or _SEARCHING.search(body["model"]):
        return False
    for tool in body.get("tools") or ():
        # Hosted tools have their own type, or in Gemini's format no type and no name.
        if type(tool) is not dict or not (
            tool.get("type") in ("function", "custom", "namespace") or "type" not in tool and "name" in tool
        ):
            return False
    stack = [body.get("messages"), body.get("input")]
    while stack:
        items = stack.pop()
        if type(items) is not list:
            continue
        for item in items:
            if type(item) is dict:
                kind = item.get("type")
                if type(kind) in (list, dict) or kind not in _INLINE:
                    return False
                if type(content := item.get("content")) is list:
                    stack.append(content)
                elif type(content := item.get("output")) is list:
                    stack.append(content)
    return True


def ceilings(
    length: int | None, limit: int | None, body: Mapping[str, Any] | None = None,
) -> tuple[int, int]:
    """The most input and output tokens of a request with a body of ``length`` bytes.

    ``limit`` is its output limit over all choices. No tokenizer needs more than one
    token per byte. Leave out ``body`` if it is known to hold only text.
    """
    if body is not None and not _self_contained(body):
        return MOST_TOKENS, MOST_TOKENS
    return (
        MOST_TOKENS if length is None else min(2 * length + _MARGIN, MOST_TOKENS),
        MOST_TOKENS if limit is None else min(2 * limit + _MARGIN, MOST_TOKENS),
    )


def embedding_ceiling(estimate: int) -> int:
    # Eight times the estimate is at least one token per byte in every script.
    return min(8 * estimate + _MARGIN, MOST_TOKENS)


def _beyond(value: object, ceiling: int) -> bool:
    return type(value) is int and value > ceiling


def checked(call, outcome):
    """``outcome``, without its claim to be verified if ``call`` cannot have used that much."""
    usage = outcome.usage
    if usage is None or not (
        _beyond(usage.get("prompt_tokens"), call.most_input)
        or _beyond(usage.get("completion_tokens"), call.most_output)
        or _beyond(usage.get("total_tokens"), call.most_input + call.most_output)
    ):
        return outcome
    changes = {"claimed": outcome} if hasattr(outcome, "claimed") else {}
    return replace(outcome, usage_unverified=True, usage_final=False, implausible=True, **changes)
