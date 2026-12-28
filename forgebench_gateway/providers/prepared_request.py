"""Prepare ordinary Chat and Messages requests in one pass over their bytes.

The optional extension checks the JSON, sizes the prompt and writes the provider's
body without building Python objects. It declines every request that needs a
decision. The caller then parses the body as usual, so errors and unusual options
are always handled by the ordinary code.
"""

from __future__ import annotations

import json
import struct
from collections.abc import Callable, Mapping
from functools import lru_cache
from typing import Any

from ..gateway_core import strict_holds
from ..gateway_core.results import PATH_MESSAGES
from ..prompt_sizing import PromptBound, completion_size
from ..request_limits import BODY_LENGTH
from . import execution, openai_chat, plausible
from .native import Target
from .request_json import request_decoder

_ABSENT = object()
# Bits of the extension's R_SEEN field.
_SEEN_STREAM, _SEEN_OPTIONS = 4, 8


class PreparedRequest(Mapping):
    """An accepted request. Reading any field that was not kept parses the original body.

    ``content`` is the encoded provider body. The mapping holds the client's body, as
    the ordinary path would pass it on.
    """

    __slots__ = ("call", "content", "declares_tools", "raw", "wants_usage", "_body", "_decode", "_kept")

    def __init__(
        self, raw: bytes, content: bytes, call: execution.Call, decode: Callable[[bytes], Any],
        *, kept: dict[str, Any], declares_tools: bool, wants_usage: bool,
    ) -> None:
        self.raw = raw
        self.content = content
        self.call = call
        self.declares_tools = declares_tools
        self.wants_usage = wants_usage  # The client asked for the usage event of a Chat stream.
        self._kept = kept
        self._decode = decode
        self._body: dict[str, Any] | None = None

    def body(self) -> dict[str, Any]:
        if self._body is None:
            self._body = self._decode(self.raw)
        return self._body

    @property
    def parsed(self) -> bool:
        return self._body is not None

    def __getitem__(self, name: str) -> Any:
        value = self._kept.get(name, self)
        if value is self:
            return self.body()[name]
        if value is _ABSENT:
            raise KeyError(name)
        return value

    def __iter__(self):
        return iter(self.body())

    def __len__(self) -> int:
        return len(self.body())


def _supported(path: str, target: Target) -> bool:
    """Whether the extension knows every rule for ordinary requests to this target."""
    if target.destination or target.replicas:
        return False
    if path == PATH_MESSAGES:
        return target.family == "anthropic"
    model = target.model
    return (
        target.family == "openai" and model in openai_chat._openai_registry()
        # These have their own parameter rules. See direct_chat.chat_request.
        and not openai_chat._gpt5(model) and model[:1] != "o" and "search" not in model and "audio" not in model
        and model not in ("gpt-4", "gpt-3.5-turbo-16k")
    )


@lru_cache(maxsize=64)
def _tools_unchanged(raw: bytes) -> bool:
    """Whether the provider gets these tool definitions as they are.

    Python's regular expression compiler decides which patterns a schema keeps.
    Agents resend the same tools with every turn.
    """
    try:
        tools = request_decoder()(raw)
        return openai_chat._clean_openai_tools(tools) == tools
    except (openai_chat.HandBack, RecursionError):
        return False


# As for other repeated definitions, do not keep very large ones.
_MAX_TOOLS_BYTES = 131_072


class RequestEngine:
    """The one-pass preparation of one app's eligible aliases."""

    def __init__(self, targets: Mapping[str, Target], decode: Callable[[bytes], Any]) -> None:
        """Pass only aliases without tool rules, pools or other features that inspect the body."""
        try:
            from forgebench_gateway_accel import prepare_v1
        except ImportError as exc:
            raise RuntimeError(
                "FORGEBENCH_GATEWAY_REQUEST_ENGINE=native requires the optional gateway_accel package"
            ) from exc
        self._prepare = prepare_v1
        self._decode = decode
        self._routes = {}
        for path in (execution.CHAT, PATH_MESSAGES):
            aliases, table = [], bytearray()
            for alias, target in targets.items():
                model = json.dumps(target.model).encode()
                if (
                    _supported(path, target) and alias.isascii() and alias.isprintable()
                    and not {'"', "\\"} & set(alias) and max(len(alias), len(model)) < 65536
                ):
                    table += struct.pack("<HH", len(alias), len(model)) + alias.encode() + model
                    aliases.append((alias, target.family, target.model))
            if aliases:
                self._routes[path] = aliases, bytes(table)

    def prepare(self, path: str, raw: bytes) -> PreparedRequest | None:
        """Return None to handle the request in the ordinary way, including any error."""
        route = self._routes.get(path)
        if route is None:
            return None
        aliases, table = route
        result = self._prepare(path == PATH_MESSAGES, table, raw)
        if type(result) is int:
            return None
        (
            content, entry, usage, text, extra, cache, stream, wants_usage, tools, max_tokens, max_completion, n,
            seen, tools_start, tools_end, check_tools,
        ) = result
        if check_tools and (
            tools_end - tools_start > _MAX_TOOLS_BYTES or not _tools_unchanged(raw[tools_start:tools_end])
        ):
            return None
        limits = {}
        if max_tokens:
            limits["max_tokens"] = max_tokens
        if max_completion:
            limits["max_completion_tokens"] = max_completion
        if n:
            limits["n"] = n
        alias, family, model = aliases[entry]
        prompt = usage + extra
        requested = execution._requested_output_tokens(path, limits)
        call = execution.Call(
            path, alias, family, model, bool(stream), prompt, completion_size(prompt, limits),
            PromptBound(text, cache_writes=bool(cache), extra_text_tokens=extra),
            max_completion or max_tokens or None, requested, *plausible.ceilings(BODY_LENGTH.get(), requested),
            input_ceiling=strict_holds.input_ceiling(len(raw), None, images=False, tools=True), choices=n or 1,
        )
        kept = {"model": alias, "stream": bool(stream) if seen & _SEEN_STREAM else _ABSENT}
        if not seen & _SEEN_OPTIONS:
            kept["stream_options"] = _ABSENT
        return PreparedRequest(
            raw, content, call, self._decode, kept=kept, declares_tools=bool(tools), wants_usage=bool(wants_usage),
        )
