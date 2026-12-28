"""Single-attempt, buffered OpenAI storage for an already authorized binding.

Only json_body is for output policy and eventual publication. Keep upstream_id
private, and settle usage only on create. The caller owns authorization,
durability, activation, and handling ambiguous sends without replay.
"""

import asyncio
import math
import re
from collections.abc import Callable
from dataclasses import dataclass, field, replace
from decimal import Decimal

import httpx

from .. import harness_wire
from ..gateway_core import budget_evidence
from ..gateway_core.errors import GatewayError
from ..gateway_core.wire_fields import MAX_TOOLS
from . import openai_response_contract as contract, responses, stored_functions, stored_history, transport
from .plausible import MOST_TOKENS
from .request_json import strict_json

_MAX_BYTES = 4 * 1024 * 1024
_RESPONSE_ID = re.compile(r"resp_(?!fb_)[A-Za-z0-9_-]{1,250}")
_LOCAL_ID = re.compile(r"resp_fb_[a-f0-9]{64}")
_SNAPSHOT_DATE = re.compile(r"[0-9]{4}-[0-9]{2}-[0-9]{2}")
# Only known text and function fields, even for fields we discard. New billing
# dimensions and event wrappers must not silently change the settlement.
_FIELDS = {
    "id", "object", "model", "created_at", "completed_at", "status", "error",
    "incomplete_details", "store", "background", "service_tier", "output", "usage",
    "instructions", "metadata", "max_output_tokens", "max_tool_calls", "tools",
    "parallel_tool_calls", "tool_choice", "previous_response_id", "conversation",
    "prompt", "prompt_cache_key", "prompt_cache_retention", "reasoning",
    "safety_identifier", "temperature", "text", "top_logprobs", "top_p",
    "truncation", "user",
}


@dataclass(frozen=True, slots=True)
class StoredResult:
    upstream_id: str = field(repr=False)
    status_code: int
    json_body: dict = field(repr=False)
    usage: dict | None
    projection_digest: str | None = field(default=None, repr=False)
    history: str | None = field(default=None, repr=False)

    def public_body(self, local_id: str) -> dict:
        """Supply the opaque handle only after the caller has activated it."""
        if (
            not isinstance(local_id, str) or not _LOCAL_ID.fullmatch(local_id)
            or self.upstream_id in local_id or self.json_body.get("id", local_id) != local_id
        ):
            raise StoredError(400)
        return {**self.json_body, "id": local_id}


class StoredError(GatewayError):
    """No provider body, exception text, URL, headers or retry hints."""

    def __init__(self, status: int | None, *, provider_status: int | None = None, dispatched: bool = False):
        self.provider_status = provider_status
        self.dispatched = dispatched
        self.definitely_unsent = self.request_scoped = not dispatched and provider_status is None
        super().__init__(status, "Stored response unavailable", upstream=provider_status is not None)


def decode_object(raw: bytes) -> dict:
    """Decode the original caller bytes before any lossy JSON parsing."""
    try:
        value = strict_json(raw)
        if isinstance(value, dict):
            return value
    except (ValueError, RecursionError):
        pass
    raise ValueError("Invalid stored response JSON")


@dataclass(frozen=True, slots=True)
class StoredPolicy:
    """Per-call capabilities keyed by exact openai-* IDs.

    The default requires exact echoes, no explicit reasoning effort and
    no expense receipt. Snapshot approval requires equal
    input, output and cached rates across the entire prompt range.
    """

    supported_efforts: Callable[[str], tuple[str, ...]] = lambda model: ()
    snapshot_prices_match: Callable[[str, str], bool] = lambda alias, snapshot: False
    freeze_token_prices: Callable[[str], dict | None] = lambda model: None
    # Separate retention consent. Existing operators store references only.
    capture_history: bool = False

    def for_child(self) -> "StoredPolicy":
        # An explicit replay cannot be a new root, even on a capture-enabled route.
        return replace(self, capture_history=False, snapshot_prices_match=_DEFAULT.snapshot_prices_match)


_DEFAULT = StoredPolicy()


