"""Translate between Gemini GenerateContent and Chat Completions.

``to_chat`` converts requests and preserves thought signatures needed for
follow-up turns. ``from_chat`` converts buffered replies. ``StreamTranslator``
holds the finish event until usage arrives or the stream closes so the
last chunk carries both finish reason and token counts.
"""

from __future__ import annotations

import json
import math
import uuid
from typing import Any, Mapping, Optional

from .harness_wire import _detail_parts

__all__ = [
    "GeminiRequestError",
    "StreamTranslator",
    "count_view",
    "error_body",
    "from_chat",
    "model_entry",
    "split_target",
    "sse",
    "to_chat",
]

# LiteLLM's key (inside ``provider_specific_fields``) for a Gemini thought
# signature, on both the tool calls it returns and the ones it accepts.
SIGNATURE_FIELD = "thought_signature"
# LiteLLM may instead fold the signature into the tool call id: ``<id>__thought__<sig>``.
_ID_SEPARATOR = "__thought__"

SUPPORTED_METHODS = ("generateContent", "streamGenerateContent", "countTokens")


class GeminiRequestError(ValueError):
    """A request this door cannot serve; the router answers it with a 400."""


# --------------------------------------------------------------------------
# Path
# --------------------------------------------------------------------------


def split_target(target: str) -> tuple[str, str]:
    """``(model, method)`` out of the path after ``/v1beta/models/``.

    Model ids may contain ``/`` and ``:`` (``openrouter/x/y``,
    ``us.amazon.nova-lite-v1:0``) so the method is whatever follows the LAST
    ``:``; a target with no ``:`` has no method. A leading ``models/`` (the SDK
    sends the resource name) is stripped from the model.
    """
    model, sep, method = target.rpartition(":")
    if not sep:
        model, method = target, ""
    if model.startswith("models/"):
        model = model[len("models/"):]
    return model.strip(), method.strip()


# --------------------------------------------------------------------------
# Request: Gemini -> chat messages + extra
# --------------------------------------------------------------------------

_EFFORT_BY_LEVEL = {"LOW": "low", "MEDIUM": "medium", "HIGH": "high"}


def _new_call_id() -> str:
    return f"call_{uuid.uuid4().hex[:24]}"


def _is_image(mime: Any) -> bool:
    return isinstance(mime, str) and mime.lower().startswith("image/")


def _pick(obj: Mapping[str, Any], *names: str) -> Any:
    """The first present key: Gemini's REST JSON is camelCase but the SDKs and
    hand-written clients also send snake_case."""
    for name in names:
        if name in obj:
            return obj[name]
    return None


def _system_text(instruction: Any) -> str:
    if isinstance(instruction, str):
        return instruction
    if not isinstance(instruction, Mapping):
        return ""
    parts = instruction.get("parts")
    if isinstance(parts, list):
        texts = [p["text"] if isinstance(p, Mapping) else p for p in parts]
        return "\n".join(t for t in texts if isinstance(t, str) and t)
    text = instruction.get("text")
    return text if isinstance(text, str) else ""


def _lower_types(schema: Any) -> Any:
    """OpenAPI ``type`` enums (``OBJECT``, ``STRING``) lowercased recursively.
    Only a STRING ``type`` is touched, so a property that is itself named
    ``type`` (whose value is a schema object) is left alone."""
    if isinstance(schema, list):
        return [_lower_types(v) for v in schema]
    if not isinstance(schema, dict):
        return schema
    return {
        k: (v.lower() if k == "type" and isinstance(v, str) else _lower_types(v))
        for k, v in schema.items()
    }


def _json_text(value: Any) -> str:
    return json.dumps(value, default=str)


def _response_content(response: Any) -> str:
    """A functionResponse's result as the tool message content: JSON of
    ``response.result`` when present, else of the whole ``response``."""
    if isinstance(response, Mapping) and "result" in response:
        return _json_text(response["result"])
    return _json_text(response if response is not None else {})


class _Round:
    """The tool calls of the current model turn that still await a response."""

    def __init__(self) -> None:
        self.open: list[tuple[str, str]] = []  # (id, name), oldest first

    def add(self, call_id: str, name: str) -> None:
        self.open.append((call_id, name))

    def take(self, call_id: Optional[str], name: str) -> Optional[str]:
        for i, (cid, cname) in enumerate(self.open):
            if (call_id and cid == call_id) or (not call_id and cname == name):
                del self.open[i]
                return cid
        return None


