"""OpenAI job proofs for managed batches, independent of the HTTP and control planes."""

import asyncio
import json
import re
import secrets
from uuid import uuid4

from ..gateway_core.batch_store import BatchStore, Conflict, File, Job
from ..gateway_core.errors import GatewayError
from ..gateway_core.resource_ledger import Unavailable
from . import batch_contract as codec
from . import batch_files, batch_operations, batch_output, batch_pricing
from .request_json import unique_members

COLLECTION = "/v1/batches"
ITEM = COLLECTION + "/{batch_id}"
CANCEL = ITEM + "/cancel"
ROUTES = {COLLECTION: ("GET", "POST"), ITEM: ("GET",), CANCEL: ("POST",)}
_INTENT = "forgebench_batch_intent"
_TERMINAL = ("completed", "failed", "expired", "cancelled")
_ACTIVE = ("validating", "in_progress", "finalizing", "cancelling")
_TIMES = ("created_at", "expires_at", "in_progress_at", "finalizing_at", "cancelling_at",
          "cancelled_at", "completed_at", "failed_at", "expired_at")
_TOTALS = ("input_tokens", "output_tokens", "prompt_tokens", "completion_tokens", "total_tokens")
_FILE = re.compile(r"file-[A-Za-z0-9][A-Za-z0-9_-]{0,127}")


def _require(condition):
    if not condition:
        raise GatewayError(502, "Invalid batch evidence")


def submission(raw: bytes) -> dict:
    try:
        body = json.loads(raw.decode(), object_pairs_hook=unique_members)
        if not isinstance(body, dict):
            raise ValueError
        batch_operations.validate_create(body)
        metadata = body.get("metadata") or {}
        if _INTENT in metadata or len(metadata) >= 16:
            raise ValueError
        # Lone surrogates cannot be represented by the API response.
        json.dumps(metadata, ensure_ascii=False).encode()
        return body
    except (ValueError, RecursionError):
        raise GatewayError(400, "Invalid batch request") from None


def pending(item: File, route, summary: dict, metadata: dict | None) -> Job:
    quote = batch_pricing.freeze(summary, item.contract, route.target.model, route.rates)
    return Job("batch_fb_" + secrets.token_hex(32), item.owner, route.binding, item.handle, item.upstream,
               uuid4().hex, quote, secrets.token_hex(32), metadata)


def _metadata(job: Job) -> dict:
    return {**(job.metadata or {}), _INTENT: job.marker}


def public(job: Job) -> dict:
    observed = job.snapshot
    if observed is None:
        raise Unavailable
    # A list may run while evidence is still being downloaded. No terminal
    # outputs or timestamps are public before settlement commits.
    result = {k: observed[k] for k in _TIMES if k in observed and (
        job.phase == "done" or k.removesuffix("_at") not in _TERMINAL
    )}
    result.update(id=job.handle, object="batch", endpoint=job.quote["binding"]["endpoint"],
                  input_file_id=job.input_handle, output_file_id=job.output, error_file_id=job.errors,
                  completion_window="24h", request_counts=observed.get("request_counts"),
                  metadata=job.metadata, status="finalizing" if job.phase == "reporting" else observed["status"])
    if job.phase == "done" and (usage := codec.public_usage(observed.get("usage"))) is not None:
        result["usage"] = usage
    return result


def _snapshot(job: Job, response, key: str, expected: str | None):
    data = response.json_body
    binding = job.quote["binding"]
    _require(response.status_code == 200 and batch_operations._batch(data))
    _require((expected is None or data["id"] == expected) and key not in data["id"])
    _require(data.get("metadata") == _metadata(job) and data.get("input_file_id") == job.input_remote
             and data.get("completion_window") == "24h" and data.get("endpoint") == binding["endpoint"])
    previous = job.snapshot or {}
    status = data.get("status")
    terminal = status in _TERMINAL
    _require(terminal or status in _ACTIVE)
    if not terminal and previous:
        _require(_ACTIVE.index(status) >= _ACTIVE.index(previous["status"]))
    snap = dict(id=data["id"], endpoint=binding["endpoint"], status=status)
    if data.get("model") is not None:
        _require(isinstance(data["model"], str) and re.fullmatch(
            re.escape(job.quote["upstream"]) + r"(?:-[0-9]{4}-[0-9]{2}-[0-9]{2})?", data["model"]
        ))
        snap["model"] = data["model"]
    _require(data.get("created_at") is not None)
    for name in _TIMES:
        stamp = data.get(name)
        if stamp is not None:
            _require(type(stamp) is int and 0 < stamp < 2**63 and stamp >= data["created_at"])
            _require(previous.get(name, stamp) == stamp)
            snap[name] = stamp
    seen = {job.input_remote}
    for name in ("output_file_id", "error_file_id"):
        value = data.get(name)
        if previous.get(name):
            _require(value == previous[name])
        if value is not None:
            _require(isinstance(value, str) and _FILE.fullmatch(value) and value not in seen and key not in value)
            seen.add(value)
            snap[name] = value
    prior = previous.get("request_counts", {})
    counts = data.get("request_counts")
    if counts is not None or prior:
        _require(isinstance(counts, dict))
        current = {}
        for field in ("total", "completed", "failed"):
            value = counts.get(field)
            _require(type(value) is int and prior.get(field, 0) <= value <= len(binding["ids"]))
            current[field] = value
        _require(current["completed"] + current["failed"] <= current["total"])
        snap["request_counts"] = current
    if data.get("usage") is not None:
        _require(isinstance(data["usage"], dict))
        totals = {name: data["usage"][name] for name in _TOTALS if name in data["usage"]}
        _require(all(type(v) is int and 0 <= v <= 2**31 - 1 for v in totals.values()))
        # Active snapshots hold numeric lower bounds only. Retain just the
        # two public detail counters on the final, immutable observation.
        if terminal and (usage := codec.public_usage(data["usage"])) is not None:
            for field in ("input_tokens_details", "output_tokens_details"):
                totals[field] = usage[field]
        snap["usage"] = totals
    # Active usage is a lower bound, not an exact total for later successes.
    # Keep it private when a later poll omits usage or changes field names.
    floor = dict(previous.get("usage_floor", {}))
    for name, value in previous.get("usage", {}).items():
        floor[name] = max(value, floor.get(name, 0))
    if floor:
        snap["usage_floor"] = floor
    if terminal:
        codec.completed_count(snap, binding)
    return snap, terminal


