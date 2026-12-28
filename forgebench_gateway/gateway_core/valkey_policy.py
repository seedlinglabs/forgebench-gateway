"""Shared standalone policy stores. Serving processes never provision budget months."""

import argparse
import asyncio
import os
import re
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import datetime, timezone
from functools import partial
from urllib.parse import urlsplit
from uuid import uuid4

from . import budget_evidence
from .budget_policy import priced_hooks
from .errors import GatewayError
from .valkey_budget import ValkeyCalendarBudget, provision_month, seal_month
from .valkey_idempotency import ValkeyIdempotencyStore
from .valkey_rate_limit import ValkeyMinutes
from .valkey_slots import ValkeySlots


def validate_namespace(value: object, field: str = "valkey_budget_namespace") -> str:
    if not isinstance(value, str) or not re.fullmatch(r"[a-zA-Z0-9_-][a-zA-Z0-9_:.-]{0,127}", value):
        raise ValueError(f"Invalid {field}")
    return value


def primary(*, budget_only: bool = True, environ: Mapping[str, str] | None = None):
    """Create a lazy, app-owned pool. Keep credentials out of the policy and errors."""
    try:
        from redis.asyncio import BlockingConnectionPool, Redis
    except ImportError:
        raise ValueError("Install requirements-valkey.txt for shared Valkey stores") from None

    if environ is None:
        environ = os.environ
    field = "FORGEBENCH_GATEWAY_VALKEY_URL"
    if "FORGEBENCH_GATEWAY_BUDGET_URL" in environ:
        if not budget_only or field in environ:
            raise ValueError("Set only FORGEBENCH_GATEWAY_VALKEY_URL for shared stores")
        field = "FORGEBENCH_GATEWAY_BUDGET_URL"
    url = environ.get(field, "")
    try:
        parsed = urlsplit(url)
        unix = parsed.scheme == "unix" and not parsed.netloc and parsed.path.startswith("/")
        tcp = (parsed.scheme in ("redis", "rediss") and parsed.hostname
               and parsed.port != 0 and re.fullmatch(r"/?[0-9]*", parsed.path))
        if (not (unix or tcp) or parsed.query or parsed.fragment
                or any(ch.isspace() or ord(ch) < 32 for ch in url)):
            raise ValueError
        # redis-py 5 checks the certificate's issuer but not its host name unless asked.
        tls = {"ssl_check_hostname": True} if parsed.scheme == "rediss" else {}
        # Wait for a slot before sending. Retrying a command after a timeout could duplicate a write.
        pool = BlockingConnectionPool.from_url(
            url, max_connections=128, timeout=2, socket_connect_timeout=2, socket_timeout=2, **tls,
        )
        return Redis.from_pool(pool)
    except (ValueError, TypeError, OverflowError):
        raise ValueError(f"Invalid {field}") from None


def shared_stores(data: dict, *, environ: Mapping[str, str] | None = None) -> dict:
    """Bind the requested stores to one pool with independent key spaces."""
    minutes = data.get("valkey_limits_namespace")
    replay = data.get("valkey_idempotency_namespace")
    concurrency = data.get("valkey_concurrency_namespace")
    if "valkey_concurrency_namespace" in data:
        validate_namespace(concurrency, "valkey_concurrency_namespace")
    if "valkey_limits_namespace" in data:
        validate_namespace(minutes, "valkey_limits_namespace")
        if "client_limits_db" in data:
            raise ValueError("Choose one minute limit store")
    options = {}
    if "valkey_idempotency_namespace" in data:
        validate_namespace(replay, "valkey_idempotency_namespace")
        if "idempotency_db" in data:
            raise ValueError("Choose one idempotency store")
    for key, bound in (("max_entries", 2**32), ("max_replay_bytes", 2**53)):
        field = f"valkey_idempotency_{key}"
        if field in data:
            value = data[field]
            if replay is None or type(value) is not int or not 0 < value < bound:
                raise ValueError(f"Invalid {field} for shared idempotency")
            options[key] = value
    pool = primary(budget_only=minutes is None and replay is None and concurrency is None, environ=environ)
    if data.get("valkey_pipeline", False):
        try:
            from .valkey_pipeline import PipelinedScripts
        except ImportError:
            raise ValueError("Install requirements-valkey.txt for valkey_pipeline") from None

        pool = PipelinedScripts(pool)
    kwargs = {"_owned_valkey_client": pool}
    if concurrency is not None:
        kwargs["concurrency_store"] = ValkeySlots(pool, concurrency)
    if minutes is not None:
        kwargs["client_limits_store_factory"] = partial(ValkeyMinutes, pool, minutes)
    if replay is not None:
        kwargs["idempotency_store"] = ValkeyIdempotencyStore(pool, replay, **options)
    return kwargs


def _attempt_id(call) -> str:
    attempt = ValkeyCalendarBudget.attempt_id(uuid4().hex)
    budget_evidence.bind(attempt, call)
    return attempt


