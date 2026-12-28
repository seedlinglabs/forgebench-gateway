"""Managed OpenAI batches on one host, with no project-wide provider listing."""

import asyncio
import json
import logging
import os
import re
from collections.abc import Mapping
from contextlib import asynccontextmanager
from dataclasses import dataclass, field
from decimal import Decimal
from functools import partial
from io import BytesIO

import anyio
from fastapi import HTTPException, Request
from starlette.datastructures import UploadFile
from starlette.responses import JSONResponse, Response

from .. import request_limits
from ..gateway_core.batch_store import BatchStore, Conflict
from ..gateway_core.budget import BudgetExceeded
from ..gateway_core.budget_policy import _ClientBudgets
from ..gateway_core.errors import GatewayError
from ..gateway_core.resource_ledger import ResourceAuthority, Unavailable, fingerprint
from ..gateway_core.sqlite_client_keys import SQLiteClientKeys
from . import batch_contract as codec
from . import batch_files, uploads
from . import standalone_batch_jobs as jobs
from .batch_limits import BatchLimits
from .batch_pricing import BatchRates
from .native import Target
from .resource_request import validate_headers
from .unit_execution import UnitCall, UnitOutcome

FILES = "/v1/files"
ITEM = FILES + "/{file_id}"
CONTENT = ITEM + "/content"
ROUTES = {FILES: ("GET", "POST"), ITEM: ("GET", "DELETE"), CONTENT: ("GET",), **jobs.ROUTES}
_HEADERS = {"Cache-Control": "no-store", "x-should-retry": "false"}
_CHAT = {"gpt-4.1", "gpt-4.1-mini", "gpt-4o", "gpt-4o-mini"}
_EMBEDDINGS = {"text-embedding-3-small", "text-embedding-3-large"}


@dataclass(frozen=True, slots=True)
class Route:
    alias: str
    target: Target = field(repr=False)
    endpoint: str
    rates: BatchRates

    @property
    def binding(self):
        return fingerprint("openai", self.alias, self.target.model, self.endpoint, self.target.key)


class ManagedBatches:
    """A policy-bound capability. Never accept arbitrary request-selected credentials."""

    def __init__(self, entries, *, path, ledger_id, clients, teams, membership, prices,
                 embedding_prices, registry, admit, team_grants, environ: Mapping[str, str] | None = None,
                 strict_embeddings=frozenset()):
        if (not isinstance(entries, dict) or not 1 <= len(entries) <= 256
                or not isinstance(registry, SQLiteClientKeys)
                or any(not isinstance(alias, str) or not alias.strip() or kind not in ("chat", "embeddings")
                       for alias, kind in entries.items())):
            raise ValueError("Expected managed batch aliases with chat or embeddings mode")
        if environ is None:
            environ = os.environ
        key = environ.get("FORGEBENCH_BATCH_STORAGE_KEY", "")
        if not re.fullmatch(r"[A-Za-z0-9_-]{43}=", key):
            raise ValueError("Set a private Fernet key in FORGEBENCH_BATCH_STORAGE_KEY")
        try:
            self.store = BatchStore(path, ledger_id, key)
        except ImportError:
            raise ValueError("Install requirements-stored.txt to use managed batches") from None
        self.authority = ResourceAuthority(registry, admit, membership, team_grants, key)
        self.budgets = _ClientBudgets(path, clients, teams, membership, ledger_id)
        self._entries = dict(entries)
        self._prices = dict(prices)
        self._embedding_prices = dict(embedding_prices)
        self._strict_embeddings = strict_embeddings
        self.strict: frozenset[str] = frozenset()  # Aliases whose holds are ceilings.
        limits = BatchLimits.from_env(environ)
        interval = environ.get("FORGEBENCH_BATCH_POLL_SECONDS", "60")
        if not re.fullmatch(r"0|[1-9][0-9]{0,3}", interval) or (interval != "0" and not 10 <= int(interval) <= 3600):
            raise ValueError("FORGEBENCH_BATCH_POLL_SECONDS must be 0 or between 10 and 3600")
        self.poll_seconds = int(interval)
        self.limits = BatchLimits(min(limits.file_max_bytes, 4 << 20), min(limits.max_lines, 1000))

    def bind(self, targets, pools, registry, admit, membership, allowed, window, *, provider_keys):
        self.authority.bind(registry, admit, membership, provider_keys)
        routes = {}
        for alias, kind in self._entries.items():
            target = targets.get(alias)
            chat = kind == "chat"
            if (target is None or alias in pools or target.family != "openai" or target.destination
                    or target.replicas or target.model not in (_CHAT if chat else _EMBEDDINGS)):
                raise ValueError("Managed batches require a supported single direct OpenAI target")
            key = ("openai", target.model)
            if chat:
                price = self._prices.get(key)
                if not price or not price.output_per_token:
                    raise ValueError("Managed chat batches require positive text prices")
                rates = BatchRates(price.input_per_token, price.output_per_token)
            else:
                rates = BatchRates(self._embedding_prices.get(key, 0), 0)
            routes[alias] = Route(alias, target, codec.CHAT if chat else codec.EMBED, rates)
            if price.reserve_max_output if chat else key in self._strict_embeddings:
                self.strict |= {alias}
        return Serving(self, routes, allowed, window)