def _user_part(part: Mapping[str, Any]) -> Optional[dict[str, Any]]:
    """A chat content part for one non-function Gemini part, or None."""
    text = part.get("text")
    if isinstance(text, str):
        return {"type": "text", "text": text}
    inline = _pick(part, "inlineData", "inline_data")
    if isinstance(inline, Mapping) and isinstance(inline.get("data"), str):
        mime = _pick(inline, "mimeType", "mime_type") or "application/octet-stream"
        url = f"data:{mime};base64,{inline['data']}"
        if _is_image(mime):
            return {"type": "image_url", "image_url": {"url": url}}
        return {"type": "file", "file": {"file_data": url}}
    file_data = _pick(part, "fileData", "file_data")
    if isinstance(file_data, Mapping):
        uri = _pick(file_data, "fileUri", "file_uri")
        mime = _pick(file_data, "mimeType", "mime_type")
        if isinstance(uri, str) and uri:
            if _is_image(mime):
                return {"type": "image_url", "image_url": {"url": uri}}
            # Fetching a remote file is deferred: the model is at least told it exists.
            return {"type": "text", "text": f"[attached file: {uri}" + (f" ({mime})]" if mime else "]")}
    return None


def _collapse(parts: list[dict[str, Any]]) -> Any:
    """A lone text part is a plain string; anything else stays a part list."""
    if len(parts) == 1 and parts[0]["type"] == "text":
        return parts[0]["text"]
    return parts


def _is_user_turn(content: Mapping[str, Any]) -> bool:
    # Gemini's role is optional (a single-turn body omits it) and means user;
    # the legacy "function" role carries tool results, also a user-side turn.
    return content.get("role") in (None, "", "user", "function")


def _convert_content(content: Mapping[str, Any], rnd: _Round) -> list[dict[str, Any]]:
    parts = content.get("parts")
    if not isinstance(parts, list):
        return []
    parts = [p for p in parts if isinstance(p, Mapping) and not p.get("thought")]
    if _is_user_turn(content):
        return _convert_user(parts, rnd)
    return _convert_model(parts, rnd)


def _part_signature(part: Mapping[str, Any]) -> Optional[str]:
    sig = _pick(part, "thoughtSignature", "thought_signature")
    return sig if isinstance(sig, str) and sig else None


def _convert_model(parts: list[Mapping[str, Any]], rnd: _Round) -> list[dict[str, Any]]:
    texts: list[str] = []
    calls: list[dict[str, Any]] = []
    text_signature: Optional[str] = None
    for part in parts:
        if isinstance(part.get("text"), str):
            texts.append(part["text"])
            text_signature = _part_signature(part) or text_signature
        call = _pick(part, "functionCall", "function_call")
        if isinstance(call, Mapping) and call.get("name"):
            call_id = str(call.get("id") or _new_call_id())
            rnd.add(call_id, str(call["name"]))
            entry: dict[str, Any] = {
                "id": call_id, "type": "function",
                "function": {"name": str(call["name"]), "arguments": _json_text(call.get("args") or {})},
            }
            sig = _part_signature(part)
            if sig:
                entry["provider_specific_fields"] = {SIGNATURE_FIELD: sig}
            calls.append(entry)
    text = "".join(texts)
    if not text and not calls:
        return []
    message: dict[str, Any] = {"role": "assistant", "content": text or None}
    if calls:
        message["tool_calls"] = calls
    if text_signature:
        message["provider_specific_fields"] = {SIGNATURE_FIELD: text_signature}
    return [message]


def _convert_user(parts: list[Mapping[str, Any]], rnd: _Round) -> list[dict[str, Any]]:
    tool_messages: list[dict[str, Any]] = []
    content: list[dict[str, Any]] = []
    for part in parts:
        reply = _pick(part, "functionResponse", "function_response")
        if isinstance(reply, Mapping):
            name = str(reply.get("name") or "")
            call_id = rnd.take(str(reply["id"]) if reply.get("id") else None, name)
            body = _response_content(reply.get("response"))
            if call_id is not None:
                tool_messages.append({"role": "tool", "tool_call_id": call_id, "content": body})
            else:
                # Nothing to pair with (a truncated history): a dangling tool
                # message would be refused upstream, so keep the result as text.
                content.append({"type": "text", "text": f"[result of {name or 'a tool call'}: {body}]"})
            continue
        converted = _user_part(part)
        if converted is not None:
            content.append(converted)
    out = tool_messages
    if content:
        out.append({"role": "user", "content": _collapse(content)})
    return out


