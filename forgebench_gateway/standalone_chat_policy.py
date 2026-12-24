"""Decide how each alias's opt-in tool and Messages settings apply to a request.

An operator can restrict the functions an alias may call, stream its Chat replies
with every tool call checked, extend those checks to native Anthropic Messages and
their token counts, and accept Messages requests that are sent as Chat.
The caller has already authorized the alias. standalone_dispatch checks the replies.
"""

from collections.abc import Mapping
from dataclasses import dataclass

from fastapi import HTTPException, Request

from .gateway_core.results import PATH_COUNT_TOKENS, PATH_MESSAGES
from .gateway_core.tool_permissions import ToolPermissionError, compile_tool_allowlists, request_tools
from .providers import checked_messages, execution, messages_bridge
from .standalone_config import Route, destinations, direct_chat_aliases, direct_messages_aliases
from .standalone_http import require_unambiguous
from .standalone_request_checks import require_plain_messages


@dataclass(frozen=True, slots=True)
class ChatPolicy:
    """The tool and translation settings of one app. Requests share it."""

    tool_rules: Mapping[str, frozenset[str]]  # An empty set denies all tools. Unlisted aliases are unrestricted.
    messages_via_chat: frozenset[str]
    checked_streams: frozenset[str]
    checked_messages: frozenset[str]

    @classmethod
    def configure(
        cls, routes: Mapping[str, Route], *,
        tool_allowlists: Mapping[str, list[str]] | None,
        messages_via_chat: list[str] | None,
        checked_chat_streams: list[str] | None,
        checked_messages: list[str] | None,
    ) -> "ChatPolicy":
        tool_rules = compile_tool_allowlists(tool_allowlists, aliases=routes)
        translated = direct_chat_aliases("messages_via_chat", messages_via_chat, routes)
        checked_streams = direct_chat_aliases(
            "checked_chat_streams", checked_chat_streams, routes, azure=True, customer=True,
        )
        if not checked_streams <= tool_rules.keys():
            raise ValueError("checked_chat_streams requires a tool allowlist for each alias")
        native_messages = direct_messages_aliases("checked_messages", checked_messages, routes)
        if not native_messages <= tool_rules.keys():
            raise ValueError("checked_messages requires a tool allowlist for each alias")
        # The stream opt-in already requires OpenAI, Azure or a single customer Chat target.
        for alias in tool_rules.keys() - checked_streams:
            if any(t.family not in {"openai", "anthropic", "gemini"} for t in destinations(routes[alias])):
                raise ValueError(
                    "Tool permissions require native OpenAI, Anthropic or Gemini Chat, "
                    "or Azure OpenAI or openai_compatible Chat with checked_chat_streams"
                )
        return cls(tool_rules, translated, checked_streams, native_messages)

    def translates(self, path: str, alias: str) -> bool:
        return path == PATH_MESSAGES and alias in self.messages_via_chat

    async def offered_tools(
        self, request: Request, path: str, body: dict, *, translated: bool, family: str,
    ) -> frozenset[str] | None:
        """Return the functions the reply may call, or None if the alias is unrestricted.

        Pass translated if body is the result of translate_messages.
        """
        alias = body["model"]
        allowed = self.tool_rules.get(alias)
        if allowed is None:
            return None
        if path in (PATH_MESSAGES, PATH_COUNT_TOKENS) and alias in self.checked_messages:
            await require_plain_messages(request, body, "checked Messages")
            try:
                return checked_messages.request_tools(body, allowed)
            except ToolPermissionError as exc:
                raise HTTPException(
                    403, "Messages request not permitted. This alias accepts only its listed custom tools "
                    "and no server-side features",
                ) from exc
        if not translated:
            stream = body.get("stream", False)
            checked = stream is True and alias in self.checked_streams
            if path != execution.CHAT or (stream is not False and not checked):
                raise HTTPException(403, "Tool permissions require buffered Chat")
            await require_unambiguous(request, body, "Chat")
            if (checked or family == "openai_compatible") and (
                body.get("n") not in (None, 1) or body.get("logprobs")
            ):
                # A log probability entry can repeat withheld arguments.
                raise HTTPException(400, "Checked Chat requires one choice and no logprobs")
        try:
            return request_tools(body, allowed)
        except ToolPermissionError as exc:
            raise HTTPException(403, "Tool request not permitted") from exc

    def withheld_params(self, alias: str) -> frozenset[str]:
        """Chat parameters that discovery must not advertise for this alias."""
        withheld: frozenset[str] = frozenset()
        if alias in self.tool_rules:
            if alias not in self.checked_streams:
                withheld |= {"stream", "stream_options"}
            if not self.tool_rules[alias]:
                withheld |= {"tools", "tool_choice", "parallel_tool_calls"}
        return withheld


async def translate_messages(request: Request, body: dict) -> dict:
    """Return the Chat form of a Messages request. GatewayError means it has none."""
    await require_plain_messages(request, body, "Messages translation")
    return messages_bridge.messages_to_chat(body)


def translated_fingerprint(model: str, offered: frozenset[str] | None, routing_tag: str | None) -> list:
    """Extra replay fingerprint parts that keep translated replies apart from all others."""
    parts: list = [["messages_via_chat", model]]
    if offered is not None:
        # A stored Messages reply cannot be rechecked as Chat. Never match one saved
        # without a tool check. The body alone determines which functions were offered.
        parts.append("tools_checked")
    if routing_tag is not None:
        # Operators choose tags, so one could otherwise equal the marker above.
        parts.append(["routing_tag", routing_tag])
    return parts
