"""Bound and count the web searches that OpenAI and Anthropic run and charge for.

Both charge for each search and bill the text it brings in as input. Both enforce a limit
in the request: OpenAI ignores further calls after ``max_tool_calls``, which counts every
built-in tool call, and Anthropic answers further ones with an error after ``max_uses``.
Neither publishes a bound for the text of one search.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from ..gateway_core.results import PATH_MESSAGES, PATH_RESPONSES

# OpenAI limits the context that searches can fill to this. For Anthropic it is only a margin.
FOUND_TOKENS = 128_000
# OpenAI bills each search on these as a fixed block, and doesn't say whether usage has it.
_FIXED_BLOCK = {"gpt-4o-mini": 8000, "gpt-4.1-mini": 8000}


def block_tokens(model: str) -> int:
    return next((n for name, n in _FIXED_BLOCK.items() if model == name or model.startswith(name + "-20")), 0)


def _offered(path: str, body: Mapping[str, Any]) -> list[dict]:
    tools = body.get("tools")
    tools = list(tools) if isinstance(tools, list) else []
    if path == PATH_RESPONSES:
        items = body.get("input")
        for item in items if isinstance(items, list) else ():
            if isinstance(item, dict) and item.get("type") == "additional_tools" and isinstance(item.get("tools"), list):
                tools += item["tools"]
        return [tool for tool in tools if isinstance(tool, dict) and tool.get("type") == "web_search"]
    if path == PATH_MESSAGES:
        return [tool for tool in tools if isinstance(tool, dict) and str(tool.get("type")).startswith("web_search_20")]
    return []


def limited(path: str, body: dict, limit: int) -> dict:
    """``body`` with ``limit`` wherever the client set no limit of its own."""
    offered = _offered(path, body)
    if not offered:
        return body
    if path == PATH_RESPONSES:
        return body if body.get("max_tool_calls") is not None else {**body, "max_tool_calls": limit}
    return {**body, "tools": [
        {**tool, "max_uses": limit} if tool in offered and tool.get("max_uses") is None else tool
        for tool in body["tools"]
    ]}


def most(path: str, body: Mapping[str, Any]) -> int | None:
    """The most searches that can run. None if the request offers search without a valid limit."""
    offered = _offered(path, body)
    if not offered:
        return 0
    limits = [body.get("max_tool_calls")] if path == PATH_RESPONSES else [tool.get("max_uses") for tool in offered]
    return sum(limits) if all(type(n) is int and n >= 0 for n in limits) else None


def _count(value: Any) -> int | None:
    return value if type(value) is int and value >= 0 else None


def in_response(response: Any) -> int | None:
    """Billable searches of a finished OpenAI response, or None if it doesn't tell."""
    if not isinstance(response, dict):
        return None
    usage = response.get("tool_usage")
    if usage is not None:
        search = usage.get("web_search") if isinstance(usage, dict) else None
        return _count(search.get("num_requests")) if isinstance(search, dict) else None
    output = response.get("output")
    if not isinstance(output, list) or not all(isinstance(item, dict) for item in output):
        return None
    # The guide charges search actions only. An unknown action counts too.
    return sum(
        item.get("type") == "web_search_call"
        and not (isinstance(action := item.get("action"), dict) and action.get("type") in ("open_page", "find_in_page"))
        for item in output
    )


def in_message(usage: Any, *, ran: bool) -> int | None:
    """Billable searches of a finished Anthropic message. ``ran`` tells that it shows a server tool."""
    server = usage.get("server_tool_use") if isinstance(usage, dict) else None
    if server is None:
        return None if ran else 0
    return _count(server.get("web_search_requests", 0)) if isinstance(server, dict) else None