def _tools(body: Mapping[str, Any]) -> list[dict[str, Any]]:
    out: list[dict[str, Any]] = []
    tools = body.get("tools")
    for tool in tools if isinstance(tools, list) else []:
        decls = _pick(tool, "functionDeclarations", "function_declarations") if isinstance(tool, Mapping) else None
        for decl in decls if isinstance(decls, list) else []:
            if not isinstance(decl, Mapping) or not decl.get("name"):
                continue
            schema = _pick(decl, "parametersJsonSchema", "parameters_json_schema")
            if schema is None:
                schema = _lower_types(decl.get("parameters"))
            fn: dict[str, Any] = {"name": str(decl["name"])}
            if decl.get("description"):
                fn["description"] = str(decl["description"])
            fn["parameters"] = schema if isinstance(schema, dict) else {"type": "object", "properties": {}}
            out.append({"type": "function", "function": fn})
    return out


def _tool_choice(body: Mapping[str, Any]) -> Any:
    cfg = _pick(body.get("toolConfig") or body.get("tool_config") or {}, "functionCallingConfig", "function_calling_config")
    if not isinstance(cfg, Mapping):
        return None
    mode = str(cfg.get("mode") or "").upper()
    if mode in ("AUTO", "VALIDATED"):
        return "auto"
    if mode == "NONE":
        return "none"
    if mode == "ANY":
        names = _pick(cfg, "allowedFunctionNames", "allowed_function_names")
        if isinstance(names, list) and len(names) == 1:
            return {"type": "function", "function": {"name": str(names[0])}}
        return "required"
    return None


def _effort(thinking: Any) -> Optional[str]:
    if not isinstance(thinking, Mapping):
        return None
    level = _pick(thinking, "thinkingLevel", "thinking_level")
    if isinstance(level, str) and level.upper() in _EFFORT_BY_LEVEL:
        return _EFFORT_BY_LEVEL[level.upper()]
    budget = _pick(thinking, "thinkingBudget", "thinking_budget")
    if isinstance(budget, bool) or not isinstance(budget, (int, float)) or budget <= 0:
        return None  # 0 is "off"; -1 is "dynamic", which the provider default already is
    return "low" if budget <= 1024 else "medium" if budget <= 8192 else "high"


def _generation(cfg: Mapping[str, Any]) -> dict[str, Any]:
    extra: dict[str, Any] = {}
    count = _pick(cfg, "candidateCount", "candidate_count")
    if isinstance(count, int) and not isinstance(count, bool) and count > 1:
        raise GeminiRequestError("candidateCount greater than 1 is not supported")
    for src, dst in (
        (("maxOutputTokens", "max_output_tokens"), "max_tokens"),
        (("temperature",), "temperature"),
        (("topP", "top_p"), "top_p"),
        (("seed",), "seed"),
        (("presencePenalty", "presence_penalty"), "presence_penalty"),
        (("frequencyPenalty", "frequency_penalty"), "frequency_penalty"),
    ):
        value = _pick(cfg, *src)
        if value is not None:
            extra[dst] = value
    stop = _pick(cfg, "stopSequences", "stop_sequences")
    if isinstance(stop, list) and stop:
        extra["stop"] = [str(s) for s in stop]
    if _pick(cfg, "responseMimeType", "response_mime_type") == "application/json":
        schema = _pick(cfg, "responseJsonSchema", "response_json_schema")
        if schema is None:
            schema = _lower_types(_pick(cfg, "responseSchema", "response_schema"))
        extra["response_format"] = (
            {"type": "json_schema", "json_schema": {"name": "response", "schema": schema}}
            if isinstance(schema, dict) else {"type": "json_object"}
        )
    effort = _effort(_pick(cfg, "thinkingConfig", "thinking_config"))
    if effort:
        extra["reasoning_effort"] = effort
    return extra


