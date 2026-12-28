"""Request validation and reservation sizing for standalone stored Responses."""

from copy import deepcopy
from math import ceil

from ..gateway_core.strict_holds import input_ceiling
from ..prompt_sizing import prompt_bound
from . import responses, stored_responses
from .native import Target
from .resource_request import validate_headers as validate_headers

_POLICY = stored_responses.StoredPolicy()
# The stored Responses usage contract caps the combined token count at int32.
_MAX_TOTAL_TOKENS = 2**31 - 1


def _messages(body: dict) -> list[dict]:
    messages = []
    if "instructions" in body:
        messages.append({"role": "system", "content": body["instructions"]})
    inputs = body["input"]
    if isinstance(inputs, str):
        messages.append({"role": "user", "content": inputs})
        return messages
    # The stored contract permits only text parts. Keep assistant history and
    # every part because each one is sent upstream and contributes to usage.
    for item in inputs:
        content = item["content"]
        if isinstance(content, list):
            content = [{"type": "text", "text": part["text"]} for part in content]
        messages.append({"role": item["role"], "content": content})
    return messages


def prepare(body: dict, target: Target) -> tuple[dict, int]:
    """Validate an isolated provider request and bound its input reservation."""
    if (
        not isinstance(target, Target)
        or target.family != "openai"
        or target.destination
        or target.replicas
        or not isinstance(target.model, str)
    ):
        raise ValueError("Stored Responses require one first-party OpenAI target")
    if not isinstance(body, dict) or not isinstance(body.get("model"), str) or not body["model"]:
        raise ValueError("Expected a public model alias")
    limit = body.get("max_output_tokens")
    if type(limit) is not int or not 0 < limit <= _MAX_TOTAL_TOKENS:
        raise ValueError("Stored Responses require an explicit max_output_tokens within accounting limits")

    model = "openai-" + target.model
    request = {**body, "model": model}
    try:
        body["model"].encode("utf-8")
        # Reject invalid Unicode, non-finite numbers and recursive objects
        # before traversing any caller-supplied declarations.
        encoded = responses._encode(request)
        if not stored_responses.supported_request(request, secrets=(target.key,), policy=_POLICY):
            raise ValueError
        # The body holds only text. Its length covers fields that the prompt bound leaves out.
        bound = max(prompt_bound(_messages(request), request).for_model(model), input_ceiling(len(encoded), None))
        if not 0 < bound <= _MAX_TOTAL_TOKENS - limit:
            raise ValueError
        return deepcopy(request), ceil(bound)
    except (TypeError, ValueError, RecursionError):
        raise ValueError("Unsupported stored Responses request") from None
