"""Carry visible Gemini Chat history to a different provider without its private state."""


def _without_signature(source: dict, field: str) -> dict:
    fields = source.get("provider_specific_fields")
    if not isinstance(fields, dict) or field not in fields:
        return source
    result = source.copy()
    rest = {k: v for k, v in fields.items() if k != field}
    if rest:
        result["provider_specific_fields"] = rest
    else:
        del result["provider_specific_fields"]
    return result


def _call(call: dict, signatures: set[str]) -> dict:
    call_id = call.get("id")
    function = call.get("function")
    if not isinstance(call_id, str) or not isinstance(function, dict):
        raise ValueError("Invalid Gemini tool call")
    clean, marker, embedded = call_id.partition("__thought__")
    if marker and (not clean or not embedded or embedded not in signatures):
        raise ValueError("Ambiguous Gemini tool call ID")
    for source in (call, function):
        fields = source.get("provider_specific_fields")
        if isinstance(fields, dict) and "thought_signature" in fields:
            sig = fields["thought_signature"]
            if not isinstance(sig, str) or sig not in signatures or (marker and sig != embedded):
                raise ValueError("Conflicting Gemini tool signatures")
    return {
        **_without_signature(call, "thought_signature"),
        "function": _without_signature(function, "thought_signature"),
        "id": clean,
    }


def portable_history(messages: list) -> list:
    """Recognize our signed Gemini replies. Only rewrite IDs paired with that turn."""
    history = None
    ids = None
    for i, message in enumerate(messages):
        if not isinstance(message, dict):
            continue
        role = message.get("role")
        if role == "tool" and ids is not None:
            key = message.get("tool_call_id")
            if not isinstance(key, str) or key not in ids:
                raise ValueError("Unmatched Gemini tool result")
            history[i] = {**message, "tool_call_id": ids.pop(key)}
            continue
        if role != "assistant":
            continue
        ids = None
        fields = message.get("provider_specific_fields")
        if not isinstance(fields, dict) or not fields.get("thought_signatures"):
            continue
        signatures = fields["thought_signatures"]
        if not isinstance(signatures, list) or not all(isinstance(s, str) and s for s in signatures):
            raise ValueError("Invalid Gemini thought signatures")
        signatures = set(signatures)
        reply = _without_signature(message, "thought_signatures")
        if reply.get("images") == []:
            del reply["images"]
        reply.pop("reasoning_content", None)
        blocks = reply.get("thinking_blocks")
        if isinstance(blocks, list) and all(
            isinstance(b, dict) and b.get("type") == "thinking" and isinstance(b.get("thinking"), str)
            and ("signature" not in b or (isinstance(b["signature"], str) and b["signature"] in signatures)) for b in blocks
        ):
            del reply["thinking_blocks"]
        calls = reply.get("tool_calls")
        if isinstance(calls, list):
            if not all(isinstance(c, dict) for c in calls):
                raise ValueError("Invalid Gemini tool call")
            clean = [_call(c, signatures) for c in calls]
            ids = {old["id"]: new["id"] for old, new in zip(calls, clean)}
            if len(set(ids.values())) != len(calls):
                raise ValueError("Duplicate Gemini tool call ID")
            reply["tool_calls"] = clean
        if history is None:
            history = messages.copy()
        history[i] = reply
    return messages if history is None else history
