"""OpenAI Responses wire validation with caller-supplied model capabilities."""

import re
from collections.abc import Callable

from . import responses

# Explicit OpenAI schedules checked against the pinned Responses transform.
_GPT5 = frozenset({
    "openai-gpt-5", "openai-gpt-5-mini", "openai-gpt-5-nano",
    "openai-gpt-5-2025-08-07", "openai-gpt-5-mini-2025-08-07", "openai-gpt-5-nano-2025-08-07",
    "openai-gpt-5.1", "openai-gpt-5.1-2025-11-13", "openai-gpt-5.2", "openai-gpt-5.2-2025-12-11",
    "openai-gpt-5.4", "openai-gpt-5.4-mini", "openai-gpt-5.4-nano", "openai-gpt-5.4-2026-03-05",
    "openai-gpt-5.4-mini-2026-03-17", "openai-gpt-5.4-nano-2026-03-17",
    "openai-gpt-5.5", "openai-gpt-5.5-2026-04-23",
    "openai-gpt-5.6-sol", "openai-gpt-5.6-terra", "openai-gpt-5.6-luna", "openai-gpt-5.6-cyber",
})
SUPPORTED_MODELS = _GPT5 | {"openai-gpt-4.1", "openai-gpt-4.1-mini", "openai-gpt-4o-mini"}
_TEXT_FIELDS = {"model", "input", "instructions", "max_output_tokens", "stream", "store"}
_FIELDS = _TEXT_FIELDS | {
    "tools", "tool_choice", "parallel_tool_calls", "text", "temperature", "top_p",
    "background", "include", "service_tier", "truncation",
}
_GPT5_FIELDS = _FIELDS | {"reasoning"}
_NAME = re.compile(r"[a-zA-Z0-9_-]{1,64}")


def _plain_schema(schema: dict) -> bool:
    # 1.105.1 OpenAIResponsesAPIConfig decodes string schemas, flattens
    # root combinators on GPT-4 and drops unsupported regexes. Hand those back.
    if schema.get("type") != "object" or schema.keys() & {"anyOf", "allOf", "oneOf", "not", "enum", "const"}:
        return False
    stack = [schema]
    while stack:
        node = stack.pop()
        if isinstance(node, dict):
            if "pattern" in node or "cache_control" in node:
                return False
            stack.extend(node.values())
        elif isinstance(node, list):
            stack.extend(node)
    return True


def _structured_text(text: object, *, require_strict: bool = False) -> bool:
    # LiteLLM 1.105.1 forwards text.format unchanged on these OpenAI models.
    # The harness quotes the entire format as response_format before dispatch.
    if not isinstance(text, dict) or text.keys() != {"format"}:
        return False
    fmt = text["format"]
    return (
        isinstance(fmt, dict)
        and not fmt.keys() - {"type", "name", "description", "schema", "strict"}
        and fmt.get("type") == "json_schema"
        and isinstance(name := fmt.get("name"), str) and bool(_NAME.fullmatch(name))
        and isinstance(fmt.get("description", ""), str)
        and (not require_strict or fmt.get("strict") is True)
        and type(fmt.get("strict", False)) is bool
        and isinstance(fmt.get("schema"), dict) and _plain_schema(fmt["schema"])
    )


def _local_tools(body: dict) -> bool:
    tools = body.get("tools", [])
    if not isinstance(tools, list) or type(body.get("parallel_tool_calls", False)) is not bool:
        return False
    # Codex can send explicit tool controls even on a turn with no tools.
    if not tools:
        return body.get("tool_choice", "auto") in ("auto", "none")
    names = set()
    for tool in tools:
        if (
            not isinstance(tool, dict)
            or tool.keys() - {"type", "name", "description", "parameters", "strict"}
            or tool.get("type") != "function"
            or not isinstance(name := tool.get("name"), str) or not _NAME.fullmatch(name)
            or name in names
            or not isinstance(tool.get("description", ""), str)
            or type(tool.get("strict", False)) is not bool
            or "parameters" in tool and (
                not isinstance(tool["parameters"], dict) or not _plain_schema(tool["parameters"])
            )
        ):
            return False
        names.add(name)
    choice = body.get("tool_choice", "auto")
    return choice in ("auto", "none", "required") or (
        isinstance(choice, dict) and choice.keys() == {"type", "name"}
        and choice["type"] == "function" and isinstance(choice["name"], str)
        and choice["name"] in names
    )