def supported_request(body: dict, *, secrets: tuple[str, ...] = (), policy: StoredPolicy = _DEFAULT) -> bool:
    """Admit buffered messages with local functions but no replay."""
    if not isinstance(body, dict):
        return False
    alias = body.get("model")
    return (
        isinstance(alias, str) and alias in contract.SUPPORTED_MODELS
        and body.get("store") is True
        and contract.supported_request(
            {**body, "store": False}, False, candidate_model=alias, supported_efforts=policy.supported_efforts,
        )
        and stored_functions.supported(body, secrets)
        and contract._text_input(body.get("input"), replay=False)
        and ("text" not in body or contract._plain_text(body["text"], gpt5=alias in contract._GPT5))
    )


def _usage(data: dict, limit: int | None) -> dict:
    if not harness_wire.verified_response_usage(data, "response." + data["status"]):
        raise ValueError
    raw = data["usage"]
    if (
        raw.keys() != {"input_tokens", "output_tokens", "total_tokens", "input_tokens_details", "output_tokens_details"}
        or not raw["input_tokens"] or not raw["output_tokens"] or raw["total_tokens"] > MOST_TOKENS
        or limit is not None and raw["output_tokens"] > limit
    ):
        raise ValueError
    for side, name in (("input_tokens", "cached_tokens"), ("output_tokens", "reasoning_tokens")):
        details = raw[side + "_details"]
        if not isinstance(details, dict):
            raise ValueError
        if side == "input_tokens" and details.keys() == {name, "cache_write_tokens"}:
            # Keep the provider's observed zero on the wire. Stored text rates
            # have no cache-write price, so any other reported value is invalid.
            writes = details["cache_write_tokens"]
            if type(writes) is not int or writes != 0:
                raise ValueError
        elif details.keys() != {name}:
            raise ValueError
        count = details[name]
        if type(count) is not int or not 0 <= count <= raw[side]:
            raise ValueError
    usage = responses.responses_usage(data)
    if usage is None:
        raise ValueError
    # The stateless normalizer omits zero reasoning. Preserve an observed zero.
    usage.setdefault("completion_tokens_details", {"reasoning_tokens": 0})
    return usage


def rejected_receipt(model: str, prices: dict | None, prompt: int, output: int, cached: int) -> dict | None:
    """Reconstruct the exact provider expense from the authorized text schedule."""
    if (
        model not in contract.SUPPORTED_MODELS or not prices
        or prices["model"] != model or prices["source"] != "openai"
        or any(type(n) is not int for n in (prompt, output, cached))
        or prompt <= 0 or output <= 0 or prompt + output >= 2**31 or not 0 <= cached <= prompt
    ):
        return None
    tier = next((t for t in prices["tiers"]
                 if t["max_prompt_tokens"] is None or prompt <= t["max_prompt_tokens"]), None)
    if not tier or tier["cache_read_known"] is not True:
        return None
    rates = (tier["input_per_1k"], tier["cache_rates"][0], tier["output_per_1k"])
    plain, read, out = map(Decimal, rates)
    if any(not rate.is_finite() or rate <= 0 for rate in (plain, read, out)):
        return None
    # ProviderExpense retains sub-microdollars. Reasoning is already in output.
    cost = ((prompt - cached) * plain + cached * read + output * out) / 1000
    return {
        "model": model, "price_source": "openai", "prompt_tokens": prompt,
        "completion_tokens": output, "cache_read_tokens": cached,
        "input_per_1k": rates[0], "cache_read_per_1k": rates[1], "output_per_1k": rates[2],
        "cost_usd": format(cost, "f"),
    }


def _expense(alias: str, prices: dict | None, usage: dict) -> dict | None:
    return rejected_receipt(alias, prices, usage["prompt_tokens"], usage["completion_tokens"],
                            usage["cache_read_input_tokens"])


class _Incomplete(ValueError):
    """Only normalized counts cross the rejection boundary."""

    def __init__(self, usage: dict):
        self.usage = usage


