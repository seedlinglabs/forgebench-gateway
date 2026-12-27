"""Convert completed provider usage blocks to the chat shape consumed by metering.

For streams pass the assembled response, including any grounding evidence from earlier
frames. Counters are cumulative. Never add successive snapshots.
"""

from typing import Any

from .. import harness_wire
from ..gateway_core.budget import current_settlement
from ..gateway_core.results import PATH_MESSAGES, PATH_RESPONSES
from .request_json import strict_json


def decode_usage_response(response, path: str) -> Any:
    """Check buffered Messages and Responses wire evidence only for cost disclosure."""
    receipt = current_settlement()
    if receipt is None:
        return response.json()
    try:
        body = strict_json(response.content)
    except (ValueError, RecursionError):
        # Preserve ordinary decoding and settlement even for duplicate counters.
        receipt.ambiguous = True
        return response.json()
    if isinstance(body, dict) and (
        body.get("error") is not None
        or (path == PATH_MESSAGES and body.get("type") != "message")
        or (path == PATH_RESPONSES and "type" in body)
    ):
        # A 2xx error or stream event is not a buffered success.
        receipt.ambiguous = True
    return body


def _tokens(value: Any) -> int:
    return value if type(value) is int and value >= 0 else 0


def anthropic_usage(body: dict[str, Any]) -> dict[str, Any] | None:
    """Anthropic excludes both cache reads and writes from input_tokens."""
    counts = harness_wire.anthropic_usage(body)
    usage: dict[str, Any] | None = harness_wire.usage_for_metering(counts)
    if usage is None:
        return None
    creation = body["usage"].get("cache_creation")
    if isinstance(creation, dict) and "ephemeral_1h_input_tokens" in creation:
        usage["prompt_tokens_details"] = {
            "cache_creation_token_details": {
                "ephemeral_1h_input_tokens": _tokens(creation["ephemeral_1h_input_tokens"])
            }
        }
    if counts.get("reasoning_tokens"):
        usage["completion_tokens_details"] = {"reasoning_tokens": counts["reasoning_tokens"]}
    return usage


def _grounded(body: dict[str, Any]) -> bool:
    for candidate in body.get("candidates") or []:
        metadata = candidate.get("groundingMetadata") if isinstance(candidate, dict) else None
        if not isinstance(metadata, dict):
            continue
        if metadata.get("webSearchQueries") or any(
            isinstance(chunk, dict) and chunk.get("maps") is not None
            for chunk in metadata.get("groundingChunks") or []
        ):
            return True
    return False


def _audio(parts: Any) -> int:
    return sum(
        _tokens(part.get("tokenCount"))
        for part in parts or []
        if isinstance(part, dict) and part.get("modality") == "AUDIO"
    )


def valid_gemini_text_usage(meta: Any) -> bool:
    """Check raw Gemini token counts before normalizing the text response."""
    if not isinstance(meta, dict):
        return False
    for key in ("promptTokenCount", "totalTokenCount"):
        if type(value := meta.get(key)) is not int or value < 0:
            return False
    for key in ("candidatesTokenCount", "thoughtsTokenCount", "cachedContentTokenCount", "toolUsePromptTokenCount"):
        if key in meta and (type(value := meta[key]) is not int or value < 0):
            return False
    prompt = meta["promptTokenCount"]
    output = meta.get("candidatesTokenCount", 0)
    thoughts = meta.get("thoughtsTokenCount", 0)
    total = meta["totalTokenCount"]
    # Some Gemini responses already include reasoning in the candidate count.
    return (
        prompt > 0 and not meta.get("toolUsePromptTokenCount")
        and meta.get("cachedContentTokenCount", 0) <= prompt
        and (total == prompt + output + thoughts or (thoughts <= output and total == prompt + output))
    )


def gemini_usage(body: dict[str, Any]) -> dict[str, Any] | None:
    """Gemini includes cached input. Some models also include thoughts in candidates."""
    meta = body.get("usageMetadata")
    if not isinstance(meta, dict):
        return None
    prompt = _tokens(meta.get("promptTokenCount"))
    tools = _tokens(meta.get("toolUsePromptTokenCount"))
    output = _tokens(meta.get("candidatesTokenCount"))
    thoughts = _tokens(meta.get("thoughtsTokenCount"))
    total = _tokens(meta.get("totalTokenCount"))
    # Check inclusion against raw totals before excluding separately billed Search/Maps.
    if not total or total != prompt + tools + output:
        output += thoughts
    if not _grounded(body):
        prompt += tools
    if not prompt and not output:
        return None
    inputs = {}
    outputs = {}
    if "cachedContentTokenCount" in meta:
        inputs["cached_tokens"] = _tokens(meta["cachedContentTokenCount"])
    if "cacheTokensDetails" in meta:
        inputs["cached_audio_tokens"] = _audio(meta["cacheTokensDetails"])
    if "promptTokensDetails" in meta:
        inputs["audio_tokens"] = _audio(meta["promptTokensDetails"])
    if "candidatesTokensDetails" in meta:
        outputs["audio_tokens"] = _audio(meta["candidatesTokensDetails"])
    if tools:
        inputs["tool_use_tokens"] = tools
    if thoughts:
        outputs["reasoning_tokens"] = thoughts
    usage: dict[str, Any] = {
        "prompt_tokens": prompt, "completion_tokens": output, "total_tokens": total or prompt + output,
    }
    if inputs:
        usage["prompt_tokens_details"] = inputs
    if outputs:
        usage["completion_tokens_details"] = outputs
    return usage
