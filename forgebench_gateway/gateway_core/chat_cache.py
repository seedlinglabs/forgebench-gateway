"""Process-local exact reuse of direct OpenAI text Chat completions."""

import json
from collections.abc import Mapping
from dataclasses import dataclass
from time import time
from uuid import uuid4

from .embedding_cache import BoundedResponseCache, _Flight, reusable_headers, request_mode as request_mode
from .results import GatewayCompletion

_REQUEST_FIELDS = {
    "model", "messages", "temperature", "stream", "max_tokens", "max_completion_tokens",
}
_ROLES = ("user", "assistant", "system", "developer")
_ANSWER_REQUIRED = {"id", "object", "created", "model", "choices", "usage"}
_ANSWER_FIELDS = _ANSWER_REQUIRED | {"system_fingerprint", "service_tier"}
_CHOICE_FIELDS = {"index", "finish_reason", "message", "logprobs"}
_NULL_MESSAGE_FIELDS = {"refusal", "tool_calls", "function_call", "audio"}
_MESSAGE_FIELDS = {"role", "content", "annotations"} | _NULL_MESSAGE_FIELDS
_USAGE_FIELDS = {
    "prompt_tokens", "completion_tokens", "total_tokens",
    "prompt_tokens_details", "completion_tokens_details",
}
_PROMPT_DETAILS = {"cached_tokens", "audio_tokens"}
_COMPLETION_DETAILS = {
    "reasoning_tokens", "audio_tokens", "accepted_prediction_tokens", "rejected_prediction_tokens",
}
_MAX_COUNT = (1 << 53) - 1  # Largest exactly interoperable JSON integer.


def _text(value: object) -> bool:
    if type(value) is not str:
        return False
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        return False
    return True


def eligible(body: dict) -> bool:
    """Check a decoded request before considering it for exact reuse."""
    if type(body) is not dict or body.keys() - _REQUEST_FIELDS:
        return False
    temperature = body.get("temperature")
    model = body.get("model")
    messages = body.get("messages")
    if (
        type(temperature) not in (int, float) or temperature != 0
        or body.get("stream", False) is not False
        or not _text(model) or not model.strip()
        or type(messages) is not list or not messages
    ):
        return False
    limits = body.keys() & {"max_tokens", "max_completion_tokens"}
    if len(limits) > 1 or any(type(body[key]) is not int or body[key] <= 0 for key in limits):
        return False
    return all(
        type(message) is dict and message.keys() == {"role", "content"}
        and message["role"] in _ROLES and _text(message["content"])
        for message in messages
    )


def _count(value: object, maximum: int = _MAX_COUNT) -> bool:
    return type(value) is int and 0 <= value <= maximum


def _usage_details(details: object, fields: set[str], maximum: int) -> bool:
    return details is None or (
        type(details) is dict and not details.keys() - fields
        and all(value is None or _count(value, maximum) for value in details.values())
        and details.get("audio_tokens") in (None, 0)
    )


def _valid_usage(usage: object) -> bool:
    if type(usage) is not dict or usage.keys() - _USAGE_FIELDS:
        return False
    prompt = usage.get("prompt_tokens")
    completion = usage.get("completion_tokens")
    total = usage.get("total_tokens")
    return (
        _count(prompt) and _count(completion) and _count(total)
        and total == prompt + completion
        and _usage_details(usage.get("prompt_tokens_details"), _PROMPT_DETAILS, prompt)
        and _usage_details(usage.get("completion_tokens_details"), _COMPLETION_DETAILS, completion)
    )


def _stopped_text(choices: object) -> bool:
    if type(choices) is not list or len(choices) != 1:
        return False
    choice = choices[0]
    if (
        type(choice) is not dict or choice.keys() - _CHOICE_FIELDS
        or type(choice.get("index")) is not int or choice["index"] != 0
        or choice.get("finish_reason") != "stop" or choice.get("logprobs") is not None
    ):
        return False
    message = choice.get("message")
    if type(message) is not dict or message.keys() - _MESSAGE_FIELDS:
        return False
    content = message.get("content")
    return (
        message.get("role") == "assistant" and _text(content) and bool(content.strip())
        and all(message.get(key) is None for key in _NULL_MESSAGE_FIELDS)
        and message.get("annotations") in (None, [])
    )


def reusable(body: dict, answer: dict, headers: Mapping[str, str]) -> bool:
    """Check a completed response after the adapter restores the request's model alias."""
    if not eligible(body) or not isinstance(headers, Mapping):
        return False
    # Defer to any upstream cache policy. Never store or replay the headers here.
    if not reusable_headers(headers):
        return False
    if (
        type(answer) is not dict or not _ANSWER_REQUIRED <= answer.keys() <= _ANSWER_FIELDS
        or answer["object"] != "chat.completion" or answer["model"] != body["model"]
        or not _text(answer["id"]) or not answer["id"].strip()
        or not _count(answer["created"])
    ):
        return False
    fingerprint = answer.get("system_fingerprint")
    return (
        (fingerprint is None or (_text(fingerprint) and bool(fingerprint.strip())))
        and answer.get("service_tier") in (None, "auto", "default", "flex", "scale", "priority")
        and _stopped_text(answer["choices"])
        and _valid_usage(answer["usage"])
    )


class ChatCache(BoundedResponseCache[dict]):
    """Process-local text completions. Keys omit raw credentials and prompts."""

    _kind = "Chat"

    def finish(self, key: bytes, owner: _Flight, body: dict, result: GatewayCompletion | None) -> None:
        def publish():
            if result is not None and result.wire_json_verified:
                self.put(key, body, result.body, result.headers)

        self._finish(key, owner, publish)

    def replay(self, key: bytes) -> dict | None:
        raw = self.get(key)
        if raw is None:
            return None
        answer = json.loads(raw)
        answer["id"] = "chatcmpl-local-" + uuid4().hex
        answer["created"] = int(time())
        return answer

    def put(self, key: bytes, body: dict, answer: dict, headers: Mapping[str, str]) -> None:
        if not reusable(body, answer, headers):
            return
        payload = {name: value for name, value in answer.items() if name not in ("id", "created")}
        self._put(key, json.dumps(payload, ensure_ascii=False, separators=(",", ":")).encode())


@dataclass(slots=True)
class ChatReuse:
    """Cache state owned by a single validated standalone request."""

    cache: ChatCache
    key: bytes
    mode: str
    status: str | None = None