def _output(items: list, secrets: tuple[str, str], controls: dict, *, incomplete: bool = False) -> list:
    """Rebuild visible text and inert calls without reusable provider IDs."""
    if not isinstance(items, list):
        raise ValueError
    tools = {tool["name"]: tool for tool in controls["tools"]}
    choice = controls["tool_choice"]
    seen = set()
    item_ids = set()
    output = []
    statuses = ("completed", "incomplete") if incomplete else ("completed",)
    for item in items:
        if not isinstance(item, dict) or item.get("status", "completed") not in statuses:
            raise ValueError
        if tools and "id" in item:
            item_id = item["id"]
            prefix = {"reasoning": "rs", "message": "msg", "function_call": "fc"}.get(item.get("type"))
            if (not prefix or not isinstance(item_id, str) or item_id in item_ids
                    or not re.fullmatch(prefix + r"_(?!fb_)[A-Za-z0-9_-]{1,250}", item_id)):
                raise ValueError
            item_ids.add(item_id)
        if item.get("type") == "reasoning":
            if item.keys() - {"type", "id", "status", "summary"} or item.get("summary") != []:
                raise ValueError
            continue
        if item.get("type") == "function_call":
            raw = item.get("arguments")
            if not isinstance(raw, str) or len(seen) >= MAX_TOOLS:
                raise ValueError
            call = stored_functions.call(
                item, None if incomplete else decode_object(raw.encode()), tools=tools, choice=choice,
                parallel=controls["parallel_tool_calls"], seen=seen, index=len(output), secrets=secrets,
            )
            if call is not None:
                output.append(call)
            continue
        parts = item.get("content")
        if (
            item.keys() - {"type", "id", "role", "content", "status", "phase"}
            or item.get("type") != "message" or item.get("role") != "assistant"
            or not isinstance(parts, list) or (not parts and not incomplete)
        ):
            raise ValueError
        if incomplete:
            # Confirm the text-only pricing contract without extracting partial text.
            if any(not isinstance(part, dict) or part.get("type") not in ("output_text", "refusal")
                   for part in parts):
                raise ValueError
            continue
        texts = []
        for part in parts:
            if (
                not isinstance(part, dict) or part.keys() - {"type", "text", "annotations", "logprobs"}
                or part.get("type") != "output_text" or not isinstance(part.get("text"), str)
                or part.get("annotations", []) != [] or part.get("logprobs") not in (None, [])
            ):
                raise ValueError
            texts.append(part["text"])
        text = stored_functions.mask("".join(texts), secrets, tools=bool(tools))
        if not text:
            raise ValueError
        output.append({
            "type": "message", "role": "assistant", "status": "completed",
            "id": f"msg_fb_{len(output)}" if tools else f"msg_{len(output)}",
            "content": [{"type": "output_text", "text": text, "annotations": []}],
        })
    if incomplete:
        return []
    if not output or (not seen and (choice == "required" or isinstance(choice, dict))):
        raise ValueError
    # SDK output_text joins adjacent messages without separators.
    combined = "".join(o["content"][0]["text"] for o in output if o["type"] == "message")
    if combined != stored_functions.mask(combined, secrets, tools=bool(tools)):
        raise ValueError
    return output


def _matches_model(echo: object, model: str, policy: StoredPolicy = _DEFAULT) -> bool:
    if echo == model:
        return True
    prefix = model + "-"
    if (
        not isinstance(echo, str) or not echo.startswith(prefix)
        or not _SNAPSHOT_DATE.fullmatch(echo[len(prefix):])
    ):
        return False

    return policy.snapshot_prices_match("openai-" + model, "openai-" + echo) is True


