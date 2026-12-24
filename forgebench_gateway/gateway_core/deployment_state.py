"""Provider resource handles cannot follow a standalone alias across credentials."""

from .results import PATH_COUNT_TOKENS, PATH_MESSAGES, PATH_RESPONSES, PATH_RESPONSES_COMPACT


def _objects(value):
    if isinstance(value, list):
        for item in value:
            if isinstance(item, dict):
                yield item


def _messages_state(body: dict) -> bool:
    container = body.get("container")
    if isinstance(container, str):
        return True
    if isinstance(container, dict) and (
        container.get("id") is not None
        or any(
            skill.get("type") == "custom" and skill.get("skill_id") is not None
            for skill in _objects(container.get("skills"))
        )
    ):
        return True

    # Follow only content and document sources, including nested tool results
    # and execution outputs. Tool inputs, schemas and metadata are caller data.
    pending = [message.get("content") for message in _objects(body.get("messages"))]
    while pending:
        block = pending.pop()
        if isinstance(block, list):
            pending.extend(block)
        elif isinstance(block, dict):
            if block.get("file_id") is not None or _sealed_thought(block):
                return True
            pending.append(block.get("source"))
            pending.append(block.get("content"))
    return False


def _sealed_thought(block: dict) -> bool:
    return (
        block.get("type") == "thinking" and block.get("signature") is not None
        or block.get("type") == "redacted_thinking" and block.get("data") is not None
    )


def _signed_assistant(message: dict) -> bool:
    # These are the three places the Gemini Chat adapter gets signatures
    # from. Do not search strings, function arguments or arbitrary metadata.
    if any(_sealed_thought(block) for block in _objects(message.get("thinking_blocks"))):
        return True
    fields = message.get("provider_specific_fields")
    if isinstance(fields, dict) and fields.get("thought_signatures"):
        return True
    for call in _objects(message.get("tool_calls")):
        call_id = call.get("id")
        if isinstance(call_id, str) and call_id.partition("__thought__")[2]:
            return True
        for source in (call, call.get("function")):
            if isinstance(source, dict):
                fields = source.get("provider_specific_fields")
                if isinstance(fields, dict) and fields.get("thought_signature"):
                    return True
    return False


def requires_single_deployment(path: str, body: dict) -> bool:
    if any(
        body.get(key) is not None for key in ("previous_response_id", "conversation", "previous_interaction_id")
    ):
        return True
    if path == PATH_RESPONSES_COMPACT:
        return True  # The encrypted result is bound to the credential that made it.
    if path in (PATH_MESSAGES, PATH_COUNT_TOKENS):
        return _messages_state(body)
    if path == "/v1/chat/completions":
        for message in _objects(body.get("messages")):
            if message.get("role") == "assistant" and _signed_assistant(message):
                return True
            audio = message.get("audio")
            if isinstance(audio, dict) and audio.get("id") is not None:
                return True
            # Developer content passes through the native role rewrite.
            for part in _objects(message.get("content")):
                file = part.get("file")
                if _sealed_thought(part) or (isinstance(file, dict) and file.get("file_id") is not None):
                    return True
    if path == PATH_RESPONSES:
        # The text-only adapter excludes stored input items, but forwards
        # output_text annotations, which can cite provider files.
        for item in _objects(body.get("input")):
            if item.get("type") in ("compaction", "reasoning"):
                return True
            for part in _objects(item.get("content")):
                if any(note.get("file_id") is not None for note in _objects(part.get("annotations"))):
                    return True
    return False