def _public_input(wire: bytes, binding: dict, limit: int) -> bytes:
    # Called only after checking the exact bytes against the authenticated binding.
    result = BytesIO()
    for line in BytesIO(wire):
        value = json.loads(line)
        value["body"]["model"] = binding["model"]
        if "client_ids" in binding:
            value["custom_id"] = binding["client_ids"][codec.digest(value["custom_id"].encode())]
        encoded = json.dumps(value, ensure_ascii=False, allow_nan=False, separators=(",", ":")).encode()
        if result.tell() + len(encoded) + 1 > limit:
            raise GatewayError(413, "Batch file too large")
        result.write(encoded)
        result.write(b"\n")
    return result.getvalue()


def _error(status, retry=None):
    code = {
        400: "invalid_request", 403: "permission_denied", 404: "not_found", 409: "conflict",
        413: "request_too_large", 429: "rate_limit_exceeded",
    }.get(status, "batch_unavailable")
    headers = {**_HEADERS, "Retry-After": retry} if retry else _HEADERS
    return JSONResponse({"error": {"type": code, "code": code, "message": code}}, status, headers=headers)


def _page(request, *, files):
    query = request.query_params
    if (len(query.multi_items()) != len(query) or query.keys() - {"limit", "order", "after", "purpose"}
            or ("purpose" in query and (not files or query["purpose"] not in ("batch", "batch_output")))
            or query.get("order", "desc") not in ("asc", "desc")
            or not re.fullmatch(r"[1-9][0-9]?|100", query.get("limit", "20"))):
        raise HTTPException(400)
    page = dict(limit=int(query.get("limit", "20")), after=query.get("after"), ascending=query.get("order") == "asc")
    if files:
        page["purpose"] = query.get("purpose")
    return page


def _list_response(data, more):
    return JSONResponse(dict(object="list", data=data, has_more=more,
                             first_id=data[0]["id"] if data else None, last_id=data[-1]["id"] if data else None),
                        headers=_HEADERS)