def _result(data: dict, *, model: str, key: str, local_id: str | None, expected: str | None,
            deleting: bool, limit: int | None, request_digest: str | None = None,
            projection_digest: str | None = None, policy: StoredPolicy = _DEFAULT) -> StoredResult:
    identifier = data.get("id")
    if (
        not isinstance(identifier, str) or not _RESPONSE_ID.fullmatch(identifier)
        or (expected is not None and identifier != expected)
        or identifier in (local_id or "") or key in identifier
    ):
        raise ValueError
    if deleting:
        if (
            data.keys() != {"object", "id", "deleted"}
            or data["object"] != "response.deleted" or data["deleted"] is not True
        ):
            raise ValueError
        return StoredResult(identifier, 200, {**data, "id": local_id}, None)
    if (
        data.keys() - _FIELDS or data.get("object") != "response"
        or not _matches_model(data.get("model"), model, policy)
        or data.get("status") not in ("completed", "incomplete") or data.get("store") is not True
        or data.get("background", False) is not False or data.get("service_tier", "default") != "default"
        or "created_at" not in data or not stored_functions.supported(data, (key, identifier))
        or data.get("truncation", "disabled") != "disabled"
        or data.get("prompt_cache_retention") not in (None, "in_memory")
        or any(data.get(k) is not None for k in ("previous_response_id", "conversation", "prompt", "max_tool_calls"))
    ):
        raise ValueError
    controls = stored_functions.controls(data)
    if controls["tools"] and "text" in data and not contract._plain_text(
        data["text"], gpt5="openai-" + model in contract._GPT5,
    ):
        raise ValueError
    # Match the exact controls encoded before POST, even if the caller mutates
    # its request while the transport is awaiting the provider.
    if expected is None and stored_functions.digest(controls) != request_digest:
        raise ValueError
    usage = _usage(data, limit)
    if data["status"] == "incomplete":
        echoed_limit = data.get("max_output_tokens")
        if echoed_limit is not None and (type(echoed_limit) is not int or echoed_limit != limit):
            raise ValueError
        _output(data.get("output"), (key, identifier), controls, incomplete=True)
        raise _Incomplete(usage)
    public = {
        "object": "response", "model": "openai-" + model, "status": "completed",
        "store": True, "background": False, "error": None, "incomplete_details": None,
        **controls, "output": _output(data.get("output"), (key, identifier), controls), "usage": data["usage"],
    }
    for name in ("created_at", "completed_at"):
        if name in data:
            if type(data[name]) is not int or not 0 <= data[name] < 2**63:
                raise ValueError
            public[name] = data[name]
    # No raw tool data in the local store. Legacy handles have no digest
    # and can never gain functions via GET. Bind the entire visible projection
    # including argument strings, usage and order, excluding only the local ID.
    projected = stored_functions.digest(public) if controls["tools"] else None
    if expected is not None and projected != projection_digest:
        raise ValueError
    # Reserve space for the post-settlement handle before accepting the output.
    if local_id is not None:
        public["id"] = local_id
    if len(responses._encode({**public, "id": local_id or "resp_fb_" + "0" * 64})) > _MAX_BYTES:
        raise ValueError
    return StoredResult(identifier, 200, public, usage, projected)


async def _read(response: httpx.Response) -> dict:
    if response.headers.get("content-encoding", "identity").lower() != "identity":
        raise ValueError
    length = response.headers.get("content-length")
    if length is not None and (not re.fullmatch("[0-9]{1,20}", length) or int(length) > _MAX_BYTES):
        raise ValueError
    raw = bytearray()
    async for chunk in response.stream:
        if len(raw) + len(chunk) > _MAX_BYTES:
            raise ValueError
        raw.extend(chunk)
    if length is not None and len(raw) != int(length):
        raise ValueError
    return decode_object(bytes(raw))


async def _close(client: httpx.AsyncBaseTransport, response: httpx.Response | None) -> None:
    try:
        if response is not None:
            await response.aclose()
    finally:
        await client.aclose()


