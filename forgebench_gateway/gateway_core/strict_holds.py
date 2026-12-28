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
from collections.abc import Mapping
from functools import lru_cache
from pathlib import Path
from typing import Any

# Anthropic documents up to 804 tokens for tools and 974 for its text editor. OpenAI and Google
# publish no number. Their reported counts stay far below this.
_MARGIN, _TOOLS_MARGIN, _TYPED_TOOL, _TOOLSET = 256, 1024, 1024, 8192
# Anthropic tools that the client runs. The others run at the provider, which charges for some of
# them by use and bills what they bring in as input.
_CLIENT_TOOLS = ("bash_", "text_editor_", "memory_", "computer_", "browser_")
_BEYOND_MESSAGES = ("mcp_servers", "container", "fallbacks", "compaction")
_PLAIN_TIERS = (None, "auto", "default", "standard_only", "flex")
_IMAGE_KEYS = ("data", "url", "image_url", "file_data")


@lru_cache(maxsize=1)
def _longest() -> Mapping[str, Mapping[str, int]]:
    # From LiteLLM 1.115.1 and Anthropic's models overview.
    path = Path(__file__).resolve().parent.parent / "routing/max_output_tokens.json"
    return json.loads(path.read_text("utf-8"))


def longest_reply(family: str, model: str) -> int | None:
    """The model's own output limit, if it is known. Azure's names say nothing about the model."""
    family = "gemini" if family in ("vertex", "vertex_express") else family
    return _longest().get(family, {}).get(model)


def _typed_tools(body: Mapping[str, Any]) -> list[str]:
    tools = body.get("tools")
    return [
        kind for tool in (tools if isinstance(tools, list) else ())
        if isinstance(tool, dict) and isinstance(kind := tool.get("type"), str)
        and kind not in ("custom", "function", "namespace")
    ]


def beyond_tokens(body: Mapping[str, Any], *, messages: bool) -> bool:
    """Whether the provider can charge for more than the tokens of this body at the normal price."""
    if body.get("service_tier") not in _PLAIN_TIERS:
        return True
    if not messages:
        return False
    context = body.get("context_management")
    edits = context.get("edits") if isinstance(context, dict) else None
    return (
        any(body.get(name) is not None for name in _BEYOND_MESSAGES)
        or body.get("speed") not in (None, "standard") or body.get("inference_geo") not in (None, "global")
        or any(not kind.startswith(_CLIENT_TOOLS) for kind in _typed_tools(body))
        # Each compaction is another reply, which the usage of the message leaves out.
        or any(isinstance(edit, dict) and str(edit.get("type")).startswith("compact") for edit in edits or ())
    )


def adds_instructions(body: Mapping[str, Any]) -> bool:
    """Whether the provider explains tools or an output format to the model in its own words."""
    return any(body.get(name) for name in ("tools", "functions", "response_format", "output_config", "output_format", "text"))


def _image_bytes(value: Any) -> int:
    """The length of inline media, which its providers don't count as text."""
    size, stack = 0, [value]
    while stack:
        node = stack.pop()
        if isinstance(node, dict):
            for key, child in node.items():
                if isinstance(child, (dict, list)):
                    stack.append(child)
                elif isinstance(child, str) and key in _IMAGE_KEYS and (
                    child[:11].lower() == "data:image/"
                    or key == "data" and str(node.get("media_type") or node.get("mimeType")).startswith("image/")
                ):
                    size += len(child)
        elif isinstance(node, list):
            stack.extend(child for child in node if isinstance(child, (dict, list)))
    return size


def input_ceiling(length: int | None, body: Mapping[str, Any] | None, *, images: bool, tools: bool) -> int:
    """No fewer than the input tokens of a request with a body of ``length`` bytes, apart from its images."""
    if length is None:
        length = len(json.dumps(body, ensure_ascii=False, default=str).encode("utf-8", "surrogatepass"))
    if images and body is not None:
        length = max(0, length - _image_bytes(body))
    typed = _typed_tools(body) if body is not None else ()
    return (
        length + _MARGIN + _TOOLS_MARGIN * tools
        + sum(_TOOLSET if "toolset" in kind else _TYPED_TOOL for kind in typed)
    )