@dataclass(frozen=True, slots=True)
class _Attempt:
    # The shared calendar outlives the request. Only this reservation's finish
    # hook may retain its capture through streaming and out-of-task cleanup.
    store: ValkeyCalendarBudget
    evidence: budget_evidence.Capture
    stream_request_ids: bool = False

    @property
    def exact(self):
        """The ledger itself, without allowances."""
        return getattr(self.store, "exact", self.store)

    async def reserve(self, hold):
        fresh = await self.store.reserve(hold)
        if fresh and self.stream_request_ids and self.evidence.attempt == hold.attempt and self.evidence.provider:
            self.evidence.stream_checkpoint = partial(self.store.record_request, hold)
        return fresh

    async def settle(self, hold, actual):
        if actual is None and (match := self.evidence.match(hold.attempt)):
            if not self.evidence.checkpointed:
                await self.store.record_request(hold, *match)
            return
        await self.store.settle(hold, actual)


class _ClientBudgets(Mapping):
    def __init__(self, stores, *, stream_request_ids=False):
        self._stores = stores
        self._stream_request_ids = stream_request_ids

    def __iter__(self):
        return iter(self._stores)

    def __len__(self):
        return len(self._stores)

    def __getitem__(self, client):
        store = self._stores[client]
        evidence = budget_evidence.current()
        return _Attempt(store, evidence, self._stream_request_ids) if evidence else store


def configure(
    connection, namespace, clients, teams, membership, text_prices, embedding_prices, visible, *, speech_prices=None,
    stream_request_ids=False, allowances=False, strict_embeddings=frozenset(),
):
    """Use a single atomic reserve across applicable client and team scopes."""
    stores = {}
    readers = {}
    for client in membership if teams else clients:
        scopes = {"client:" + client: clients.get(client, {})}
        if teams:
            team = membership[client]
            scopes["team:" + team] = teams[team]
        limits = {
            period: {name: caps[period] for name, caps in scopes.items() if period in caps}
            for period in ("daily", "monthly")
        }
        stores[client] = ValkeyCalendarBudget(connection, namespace, **limits)
        if client in visible:
            # Never send a team scope to the personal balance reader.
            personal = {period: {"client:" + client: value} for period, value in clients[client].items()}
            readers[client] = (
                ValkeyCalendarBudget(connection, namespace, daily=personal.get("daily", {}),
                                     monthly=personal.get("monthly", {})),
                tuple(period for period in ("daily", "monthly") if period in personal),
            )

    async def read(client):
        if client not in readers:
            return None
        store, periods = readers[client]
        snapshots = await store.for_day(datetime.now(timezone.utc).date()).snapshots()
        return dict(zip(periods, snapshots, strict=True))

    admit, units = priced_hooks(
        _ClientBudgets(stores, stream_request_ids=stream_request_ids),
        text_prices, embedding_prices, _attempt_id, speech_prices=speech_prices, strict_embeddings=strict_embeddings,
    )
    kwargs = dict(client_admit=admit, client_unit_admit=units)
    if allowances:
        kwargs.update(_buffered_allowances(
            connection, stores, kwargs, text_prices, embedding_prices, strict_embeddings,
        ))
    if readers:
        kwargs["self_usage"] = read
    return kwargs


def _buffered_allowances(connection, stores, exact, text_prices, embedding_prices, strict_embeddings):
    """Admit buffered text and embeddings from in-memory allowances."""
    from .valkey_allowance import AllowanceBudget, OwnedClient

    local = {client: AllowanceBudget(store) for client, store in stores.items()}
    text, units = priced_hooks(
        _ClientBudgets(local), text_prices, embedding_prices, _attempt_id, strict_embeddings=strict_embeddings,
    )
    exact_text, exact_units = exact["client_admit"], exact["client_unit_admit"]

    async def admit(client, call):
        return await (exact_text if call.stream else text)(client, call)

    async def unit_admit(client, call):
        return await (units if call.path == "/v1/embeddings" else exact_units)(client, call)

    return dict(
        client_admit=admit, client_unit_admit=unit_admit,
        _owned_valkey_client=OwnedClient(connection, local.values()),
    )


async def _manage(operation, namespace, month):
    validate_namespace(namespace)
    async with primary() as connection:
        action = provision_month if operation == "provision" else seal_month
        return await action(connection, namespace, month)


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(
        prog=f"python -m {__spec__.name}", description="Manage a shared UTC spend month offline.", allow_abbrev=False,
    )
    parser.add_argument("operation", choices=("provision", "seal"))
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--month", required=True, metavar="YYYY-MM")
    args = parser.parse_args(argv)
    try:
        key = asyncio.run(_manage(args.operation, args.namespace, args.month))
    except FileExistsError:
        print("Budget month already exists. Leave its state intact.", file=sys.stderr)
        return 1
    except (ValueError, GatewayError, RuntimeError, OSError):
        print("Cannot manage budget month. Check the primary, namespace, dates and pending holds.", file=sys.stderr)
        return 1
    print(key)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