class Serving:
    def __init__(self, config, routes, allowed, window):
        self.config = config
        self.store = config.store
        self.routes = routes
        self.allowed = allowed
        self.window = window
        self.models = {alias: route.target.model for alias, route in routes.items()}
        self.embeddings = frozenset(alias for alias, route in routes.items() if route.endpoint == codec.EMBED)
        self.slots = anyio.CapacityLimiter(2)
        self.by_binding = {entry.binding: entry for entry in routes.values()}
        self.interval = config.poll_seconds

    async def poll_once(self):
        """Only recheck existing remote work, including after the submitting key expires."""
        if not self.interval:
            return False
        job = await asyncio.to_thread(self.store.due, self.interval)
        if job is None:
            return False
        try:
            route = self.by_binding.get(job.route)
            if not route:
                # Never substitute the new owner of a repointed alias or credential.
                raise Unavailable
            await jobs.exchange(self.store, job, route)
        except Conflict:
            # A concurrent caller may have won the compare-and-swap.
            pass
        except Exception:
            # This job has a lease. A failed GET or missing route must not
            # delay the other owners in this sweep. Never log provider details.
            logging.getLogger(__name__).warning("Batch poll unavailable, retaining the charge hold")
        return True

    async def _poll(self, pools):
        with pools.bind():
            while True:
                await asyncio.sleep(self.interval)
                for _ in range(32):
                    try:
                        if not await self.poll_once():
                            break
                    except Exception:
                        logging.getLogger(__name__).warning("Batch queue unavailable, pausing until the next sweep")
                        break

    @asynccontextmanager
    async def lifespan(self, pools):
        if not self.interval:
            yield
            return
        async with anyio.create_task_group() as group:
            group.start_soon(self._poll, pools)
            try:
                yield
            finally:
                group.cancel_scope.cancel()

    async def owner(self, request, access):
        return await self.config.authority.owner(request.state.credential_digest, access)

    async def _claim_for_send(self, request, access, owner, claim, undo):
        """Recheck authority after waiting for SQLite and before any upstream write.

        Thread cancellation cannot stop a transaction that is already writing.
        Wait for its outcome and undo only a claim made by this call. Once this
        method returns the caller enters transport and cannot assume zero sends.
        """
        worker = asyncio.create_task(asyncio.to_thread(claim))
        try:
            claimed = await asyncio.shield(worker)
            if await self.owner(request, access) != owner:
                raise Unavailable
            return claimed
        except BaseException:
            with anyio.CancelScope(shield=True):
                while not worker.done():
                    try:
                        await asyncio.shield(worker)
                    except asyncio.CancelledError:
                        continue
                if not worker.cancelled() and worker.exception() is None:
                    await undo(worker.result())
            raise

    def visible(self, access):
        return tuple(r.binding for r in self.routes.values() if self.allowed(access, r.alias, r.endpoint))

    async def reserve(self, path, access, route=None, tokens=0, hook=None):
        call = UnitCall(path, route.alias if route else "", "openai",
                        route.target.model if route else "", "tokens", Decimal(tokens))
        if self.window is not None:
            finish = await self.window(hook, access.client_id, call)
            if hook is None:
                await finish(UnitOutcome("complete", 200, Decimal(0)))
            return finish
        if hook is not None:
            return await hook(access.client_id, call)

    def prepare(self, data, expected=None, *, private_rows=False):
        return codec.prepare(data, self.models, expected=expected, limits=self.config.limits, strict=self.config.strict,
                             embedding_models=self.embeddings, bind_vectors=True, private_rows=private_rows)

    async def _upload(self, request, access, owner):
        limit = self.config.limits.file_max_bytes
        form = await uploads.parse(request, limit=limit + 65536, max_files=1, max_fields=1)
        try:
            file = form.get("file")
            if not isinstance(file, UploadFile) or form.get("purpose") != "batch":
                raise HTTPException(400)
            data = await file.read(limit + 1)
        finally:
            await form.close()
        wire, _, contract = await asyncio.to_thread(self.prepare, data, private_rows=True)
        route = self.routes[contract["model"]]
        if not self.allowed(access, route.alias, route.endpoint):
            raise HTTPException(403)
        size = len(await asyncio.to_thread(_public_input, wire, contract, limit))
        await self.reserve(FILES, access, route)
        if await self.owner(request, access) != owner:
            raise Unavailable
        target = route.target
        result = await batch_files.upload(wire, key=target.key, timeout=target.timeout)
        remote, created = jobs.file_metadata(result, len(wire), target.key)
        item = await asyncio.to_thread(self.store.add_file, owner, route.binding, remote, created,
                                       size, len(wire), contract)
        if await self.owner(request, access) != owner:
            raise Unavailable
        return JSONResponse(item.metadata, headers=_HEADERS)

    async def find(self, request, access, owner, handle):
        item = await asyncio.to_thread(self.store.file, owner, handle)
        route = self.routes.get(item.contract["model"])
        if (not route or item.route != route.binding or not self.allowed(access, route.alias, route.endpoint)
                or await self.owner(request, access) != owner):
            raise Unavailable
        return item, route

    async def read_input(self, item, route):
        target = route.target
        response = await batch_files.read(item.upstream, content=True, key=target.key, timeout=target.timeout,
                                          max_bytes=self.config.limits.file_max_bytes)
        if response.status_code != 200 or len(response.content) != item.wire_size:
            raise GatewayError(502, "Invalid batch file")
        return await asyncio.to_thread(self.prepare, response.content, item.contract)

    async def _file(self, request, access, owner, path):
        handle = request.path_params["file_id"]
        item, route = await self.find(request, access, owner, handle)
        await self.reserve(path, access, route)
        if (await self.find(request, access, owner, handle))[0] != item:
            raise Unavailable
        target = route.target
        if request.method == "DELETE":
            await self._claim_for_send(
                request, access, owner, partial(self.store.claim_delete, item),
                lambda _: asyncio.to_thread(self.store.undo_unsent_delete, item),
            )
            await batch_files.delete(item.upstream, key=target.key, timeout=target.timeout)
            await asyncio.to_thread(self.store.confirm_delete, item)
            if await self.owner(request, access) != owner:
                raise Unavailable
            return JSONResponse(dict(id=handle, object="file", deleted=True), headers=_HEADERS)
        if path == CONTENT:
            if item.contract.get("kind") in ("output", "error"):
                data = await jobs.read_output(item, route)
            else:
                wire, _, _ = await self.read_input(item, route)
                data = await asyncio.to_thread(_public_input, wire, item.contract, self.config.limits.file_max_bytes)
            if len(data) != item.size:
                raise GatewayError(502, "File size mismatch")
            result = Response(data, media_type="application/jsonl", headers=_HEADERS)
        else:
            meta = await batch_files.read(item.upstream, content=False, key=target.key, timeout=target.timeout)
            jobs.file_metadata(meta, item.wire_size, target.key, item=item, purpose=item.metadata["purpose"])
            result = JSONResponse(item.metadata, headers=_HEADERS)
        if (await self.find(request, access, owner, handle))[0] != item:
            raise Unavailable
        return result

    async def _submit(self, request, access, owner):
        if request.headers.get("content-type", "").partition(";")[0].strip().lower() != "application/json":
            raise HTTPException(400)
        body = jobs.submission(await request_limits.read_limited(request, 65536))
        item, route = await self.find(request, access, owner, body["input_file_id"])
        if item.contract.get("kind", "input") != "input" or body["endpoint"] != route.endpoint:
            raise HTTPException(400)
        # Legacy Files-only uploads retain read and delete access. They lack
        # per-upload row identity, so submission requires a fresh upload.
        if "client_ids" not in item.contract:
            raise Conflict
        await asyncio.to_thread(self.store.check_unused, item)
        _, summary, _ = await self.read_input(item, route)
        job = jobs.pending(item, route, summary, body.get("metadata"))
        group = self.config.budgets[access.client_id]
        abort = partial(self.store.abort, job=job)

        async def admit(client, call):
            if not await group.reserve_operation(job.hold, create=partial(self.store.create, job=job), abort=abort):
                raise Conflict

            async def interrupted(outcome):
                if outcome.state == "interrupted":
                    await group.settle_operation(job.hold, 0, finish=abort)

            return interrupted

        tokens = job.quote["prompt_tokens"] + sum(item.contract["caps"])
        finish = await self.reserve(jobs.COLLECTION, access, route, tokens, admit)
        try:
            # The TPM window charges the admission estimate. The long-lived
            # money hold is separate and uses terminal evidence for settlement.
            await finish(UnitOutcome("complete", 200, Decimal(tokens)))
            if await self.owner(request, access) != owner:
                raise Unavailable
        except BaseException:
            with anyio.CancelScope(shield=True):
                await group.settle_operation(job.hold, 0, finish=abort)
            raise
        async def refund(claimed):
            await group.settle_operation(claimed.hold, 0, finish=partial(self.store.abort_unsent, job=claimed))

        claimed = await self._claim_for_send(request, access, owner, partial(self.store.dispatch, job), refund)
        try:
            result = await jobs.exchange(self.store, claimed, route, create=True)
        except BaseException:
            logging.getLogger(__name__).error(
                "Batch submission without a usable answer. Budget hold %s stays pending", job.hold.attempt,
            )
            raise
        if await self.owner(request, access) != owner:
            raise Unavailable
        return JSONResponse(jobs.public(result), headers=_HEADERS)

    async def _job(self, request, access, owner, path):
        job = await asyncio.to_thread(self.store.job, owner, request.path_params["batch_id"])
        route = self.routes.get(job.quote["binding"]["model"])
        if not route or job.route != route.binding or not self.allowed(access, route.alias, route.endpoint):
            raise Unavailable
        await self.reserve(path, access, route)
        cancel = path == jobs.CANCEL
        if await self.owner(request, access) != owner:
            raise Unavailable
        if cancel:
            job = await self._claim_for_send(
                request, access, owner, partial(self.store.claim_cancel, job),
                partial(asyncio.to_thread, self.store.undo_unsent_cancel),
            )
        result = await jobs.exchange(self.store, job, route, cancel=cancel)
        if await self.owner(request, access) != owner:
            raise Unavailable
        return JSONResponse(jobs.public(result), headers=_HEADERS)

    async def dispatch(self, request, access):
        path = request.scope["route"].path
        listing = path in (FILES, jobs.COLLECTION) and request.method == "GET"
        try:
            validate_headers(request, create=request.method != "GET", listing=listing)
        except ValueError:
            return _error(400)
        if access.client_id not in self.config.budgets:
            return _error(403)
        owner = await self.owner(request, access)
        if path == FILES and not listing:
            return await self._upload(request, access, owner)
        if path == jobs.COLLECTION and not listing:
            return await self._submit(request, access, owner)
        if await request_limits.read_limited(request, 65536):
            return _error(400)
        if listing:
            page = _page(request, files=path == FILES)
            await self.reserve(path, access)
            fetch = self.store.files if path == FILES else self.store.jobs
            entries, more = await asyncio.to_thread(fetch, owner, self.visible(access), **page)
            if await self.owner(request, access) != owner:
                raise Unavailable
            return _list_response([item.metadata if path == FILES else jobs.public(item) for item in entries], more)
        if path in jobs.ROUTES:
            return await self._job(request, access, owner, path)
        return await self._file(request, access, owner, path)

    def install(self, app, authenticate, acquire_slots):
        app.state.managed_batches = self

        async def serve(request: Request):
            access = await authenticate(request)
            release = None
            try:
                release = await acquire_slots(access)
                async with self.slots:
                    return await self.dispatch(request, access)
            except Unavailable:
                return _error(404)
            except BudgetExceeded:
                return _error(429)
            except Conflict:
                return _error(409)
            except request_limits.BodyTooLarge:
                return _error(413)
            except HTTPException as error:
                return _error(error.status_code)
            except GatewayError as error:
                if error.upstream:
                    return _error(404 if error.status_code == 404 else 502)
                return _error(error.status_code or 503, error.retry_after if error.status_code == 429 else None)
            except Exception:
                return _error(503)
            finally:
                if release is not None:
                    await release()

        for path, methods in ROUTES.items():
            for method in methods:
                app.add_api_route(path, serve, methods=[method])
