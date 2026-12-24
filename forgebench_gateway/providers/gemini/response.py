"""Map buffered Gemini generateContent replies to chat completions."""

import json
import time
from typing import Any
from uuid import uuid4

from ..usage import gemini_usage

_BLOCKED = {
    "SAFETY", "RECITATION", "BLOCKLIST", "PROHIBITED_CONTENT", "SPII",
    "IMAGE_SAFETY", "IMAGE_PROHIBITED_CONTENT",
}
_FILTERED = _BLOCKED | {"LANGUAGE", "OTHER", "NO_IMAGE", "IMAGE_RECITATION", "IMAGE_OTHER", "ESCALATION"}


def finish_reason(reason: str | None, has_tools: bool = False) -> str:
    if has_tools:
        return "tool_calls"
    if reason in _FILTERED:
        return "content_filter"
    return "length" if reason == "MAX_TOKENS" else "stop"


def _message(parts: list[dict[str, Any]], offset: int) -> dict[str, Any]:
    text, thoughts, signatures, calls = [], [], [], []
    for part in parts:
        signature = part.get("thoughtSignature")
        if signature:
            signatures.append(signature)
        if part.get("text"):
            if part.get("thought"):
                block = {"type": "thinking", "thinking": part["text"]}
                if signature:
                    block["signature"] = signature
                thoughts.append(block)
            else:
                text.append(part["text"])
        if "functionCall" in part:
            fn = part["functionCall"]
            call_id = fn.get("id") or f"call_{uuid4().hex[:28]}"
            call: dict[str, Any] = {
                "id": f"{call_id}__thought__{signature}" if signature else call_id,
                "index": offset + len(calls),
                "type": "function",
                "function": {"name": fn["name"], "arguments": json.dumps(fn["args"], ensure_ascii=False)},
            }
            if signature:
                call["provider_specific_fields"] = {"thought_signature": signature}
            calls.append(call)
    message: dict[str, Any] = {"role": "assistant", "images": [], "thinking_blocks": thoughts}
    if text:
        message["content"] = "".join(text)
    if thoughts:
        message["reasoning_content"] = "".join(block["thinking"] for block in thoughts)
    if signatures:
        message["provider_specific_fields"] = {"thought_signatures": signatures}
    if calls:
        message["tool_calls"] = calls
    return message


def gemini_response(body: dict[str, Any], model: str) -> dict[str, Any]:
    candidates = body.get("candidates") or []
    blocked = "blockReason" in (body.get("promptFeedback") or {}) or (
        candidates and candidates[0].get("finishReason") in _BLOCKED
    )
    result: dict[str, Any] = {
        "id": (not blocked and body.get("responseId")) or f"chatcmpl-{uuid4()}",
        "object": "chat.completion",
        "created": int(time.time()),
        "model": body["modelVersion"].partition("@")[0] if body.get("modelVersion") else model,
        "choices": [],
    }
    usage = gemini_usage(body)
    if usage is not None:
        result["usage"] = usage
    if blocked:
        result["choices"].append({"index": 0, "finish_reason": "content_filter", "message": {"role": "assistant"}})
        return result
    offset = 0
    for index, candidate in enumerate(candidates):
        message = _message((candidate.get("content") or {}).get("parts") or [], offset)
        calls = message.get("tool_calls", [])
        offset += len(calls)
        reason = candidate.get("finishReason")
        choice = {
            "index": candidate.get("index", index),
            "message": message,
            "finish_reason": finish_reason(reason, bool(calls)),
        }
        if reason is not None:
            choice["provider_specific_fields"] = {"native_finish_reason": reason}
        result["choices"].append(choice)
    for source, target in (
        ("groundingMetadata", "vertex_ai_grounding_metadata"),
        ("urlContextMetadata", "vertex_ai_url_context_metadata"),
        ("safetyRatings", "vertex_ai_safety_results"),
        ("citationMetadata", "vertex_ai_citation_metadata"),
    ):
        result[target] = [c[source] for c in candidates if c.get(source)]
    return result