def to_chat(body: Mapping[str, Any], model: str) -> tuple[list[dict[str, Any]], dict[str, Any], Optional[bool]]:
    """``(messages, extra, stream_hint)`` for a GenerateContent body.

    ``extra`` is built directly in the shape ``gateway.build_upstream_payload``
    forwards, so chat's request model is not involved. ``stream_hint`` is
    reserved and always None: the METHOD in the path decides streaming.
    Raises :class:`GeminiRequestError` for a request that cannot be served.
    """
    messages: list[dict[str, Any]] = []
    system = _system_text(_pick(body, "systemInstruction", "system_instruction"))
    if system:
        messages.append({"role": "system", "content": system})

    rnd = _Round()
    contents = body.get("contents")
    for content in contents if isinstance(contents, list) else []:
        if not isinstance(content, Mapping):
            continue
        messages.extend(_convert_content(content, rnd))
        if _is_user_turn(content):
            rnd = _Round()  # a non-model turn ends the round

    extra: dict[str, Any] = {}
    cfg = _pick(body, "generationConfig", "generation_config")
    if isinstance(cfg, Mapping):
        extra.update(_generation(cfg))
    tools = _tools(body)
    if tools:
        extra["tools"] = tools
        choice = _tool_choice(body)
        if choice is not None:
            extra["tool_choice"] = choice
    return messages, extra, None


def count_view(body: Mapping[str, Any]) -> list[dict[str, Any]]:
    """An OpenAI-style message list for the token estimate. Accepts
    ``{contents}`` or ``{generateContentRequest: {contents, ...}}``."""
    inner = _pick(body, "generateContentRequest", "generate_content_request")
    if isinstance(inner, Mapping):
        body = inner
    try:
        messages, _extra, _hint = to_chat(body, "")
    except GeminiRequestError:
        return []
    return messages


# --------------------------------------------------------------------------
# Response: chat -> Gemini
# --------------------------------------------------------------------------

_FINISH = {"length": "MAX_TOKENS", "content_filter": "SAFETY"}


def _finish_reason(reason: Any) -> str:
    return _FINISH.get(reason, "STOP") if isinstance(reason, str) else "STOP"


