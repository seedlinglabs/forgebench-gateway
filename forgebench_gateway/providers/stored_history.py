"""Private, single-turn evidence for explicit text replay.

Capture only from the actual serialized outbound request and a validated
terminal response. This module never resolves a resource or sends a request.
The encrypted stores supply ownership, route, settlement and lifetime.
"""

import json
import re
from dataclasses import dataclass
from math import ceil

from ..prompt_sizing import prompt_bound
from . import stored_functions

_HANDLE = re.compile(r"resp_fb_[0-9a-f]{64}")
_MODELS = {"gpt-4.1", "gpt-4.1-mini", "gpt-4o-mini"}
_FIELDS = {"model", "input", "instructions", "store", "max_output_tokens", "stream", "background",
           "service_tier", "truncation"}
_MAX_TEXT = 16 * 1024
_MAX_HISTORY = 32 * 1024
_MAX_OUTPUT = 4096


def _text(value, secrets=()):
    if (type(value) is not str or not value.strip() or len(value) > _MAX_TEXT
            or len(value.encode()) > _MAX_TEXT or stored_functions.mask(value, secrets) != value):
        raise ValueError
    return value


def _turn(body, secrets=()):
    if (body.keys() - _FIELDS or body.get("store") is not True
            or body.get("stream", False) is not False or body.get("background", False) is not False
            or body.get("service_tier", "default") != "default" or body.get("truncation", "disabled") != "disabled"
            or type(body.get("max_output_tokens")) is not int or not 16 <= body["max_output_tokens"] <= _MAX_OUTPUT):
        raise ValueError
    instructions = _text(body["instructions"], secrets) if "instructions" in body else None
    value = body["input"]
    if isinstance(value, list):
        item, = value
        if (not isinstance(item, dict) or item.keys() - {"role", "type", "content"}
                or item.get("type", "message") != "message" or item.get("role") != "user"):
            raise ValueError
        value = item["content"]
        if isinstance(value, list):
            part, = value
            if not isinstance(part, dict) or part.keys() != {"type", "text"} or part["type"] != "input_text":
                raise ValueError
            value = part["text"]
    return instructions, _text(value, secrets)


def _encode(model, instructions, question, answer):
    encoded = json.dumps(["text-v1", model, instructions, question, answer],
                         ensure_ascii=False, separators=(",", ":"))
    if len(encoded.encode()) > _MAX_HISTORY:
        raise ValueError
    return encoded


def capture(content: bytes, data: dict, public: dict, key: str) -> str | None:
    """Ineligible roots still settle and publish normally. Never save partial history."""
    try:
        if len(content) > 2 * _MAX_HISTORY:
            return None
        sent = json.loads(content)
        model = sent["model"]
        if (model not in _MODELS or data["model"] != model or data["status"] != "completed"
                or data.get("error") is not None or data.get("incomplete_details") is not None
                or data.get("instructions") != sent.get("instructions")
                or data.get("reasoning") is not None or data["usage"]["output_tokens_details"]["reasoning_tokens"]
                or data.get("tools", []) != []):
            return None
        secrets = (key, data["id"])
        instructions, question = _turn(sent, secrets)
        item, = data["output"]
        if (item["type"] != "message" or item["status"] != "completed" or item.get("phase") is not None
                or item["role"] != "assistant"):
            return None
        part, = item["content"]
        answer = _text(part["text"], secrets)
        if part["type"] != "output_text" or answer != public["output"][0]["content"][0]["text"]:
            return None
        return _encode(model, instructions, question, answer)
    except (ValueError, TypeError, KeyError, IndexError, RecursionError):
        return None


@dataclass(frozen=True, slots=True, repr=False)
class Replay:
    """Immutable evidence. Make fresh views for policy and for the governed create."""

    model: str
    instructions: str | None
    question: str
    answer: str
    next_instructions: str | None
    followup: str
    maximum: int

    def body(self) -> dict:
        # A previous turn's top-level instructions are reviewed but are not
        # inherited as privileged directions by the next turn.
        return {
            "model": "openai-" + self.model, "store": True, "max_output_tokens": self.maximum,
            **({"instructions": self.next_instructions} if self.next_instructions is not None else {}),
            "input": [{"role": "user", "content": self.question},
                      {"role": "assistant", "content": self.answer},
                      {"role": "user", "content": self.followup}],
        }

    def policy_messages(self, response: dict | None = None) -> list[dict]:
        messages = [{"role": "system", "content": text} for text in (self.instructions, self.next_instructions)
                    if text is not None] + self.body()["input"]
        if response is not None:
            # Review only the validated public projection, after accounting has
            # been established. Denied output must still be billed.
            item, = response["output"]
            part, = item["content"]
            if (response["status"] != "completed" or item["type"] != "message"
                    or item["role"] != "assistant" or part["type"] != "output_text"):
                raise ValueError
            messages.append({"role": "assistant", "content": _text(part["text"])})
        return messages

    def prompt_ceiling(self) -> int:
        body = self.body()
        return ceil(prompt_bound(self.policy_messages(), body).for_model(body["model"]))


def parent_handle(body: dict) -> str:
    handle = body.get("previous_response_id") if isinstance(body, dict) else None
    if not isinstance(handle, str) or not _HANDLE.fullmatch(handle):
        raise ValueError
    return handle


def expand(body: dict, *, handle: str, alias: str, model: str, history: str | None) -> Replay:
    """Use only authenticated store evidence. Never guess missing fields from usage or GET."""
    try:
        if (parent_handle(body) != handle or model not in _MODELS or body["model"] != alias
                or type(history) is not str or len(history) > _MAX_HISTORY):
            raise ValueError
        child = body.copy()
        del child["previous_response_id"]
        next_instructions, followup = _turn(child)
        version, original, instructions, question, answer = json.loads(history)
        if (version != "text-v1" or original != model
                or history != _encode(model, instructions, question, answer)):
            raise ValueError
        return Replay(model, None if instructions is None else _text(instructions),
                      _text(question), _text(answer), next_instructions, followup, child["max_output_tokens"])
    except (ValueError, TypeError, KeyError, RecursionError):
        raise ValueError("Response unavailable") from None