def file_metadata(result, size: int, key: str, *, item=None, purpose="batch"):
    data = result.json_body
    _require(result.status_code == 200 and isinstance(data, dict) and data.get("object") == "file"
             and data.get("purpose") == purpose and "error" not in data
             and isinstance(data.get("id"), str) and _FILE.fullmatch(data["id"]) and key not in data["id"]
             and type(data.get("bytes")) is int and data["bytes"] == size
             and type(data.get("created_at")) is int and 0 < data["created_at"] < 2**63
             and data.get("status") == "processed"
             and (item is None or (data["id"] == item.upstream and data["created_at"] == item.created)))
    return data["id"], data["created_at"]


async def read_output(item: File, route) -> bytes:
    """Recheck the bytes charged at settlement before serving every download."""
    target = route.target
    response = await batch_files.read(item.upstream, content=True, key=target.key,
                                      timeout=target.timeout, max_bytes=item.wire_size)
    raw = response.content
    _require(response.status_code == 200 and len(raw) == item.wire_size)
    _require(await asyncio.to_thread(codec.digest, raw) == item.contract["digest"])
    data = await asyncio.to_thread(batch_output.project, raw, kind=item.contract["kind"],
                                   quote=item.contract["quote"])
    _require(len(data) == item.size)
    return data


async def _proof(job: Job, target, kind: str):
    remote = job.snapshot[kind + "_file_id"]
    meta = await batch_files.read(remote, content=False, key=target.key, timeout=target.timeout)
    size = meta.json_body.get("bytes") if isinstance(meta.json_body, dict) else None
    _require(type(size) is int and 0 < size <= batch_output.MAX_BYTES)
    fid, created = file_metadata(meta, size, target.key, purpose="batch_output")
    _require(remote == fid)
    reply = await batch_files.read(remote, content=True, key=target.key, timeout=target.timeout, max_bytes=size)
    raw = reply.content
    _require(reply.status_code == 200 and len(raw) == size)
    content, ids = await asyncio.to_thread(batch_output.project_with_ids, raw, kind=kind, quote=job.quote)
    contract = dict(kind=kind, model=job.quote["binding"]["model"], quote=job.quote,
                    digest=await asyncio.to_thread(codec.digest, raw))
    item = File("file-fb-" + secrets.token_hex(32), job.owner, job.route, remote, created, len(content), size, contract)
    return item, ids, raw


async def reconcile(store: BatchStore, job: Job, route) -> Job:
    """A retry after a partial terminal read uses the same IDs, counts and quote."""
    if job.phase != "reporting" or job.route != route.binding:
        raise Conflict
    files = []
    seen = set()
    output = None
    for kind, field in (("output", "completed"), ("error", "failed")):
        if job.snapshot.get(kind + "_file_id") is None:
            continue
        item, ids, raw = await _proof(job, route.target, kind)
        _require(len(ids) == job.snapshot["request_counts"][field] and seen.isdisjoint(ids))
        seen.update(ids)
        files.append(item)
        if kind == "output":
            output = raw
    tally = await asyncio.to_thread(batch_pricing.settle, job.quote, job.snapshot, output)
    prompt, completion = tally["prompt_tokens"], tally["completion_tokens"]
    floor = job.snapshot.get("usage_floor", {})
    for name, total in zip(_TOTALS, (prompt, completion, prompt, completion, prompt + completion), strict=True):
        _require(total >= floor.get(name, 0))
    return await asyncio.to_thread(store.settle, job, tally["total_cost"], tuple(files))


async def exchange(store: BatchStore, job: Job, route, *, create=False, cancel=False, recover_id=None) -> Job:
    """Each POST requires a durable claim by the caller. Recovery can only issue GET."""
    if job.route != route.binding:
        raise Unavailable
    if job.phase == "done":
        return job
    if job.phase == "reporting":
        return await reconcile(store, job, route)
    expected = job.remote or recover_id
    if create:
        if job.phase != "dispatched" or expected or cancel:
            raise Conflict
        method, path = "POST", COLLECTION
        body = dict(input_file_id=job.input_remote, endpoint=job.quote["binding"]["endpoint"],
                    completion_window="24h", metadata=_metadata(job))
    else:
        if not expected or (cancel and (not job.cancel_sent or job.phase != "live")):
            raise Conflict
        method = "POST" if cancel else "GET"
        path = COLLECTION + "/" + expected + ("/cancel" if cancel else "")
        body = {}
    target = route.target
    reply = await batch_operations.send_batch(method, path, body, key=target.key, timeout=target.timeout,
                                               unique_fields=True)
    observation, terminal = _snapshot(job, reply, target.key, expected)
    fresh = await asyncio.to_thread(store.observe, job, observation, terminal)
    return await reconcile(store, fresh, route) if terminal else fresh