def _int(value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return 0
    return max(0, int(value)) if math.isfinite(value) else 0


def _usage_metadata(usage: Any) -> Optional[dict[str, int]]:
    """Gemini's usageMetadata from a chat ``usage`` block. Gemini counts thinking
    tokens separately from the candidate's, chat includes them in the completion."""
    if not isinstance(usage, Mapping) or not usage:
        return None
    prompt = _int(usage.get("prompt_tokens"))
    completion = _int(usage.get("completion_tokens"))
    details = usage.get("completion_tokens_details")
    thoughts = _int(details.get("reasoning_tokens")) if isinstance(details, Mapping) else 0
    cached_details = usage.get("prompt_tokens_details")
    cached = _int(cached_details.get("cached_tokens")) if isinstance(cached_details, Mapping) else 0
    out = {
        "promptTokenCount": prompt,
        "candidatesTokenCount": max(0, completion - thoughts),
        "totalTokenCount": _int(usage.get("total_tokens")) or prompt + completion,
    }
    if thoughts:
        out["thoughtsTokenCount"] = thoughts
    if cached:
        out["cachedContentTokenCount"] = cached
    return out


def _text_of(content: Any) -> str:
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    return "".join(
        p["text"] for p in content
        if isinstance(p, Mapping) and isinstance(p.get("text"), str)
    )


def _args(raw: Any) -> dict[str, Any]:
    if isinstance(raw, Mapping):
        return dict(raw)
    try:
        parsed = json.loads(raw) if isinstance(raw, str) and raw.strip() else {}
    except ValueError:
        return {}
    return parsed if isinstance(parsed, dict) else {}


def _signature_in(obj: Any) -> Optional[str]:
    fields = obj.get("provider_specific_fields") if isinstance(obj, Mapping) else None
    sig = fields.get(SIGNATURE_FIELD) if isinstance(fields, Mapping) else None
    return sig if isinstance(sig, str) and sig else None


def _call_signature(call: Any) -> tuple[Any, Optional[str]]:
    """``(clean id, signature)`` of a chat tool call (or stream fragment). The
    signature is looked for on the call, on its ``function`` object, then folded
    into the id; the id is returned without the folded suffix."""
    if not isinstance(call, Mapping):
        return None, None
    call_id = call.get("id")
    sig = _signature_in(call) or _signature_in(call.get("function"))
    if isinstance(call_id, str) and _ID_SEPARATOR in call_id:
        call_id, _, folded = call_id.partition(_ID_SEPARATOR)
        sig = sig or folded or None
    return call_id, sig


def _function_call_part(call_id: Any, name: Any, arguments: Any, signature: Optional[str] = None) -> dict[str, Any]:
    part: dict[str, Any] = {
        "functionCall": {"id": str(call_id or _new_call_id()), "name": str(name or ""), "args": _args(arguments)}
    }
    if signature:
        part["thoughtSignature"] = signature
    return part


def _thought_text(source: Mapping[str, Any]) -> str:
    """The model's reasoning text on a chat message or stream delta:
    ``reasoning_content`` (LiteLLM's normalised field), else the concatenated
    ``thinking_blocks[].thinking``."""
    text = source.get("reasoning_content")
    if isinstance(text, str) and text:
        return text
    blocks = source.get("thinking_blocks")
    if isinstance(blocks, list):
        return "".join(b["thinking"] for b in blocks if isinstance(b, Mapping) and isinstance(b.get("thinking"), str))
    return ""


def _candidate(parts: list[dict[str, Any]], finish: Optional[str] = None) -> dict[str, Any]:
    cand: dict[str, Any] = {"content": {"role": "model", "parts": parts}}
    if finish is not None:
        cand["finishReason"] = finish
    cand["index"] = 0
    return cand


def from_chat(body: Mapping[str, Any], model: str) -> dict[str, Any]:
    """A buffered chat-completions body as a GenerateContent response."""
    choices = body.get("choices")
    choice = choices[0] if isinstance(choices, list) and choices and isinstance(choices[0], Mapping) else {}
    message = choice.get("message") if isinstance(choice.get("message"), Mapping) else {}
    text = _text_of(message.get("content"))
    calls = message.get("tool_calls") if isinstance(message.get("tool_calls"), list) else []
    parts: list[dict[str, Any]] = []
    thought = _thought_text(message)
    if thought:
        parts.append({"text": thought, "thought": True})
    if text or not calls:
        parts.append({"text": text})
        sig = _signature_in(message)
        if sig and text:
            parts[-1]["thoughtSignature"] = sig
    for call in calls:
        fn = call.get("function") if isinstance(call, Mapping) and isinstance(call.get("function"), Mapping) else {}
        call_id, sig = _call_signature(call)
        parts.append(_function_call_part(call_id, fn.get("name"), fn.get("arguments"), sig))
    out: dict[str, Any] = {"candidates": [_candidate(parts, _finish_reason(choice.get("finish_reason")))]}
    usage = _usage_metadata(body.get("usage"))
    if usage is not None:
        out["usageMetadata"] = usage
    out["modelVersion"] = model
    if body.get("id"):
        out["responseId"] = str(body["id"])
    return out


class StreamTranslator:
    """chat-completions stream chunks (decoded dicts) -> GenerateContent chunks.

    ``feed`` takes one decoded chunk and returns the Gemini chunks it yields;
    ``close`` flushes what is still held. Text deltas pass straight through.
    Tool-call fragments accumulate by index and leave as complete
    ``functionCall`` parts when the finish arrives, because Gemini has no
    partial calls. The finish itself is HELD until the usage-only chunk (empty
    ``choices`` plus ``usage``) so ONE final chunk carries ``finishReason`` and
    ``usageMetadata``.
    """

    def __init__(self, model: str) -> None:
        self._model = model
        self._response_id: Optional[str] = None
        self._calls: dict[int, dict[str, Any]] = {}
        self._finish: Optional[str] = None
        self._usage: Optional[dict[str, int]] = None
        self._done = False

    def _chunk(self, parts: list[dict[str, Any]], finish: Optional[str] = None) -> dict[str, Any]:
        chunk: dict[str, Any] = {"candidates": [_candidate(parts, finish)], "modelVersion": self._model}
        if self._response_id:
            chunk["responseId"] = self._response_id
        return chunk

    def _flush_calls(self) -> list[dict[str, Any]]:
        if not self._calls:
            return []
        parts = [
            _function_call_part(c.get("id"), c.get("name"), "".join(c["args"]), c.get("sig"))
            for _, c in sorted(self._calls.items())
        ]
        self._calls = {}
        return [self._chunk(parts)]

    def _final(self) -> list[dict[str, Any]]:
        if self._finish is None:
            return []
        chunk = self._chunk([{"text": ""}], self._finish)
        if self._usage is not None:
            chunk["usageMetadata"] = self._usage
        self._finish = None
        self._done = True
        return [chunk]

    def feed(self, event: Mapping[str, Any]) -> list[dict[str, Any]]:
        if self._done or not isinstance(event, Mapping):
            return []
        if isinstance(event.get("error"), Mapping):
            err = event["error"]
            status = _error_status(err.get("code"), err.get("status"))
            self._done = True
            self._finish = None
            return [error_body(status, err.get("message") or "the upstream stream failed")]
        if event.get("id") and not self._response_id:
            self._response_id = str(event["id"])
        usage = _usage_metadata(event.get("usage"))
        if usage is not None:
            self._usage = usage

        out: list[dict[str, Any]] = []
        choices = event.get("choices")
        choice = choices[0] if isinstance(choices, list) and choices and isinstance(choices[0], Mapping) else None
        if choice is not None:
            delta = choice.get("delta") if isinstance(choice.get("delta"), Mapping) else {}
            thought = _thought_text(delta)
            if thought:
                out.append(self._chunk([{"text": thought, "thought": True}]))
            text = _text_of(delta.get("content"))
            if text:
                out.append(self._chunk([{"text": text}]))
            for frag in delta.get("tool_calls") or []:
                if not isinstance(frag, Mapping):
                    continue
                slot = self._calls.setdefault(_int(frag.get("index")), {"args": []})
                fn = frag.get("function") if isinstance(frag.get("function"), Mapping) else {}
                frag_id, sig = _call_signature(frag)
                if frag_id:
                    slot["id"] = frag_id
                if sig:
                    slot["sig"] = sig
                if fn.get("name"):
                    slot["name"] = fn["name"]
                if isinstance(fn.get("arguments"), str):
                    slot["args"].append(fn["arguments"])
            if choice.get("finish_reason"):
                out.extend(self._flush_calls())
                self._finish = _finish_reason(choice["finish_reason"])
        if self._finish is not None and usage is not None:
            out.extend(self._final())
        return out

    def close(self) -> list[dict[str, Any]]:
        """Whatever is still held, once the upstream stream has ended. A stream
        that ended without any finish emits nothing here."""
        if self._done:
            return []
        out = self._flush_calls()
        out.extend(self._final())
        return out


def sse(chunk: Mapping[str, Any]) -> bytes:
    """One GenerateContent chunk as an SSE event. Gemini's stream has no
    ``[DONE]`` sentinel and frames events with CRLF."""
    return f"data: {json.dumps(chunk)}\r\n\r\n".encode()


# --------------------------------------------------------------------------
# Errors in Google's own format
# --------------------------------------------------------------------------

_RPC_STATUS = {
    400: "INVALID_ARGUMENT",
    401: "UNAUTHENTICATED",
    402: "FAILED_PRECONDITION",
    403: "PERMISSION_DENIED",
    404: "NOT_FOUND",
    409: "ABORTED",
    429: "RESOURCE_EXHAUSTED",
    500: "INTERNAL",
    502: "UNAVAILABLE",
    503: "UNAVAILABLE",
    504: "DEADLINE_EXCEEDED",
}


def _error_status(*candidates: Any) -> int:
    """The HTTP status in an in-stream error frame. Chat emits ``status``, other
    upstreams ``code``; either may be an int or a digit string."""
    for value in candidates:
        if isinstance(value, str) and value.strip().isdigit():
            value = int(value)
        if isinstance(value, int) and not isinstance(value, bool) and 400 <= value <= 599:
            return value
    return 500


def error_body(status: int, detail: Any) -> dict[str, Any]:
    """Google's error envelope from any refusal detail the chokepoint raises,
    so every refusal reads the same whichever gate produced it."""
    message, _ = _detail_parts(detail)
    return {"error": {"code": status, "message": message, "status": _RPC_STATUS.get(status, "UNKNOWN")}}


# --------------------------------------------------------------------------
# Model list
# --------------------------------------------------------------------------


def model_entry(
    model_id: str, *, input_limit: Optional[int] = None, output_limit: Optional[int] = None
) -> dict[str, Any]:
    """One ``models.list`` entry; the token limits only when the catalog knows them."""
    entry: dict[str, Any] = {
        "name": f"models/{model_id}",
        "baseModelId": model_id,
        "displayName": model_id,
        "supportedGenerationMethods": list(SUPPORTED_METHODS),
    }
    if input_limit:
        entry["inputTokenLimit"] = int(input_limit)
    if output_limit:
        entry["outputTokenLimit"] = int(output_limit)
    return entry