def _text_input(value: object, *, replay: bool) -> bool:
    """Admit only stateless messages whose entire content the harness can budget."""
    if isinstance(value, str):
        return True
    if not isinstance(value, list) or not value:
        return False
    # LiteLLM 1.105.1 OpenAIResponsesAPIConfig passes plain message dicts
    # through. Hand extensions that need normalization back to the proxy.
    pending = set()
    seen = set()
    for item in value:
        if not isinstance(item, dict):
            return False
        kind = item.get("type", "message")
        if kind in ("function_call", "function_call_output"):
            if not replay:
                return False
            call_id = item.get("call_id")
            if not isinstance(call_id, str) or not call_id.strip():
                return False
            if kind == "function_call":
                if (
                    item.keys() != {"type", "name", "arguments", "call_id"}
                    or not isinstance(item["name"], str) or not _NAME.fullmatch(item["name"])
                    or not isinstance(item["arguments"], str) or not item["arguments"]
                    or call_id in seen
                ):
                    return False
                seen.add(call_id)
                pending.add(call_id)
            else:
                if item.keys() != {"type", "call_id", "output"} or call_id not in pending:
                    return False
                output = item["output"]
                if not isinstance(output, str) and not responses._text_output_parts(output):
                    return False
                pending.remove(call_id)
            continue
        if (
            pending or item.keys() - {"type", "role", "content"}
            or item.get("type", "message") != "message"
            or item.get("role") not in ("system", "developer", "user", "assistant")
        ):
            return False
        content = item.get("content")
        if isinstance(content, str):
            continue
        if not isinstance(content, list) or not content:
            return False
        kinds = ("input_text", "output_text") if item["role"] == "assistant" else ("input_text",)
        for part in content:
            if (
                not isinstance(part, dict)
                or part.keys() != {"type", "text"}
                or not isinstance(part["text"], str)
                or part["type"] not in kinds
            ):
                return False
    return not pending


def _plain_text(text: object, *, gpt5: bool) -> bool:
    if not isinstance(text, dict) or not text or text.keys() - {"format", "verbosity"}:
        return False
    if "verbosity" in text and (not gpt5 or text["verbosity"] not in ("low", "medium", "high")):
        return False
    return "format" not in text or text["format"] == {"type": "text"}


def supported_request(
    body: dict, stream: bool, *, candidate_model: str | None = None,
    supported_efforts: Callable[[str], tuple[str, ...]],
) -> bool:
    """Check the wire shape before policy and again on the final outbound request."""
    # Before routing, quote replay for every potential fallback, including
    # profiles whose requested alias has no effort registry entry.
    # Only the selected candidate determines the outbound effort vocabulary.
    explicit_none = body.get("reasoning") == {"effort": "none"}
    gpt5 = candidate_model in _GPT5 or (candidate_model is None and explicit_none)
    # Active or implicit reasoning may need accompanying reasoning items.
    # Never reconstruct them or strip them from history.
    if gpt5 and "reasoning" in body:
        reasoning = body["reasoning"]
        if (
            not isinstance(reasoning, dict) or reasoning.keys() != {"effort"}
            or (candidate_model is not None and reasoning["effort"] not in supported_efforts(candidate_model))
        ):
            return False
    # Only pass sampling controls the pinned transform keeps unchanged.
    # Require explicit non-reasoning on GPT-5, even on a profile fallback.
    for name, maximum in (("temperature", 2), ("top_p", 1)):
        if name in body:
            value = body[name]
            if (gpt5 and not explicit_none) or type(value) not in (int, float) or not 0 <= value <= maximum:
                return False
    if "text" in body and not _plain_text(body["text"], gpt5=gpt5):
        if gpt5 and not explicit_none:
            return False
        if not _structured_text(body["text"], require_strict=gpt5):
            return False
    return not (
        body.keys() - (_GPT5_FIELDS if gpt5 else _FIELDS) or body.get("store") is not False
        or body.get("background", False) is not False or body.get("include", []) != []
        or body.get("service_tier", "default") != "default" or body.get("truncation", "disabled") != "disabled"
        or body.get("stream", False) is not stream
        or not _local_tools(body)
        or not _text_input(body.get("input"), replay=not gpt5 or explicit_none)
        or not isinstance(body.get("instructions", ""), str)
        or type(body.get("max_output_tokens", 16)) is not int
        or body.get("max_output_tokens", 16) < 16
    )