async def _send(method: str, *, model: str, key: str, timeout: float, local_id: str | None,
                upstream_id: str | None = None, body: dict | None = None,
                projection_digest: str | None = None, policy: StoredPolicy = _DEFAULT) -> StoredResult:
    if (
        not isinstance(model, str) or "openai-" + model not in contract.SUPPORTED_MODELS
        or not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key)
        or not (
            method == "POST" and local_id is None
            or isinstance(local_id, str) and _LOCAL_ID.fullmatch(local_id) and key not in local_id
        )
        or type(timeout) not in (float, int) or not 0 < timeout < math.inf
    ):
        raise StoredError(400)
    headers = {"authorization": f"Bearer {key}", "accept": "application/json", "accept-encoding": "identity"}
    url = responses._URL
    content = None
    limit = request_digest = None
    if method == "POST":
        if not supported_request(body, secrets=(key,), policy=policy) or body["model"] != "openai-" + model:
            raise StoredError(400)
        limit = body.get("max_output_tokens")
        headers["content-type"] = "application/json"
        try:
            request_digest = stored_functions.digest(stored_functions.controls(body))
            content = responses._encode({**body, "model": model, "service_tier": "default"})
        except (TypeError, ValueError, RecursionError):
            raise StoredError(400) from None
    else:
        if (not isinstance(upstream_id, str) or not _RESPONSE_ID.fullmatch(upstream_id)
                or upstream_id in local_id or key in upstream_id):
            raise StoredError(400)
        url += "/" + upstream_id

    # Use HTTPX's transport directly. No cookie jar, redirects, proxy discovery,
    # URL logging, ambient native retries or backend without DELETE support.
    status = None
    dispatched = False
    rejected_usage = receipt = None
    try:
        async with asyncio.timeout(timeout) as deadline:
            if method == "POST":
                alias = "openai-" + model
                prices = policy.freeze_token_prices(alias)
            deadlines = httpx.Timeout(timeout, connect=min(timeout, transport.CONNECT_TIMEOUT_S))
            request = httpx.Request(method, url, headers=headers, content=content,
                                    extensions={"timeout": deadlines.as_dict()})
            client = httpx.AsyncHTTPTransport(trust_env=False, retries=0)
            response = None
            try:
                dispatched = True
                if method == "POST":
                    budget_evidence.sent()
                response = await client.handle_async_request(request)
                status = response.status_code
                transport.note_answer(response, (key,))
                if method == "POST":
                    budget_evidence.observe(request.url, response.headers, secrets=(key,))
                if status != 200:
                    raise ValueError
                data = await _read(response)
            finally:
                await transport._drain_close(asyncio.create_task(_close(client, response)))
            try:
                result = _result(data, model=model, key=key, local_id=local_id, expected=upstream_id,
                                 deleting=method == "DELETE", limit=limit, request_digest=request_digest,
                                 projection_digest=projection_digest, policy=policy)
            except _Incomplete as exc:
                if method == "POST":
                    rejected_usage = exc.usage
                    receipt = _expense(alias, prices, rejected_usage)
                raise
            if method == "POST" and policy.capture_history is True:
                result = replace(result, history=stored_history.capture(content, data, result.json_body, key))
            # Synchronous validation cannot be interrupted by asyncio.timeout.
            if asyncio.get_running_loop().time() >= deadline.when():
                # A late but validated POST still has exact accounting evidence.
                if method == "POST":
                    rejected_usage = result.usage
                    receipt = _expense(alias, prices, rejected_usage)
                raise TimeoutError
            return result
    except (TimeoutError, httpx.TimeoutException):
        code = 504
    except Exception:
        # Never let even a malformed header, URL-bearing exception or diagnostic
        # body become the public exception context.
        code = None if status is None else status if 400 <= status < 600 else 502
    error = StoredError(code, provider_status=status, dispatched=dispatched)
    if method == "POST" and status == 200:
        error.rejected_provider_model = alias
        error.usage = rejected_usage
        error.rejected_provider_receipt = receipt
    raise error


async def create(body: dict, *, model: str, key: str, timeout: float, local_id: str | None = None,
                 policy: StoredPolicy = _DEFAULT) -> StoredResult:
    return await _send("POST", body=body, model=model, key=key, timeout=timeout, local_id=local_id, policy=policy)


async def retrieve(upstream_id: str, *, model: str, key: str, timeout: float, local_id: str,
                   projection_digest: str | None = None, policy: StoredPolicy = _DEFAULT) -> StoredResult:
    return await _send("GET", upstream_id=upstream_id, model=model, key=key, timeout=timeout, local_id=local_id,
                       projection_digest=projection_digest, policy=policy)


async def delete(upstream_id: str, *, model: str, key: str, timeout: float, local_id: str) -> StoredResult:
    return await _send("DELETE", upstream_id=upstream_id, model=model, key=key, timeout=timeout, local_id=local_id)
