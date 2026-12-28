"""The most that one request can cost, for budgets that must never be passed.

A strict hold is the longest reply times its price, plus every input token the provider
can bill. No tokenizer makes more tokens than the text has UTF-8 bytes, and the text is
part of the request body, whose JSON never makes it shorter. So the length of the body
is a ceiling for its text. Two things are not in the body: the images' own size rules,
which the providers publish, and the instructions that a provider adds for tools and
output formats. Only a margin covers those.
"""

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from functools import lru_cache
from pathlib import Path
from typing import Any

from .results import PATH_MESSAGES, PATH_RESPONSES

# Anthropic documents up to 804 tokens for tools and 974 for its text editor. OpenAI and Google
# publish no number. Their reported counts stay far below this.
_MARGIN, _TYPED_TOOL, _TOOLSET = 1280, 1024, 8192
# Anthropic tools that the client runs. The others run at the provider, which charges for some of
# them by use and bills what they bring in as input.
_CLIENT_TOOLS = ("bash_", "text_editor_", "memory_", "computer_", "browser_")
_BEYOND_MESSAGES = ("mcp_servers", "container", "fallbacks", "compaction")
# Searches and other add-ons of OpenRouter, xAI and OpenAI, and other models at other prices.
_BEYOND_CHAT = ("plugins", "web_search_options", "search_parameters", "models", "route")
_PLAIN_TIERS = (None, "auto", "default", "standard_only", "flex")
_RESULTS = ("function_call_output", "custom_tool_call_output")
_IMAGE_URL = re.compile(r"data:image/[a-z+.-]{1,20};base64,", re.IGNORECASE)
_BASE64 = re.compile(r"[A-Za-z0-9+/]*={0,2}")
# More than the context window of any model.
_LARGEST_WINDOW = 1 << 21


@lru_cache(maxsize=1)
def _longest() -> Mapping[str, Mapping[str, list]]:
    # From LiteLLM 1.115.1 and Anthropic's models overview.
    path = Path(__file__).resolve().parent.parent / "routing/max_output_tokens.json"
    return json.loads(path.read_text("utf-8"))


def longest_reply(family: str, model: str) -> int | None:
    """The model's own output limit, if it is known. Azure's names say nothing about the model."""
    return _known(family, model)[0]


def _known(family: str, model: str) -> list:
    family = "gemini" if family in ("vertex", "vertex_express") else family
    return _longest().get(family, {}).get(model) or [None, None]


def possible(
    family: str, model: str, prompt: int, completion: int, longest: int | None, searches: int = 0,
) -> bool:
    """Whether one reply of this model can use that much, even if our ceiling was wrong.

    After each search the model reads everything again.
    """
    window = _known(family, model)[1] or _LARGEST_WINDOW
    if family == "anthropic":
        window = max(window, 1_000_000)
    return prompt <= window * (searches + 1) and completion <= (longest or _LARGEST_WINDOW)


def _typed_tools(body: Mapping[str, Any]) -> list[str]:
    tools = body.get("tools")
    return [
        kind for tool in (tools if isinstance(tools, list) else ())
        if isinstance(tool, dict) and isinstance(kind := tool.get("type"), str)
        and kind not in ("custom", "function", "namespace", "web_search")
    ]


def _plain_tool(tool: Any) -> bool:
    """A tool that the client runs. Some adapters have already taken off the type of a function."""
    if not isinstance(tool, dict):
        return False
    if "type" in tool:
        return tool["type"] in ("function", "custom")
    return "function" in tool or "name" in tool or tool.keys() <= {"functionDeclarations", "function_declarations"} and bool(tool)


def beyond_tokens(body: Mapping[str, Any], path: str) -> bool:
    """Whether the provider can charge for more than the tokens of this body at the normal price."""
    if body.get("service_tier") not in _PLAIN_TIERS:
        return True
    if path == PATH_RESPONSES:
        return False  # Its validator knows every tool by name.
    if path != PATH_MESSAGES:
        return any(body.get(name) for name in _BEYOND_CHAT) or not all(map(_plain_tool, body.get("tools") or ()))
    context = body.get("context_management")
    edits = context.get("edits") if isinstance(context, dict) else None
    return (
        any(body.get(name) is not None for name in _BEYOND_MESSAGES)
        or body.get("speed") not in (None, "standard") or body.get("inference_geo") not in (None, "global")
        # Web searches are counted and priced apart. See providers.web_search.
        or any(not kind.startswith((*_CLIENT_TOOLS, "web_search_20")) for kind in _typed_tools(body))
        # Each compaction is another reply, which the usage of the message leaves out.
        or any(isinstance(edit, dict) and str(edit.get("type")).startswith("compact") for edit in edits or ())
    )


def _encoded(url: Any) -> int:
    """The length of the base64 data in a data URL of an image. The rest of the URL counts as text."""
    if not isinstance(url, str) or (start := _IMAGE_URL.match(url)) is None or _BASE64.fullmatch(url, start.end()) is None:
        return 0
    return len(url) - start.end()


def picture_bytes(path: str, body: Mapping[str, Any]) -> list[int]:
    """The encoded length of each image that the provider reads as an image and bills by its size.

    Only an image part in the content of a message or of a tool's result is one. The same
    text anywhere else, for example in a tool's schema, arguments or an output format, is
    billed as text, whatever it looks like.
    """
    found: list[int] = []
    if path == PATH_RESPONSES:
        for item in _objects(body.get("input")):
            kind = item.get("type", "message")
            field = "content" if kind == "message" else "output" if kind in _RESULTS else None
            for part in _objects(item.get(field)) if field else ():
                if part.get("type") == "input_image":
                    found.append(_encoded(part.get("image_url")))
        return found
    for message in _objects(body.get("messages")):
        for part in _objects(message.get("content")):
            if path != PATH_MESSAGES:
                if part.get("type") == "image_url":
                    image = part.get("image_url")
                    found.append(_encoded(image.get("url") if isinstance(image, dict) else image))
                continue
            parts = _objects(part.get("content")) if part.get("type") == "tool_result" else (part,)
            for block in parts:
                source = block.get("source") if block.get("type") == "image" else None
                if isinstance(source, dict) and source.get("type") == "base64" and isinstance(data := source.get("data"), str):
                    found.append(len(data) if _BASE64.fullmatch(data) else 0)
    return found


def _objects(value: Any) -> list[dict]:
    return [item for item in value if isinstance(item, dict)] if isinstance(value, list) else []


def input_ceiling(length: int | None, body: Mapping[str, Any] | None, *, path: str = "", images: int = 0) -> int:
    """No fewer than the input tokens of a request with a body of ``length`` bytes, apart from its images.

    ``images`` is how many of them the price covers. If more look like images, all of them count as text.
    """
    if length is None:
        length = len(json.dumps(body, ensure_ascii=False, default=str).encode("utf-8", "surrogatepass"))
    if images and body is not None and len(encoded := picture_bytes(path, body)) <= images:
        length = max(0, length - sum(encoded))
    typed = _typed_tools(body) if body is not None else ()
    return (
        length + _MARGIN + sum(_TOOLSET if "toolset" in kind else _TYPED_TOOL for kind in typed)
    )
