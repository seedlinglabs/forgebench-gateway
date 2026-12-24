"""Project a single managed Batch result file without exposing provider metadata.

The caller binds the file to the job, reconciles counts and IDs across files,
and passes the original output bytes to batch_pricing.settle.
"""

import base64
import json
import math
import re
import struct
from io import BytesIO

from ..gateway_core.errors import GatewayError
from . import batch_contract as contract
from . import batch_pricing
from .request_json import strict_json
from .batch_limits import DEFAULT_LIMITS

MAX_BYTES = DEFAULT_LIMITS.file_max_bytes
_MAX_LINE = 1 << 20
_MAX_LINES = 1000  # Managed standalone admission limit.


def _require(valid: bool) -> None:
    if not valid:
        raise ValueError


def _single(rows: list) -> dict:
    _require(isinstance(rows, list) and len(rows) == 1)
    row = rows[0]
    _require(type(row["index"]) is int and row["index"] == 0)
    return row


def _chat(body: dict) -> dict:
    _require(body.get("object", "chat.completion") == "chat.completion" and "data" not in body)
    choice = _single(body["choices"])
    message, finish = choice["message"], choice["finish_reason"]
    _require(finish in ("stop", "length", "content_filter"))
    _require(message["role"] == "assistant" and message.get("function_call") is None)
    _require(message.get("tool_calls") in (None, []))
    content, refusal = message["content"], message.get("refusal")
    _require(refusal is None or isinstance(refusal, str))
    _require(isinstance(content, str) or (content is None and (bool(refusal) or finish == "content_filter")))
    public = dict(role="assistant", content=content)
    if refusal is not None:
        public["refusal"] = refusal
    return dict(object="chat.completion", choices=[dict(index=0, message=public, finish_reason=finish)])


def _embedding(body: dict, upstream: str, shape: list | None) -> dict:
    _require(body.get("object", "list") == "list" and "choices" not in body)
    item = _single(body["data"])
    _require(item.get("object", "embedding") == "embedding")
    vector = item["embedding"]
    # Legacy files and rows without explicit options carry no shape.
    width = 1536 if upstream == "text-embedding-3-small" else 3072
    if isinstance(vector, str):
        _require(0 < len(vector) <= 4 * ((width * 4 + 2) // 3))
        data = base64.b64decode(vector, validate=True)
        _require(0 < len(data) <= width * 4 and len(data) % 4 == 0)
        _require(shape is None or shape == ["base64", len(data) // 4])
        _require(base64.b64encode(data).decode() == vector)
        _require(all(math.isfinite(x) for (x,) in struct.iter_unpack("<f", data)))
    else:
        _require(isinstance(vector, list) and 0 < len(vector) <= width)
        _require(shape is None or shape == ["float", len(vector)])
        _require(all(type(x) in (float, int) and math.isfinite(x) for x in vector))
    return dict(object="list", data=[dict(object="embedding", index=0, embedding=vector)])


def _success(row: dict, binding: dict, upstream: str, cap: int) -> dict:
    response = row["response"]
    _require(row.get("error") is None and response.get("error") is None)
    _require(type(response["status_code"]) is int and response["status_code"] == 200)
    body = response["body"]
    _require(body.get("error") is None)
    pattern = re.escape(upstream) + r"(?:-\d{4}-\d{2}-\d{2})?"
    _require(re.fullmatch(pattern, body["model"], re.ASCII) is not None)
    chat = binding["endpoint"] == contract.CHAT
    reported = body["usage"]
    prompt = reported["prompt_tokens"]
    completion = reported["completion_tokens"] if chat else reported.get("completion_tokens", 0)
    _require(type(prompt) is int and prompt > 0 and type(completion) is int and 0 <= completion <= cap)
    contract.verify_totals(body, prompt, completion)
    usage = dict(prompt_tokens=prompt, total_tokens=prompt + completion)
    if "completion_tokens" in reported:
        usage["completion_tokens"] = completion
    result = _chat(body) if chat else _embedding(
        body, upstream, binding.get("vectors", {}).get(contract.digest(row["custom_id"].encode()))
    )
    result.update(model=binding["model"], usage=usage)
    return dict(status_code=200, body=result)


def _failure(row: dict) -> tuple[dict | None, dict | None]:
    response, error = row.get("response"), row.get("error")
    if response is not None:
        status, body = response["status_code"], response["body"]
        _require(error is None and type(status) is int and 400 <= status <= 599)
        _require(isinstance(body, dict) and not body.keys() & {"choices", "data", "usage"})
        error = body["error"]
    _require(isinstance(error, dict))
    code, message = error.get("code"), error.get("message")
    _require(code is None or isinstance(code, str))
    _require(message is None or isinstance(message, str))
    _require(bool((code or "").strip() or (message or "").strip()))
    if code not in ("batch_expired", "batch_cancelled"):
        code = "batch_request_failed"
    public = dict(code=code, message="Batch request failed")
    if response is None:
        return None, public
    return dict(status_code=response["status_code"], body=dict(error=public)), None


def project(raw: bytes, *, kind: str, quote: dict) -> bytes:
    """Return complete, bounded public JSONL or raise GatewayError(502)."""
    return project_with_ids(raw, kind=kind, quote=quote)[0]


def project_with_ids(raw: bytes, *, kind: str, quote: dict) -> tuple[bytes, set[str]]:
    """Return the public data and hashed row IDs to check across file boundaries."""
    try:
        _require(kind in ("output", "error") and isinstance(raw, bytes) and 0 < len(raw) <= MAX_BYTES)
        binding, upstream, _ = batch_pricing._restore(quote)
        _require(len(binding["ids"]) <= _MAX_LINES)
        remaining = dict(zip(binding["ids"], binding["caps"], strict=True))
        endpoint = binding["endpoint"]
        source, result = BytesIO(raw), BytesIO()
        tokens = 0
        while line := source.readline(_MAX_LINE + 1):
            _require(len(line) <= _MAX_LINE and bool(remaining))
            row = strict_json(line)
            identifier = row["custom_id"]
            _require(isinstance(identifier, str) and 0 < len(identifier) <= 128 and bool(identifier.strip()))
            row_key = contract.digest(identifier.encode())
            cap = remaining.pop(row_key)
            _require(row.get("method", "POST") == "POST")
            _require(row.get("url", endpoint) == endpoint and row.get("endpoint", endpoint) == endpoint)
            if kind == "output":
                response, error = _success(row, binding, upstream, cap), None
                tokens += response["body"]["usage"]["total_tokens"]
                _require(tokens <= 2**31 - 1)
            else:
                response, error = _failure(row)
            client_id = binding["client_ids"][row_key] if "client_ids" in binding else identifier
            public = dict(custom_id=client_id, response=response, error=error)
            encoded = json.dumps(public, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
            _require(len(encoded) + 1 <= _MAX_LINE and result.tell() + len(encoded) + 1 <= MAX_BYTES)
            result.write(encoded)
            result.write(b"\n")
        return result.getvalue(), set(binding["ids"]).difference(remaining)
    except (ValueError, KeyError, AttributeError, TypeError, OverflowError, RecursionError, GatewayError):
        raise GatewayError(502, "Invalid batch output") from None
