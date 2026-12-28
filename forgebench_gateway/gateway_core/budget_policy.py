"""Recurring standalone spend policy built on the local pricing and budget hooks."""

import os
import re
import sqlite3
import stat
from collections.abc import Iterator, Mapping
from decimal import Decimal
from pathlib import Path
from tempfile import NamedTemporaryFile
from time import time
from uuid import uuid4

from . import budget_evidence
from .budget import BudgetSnapshot, Hold, _amount, scoped_budget_admit
from .calendar_budgets import CalendarBudgets
from .embeddings_pricing import scoped_embeddings_budget_admit
from .errors import ConfigurationError, GatewayError
from .media_sizing import MAX_SPEECH_CHARACTERS
from .sqlite_budget import SQLiteBudgetGroup, prepare_ledger
from .rate_limit import keep_estimate
from .text_pricing import NO_PRICE, TextRates, scoped_text_budget_admit

_CLIENT_NAMESPACE = "standalone-policy-client"


def _private_file(path: Path) -> os.stat_result:
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise ConfigurationError("Expected a private budget database")
    return info


def _read_identity(marker: Path) -> str:
    if _private_file(marker).st_size != 32:
        raise ConfigurationError("Invalid budget ledger identity")
    value = marker.read_bytes()
    if not re.fullmatch(b"[0-9a-f]{32}", value):
        raise ConfigurationError("Invalid budget ledger identity")
    return value.decode("ascii")


def _create_ledger(path: Path) -> None:
    with NamedTemporaryFile(dir=path.parent, delete=False) as temporary:
        pass
    try:
        prepare_ledger(Path(temporary.name), new=True)
        os.link(temporary.name, path)
    finally:
        os.unlink(temporary.name)


def provision_budget_db(path: Path) -> str:
    """Create a fresh ledger offline. Leave all existing state untouched."""
    for suffix in ("", ".ledger-id", "-journal", "-wal", "-shm"):
        try:
            path.with_name(path.name + suffix).lstat()
        except FileNotFoundError:
            continue
        raise FileExistsError("Budget state already exists")
    _create_ledger(path)  # Exclusive link, including across competing provisioners.
    return prepare_budget_db(path)


def prepare_budget_db(path: Path, *, expected_id: str | None = None) -> str:
    """Publish a complete private ledger once, including across worker startup.

    Keep a separate identity so a missing database on restart cannot be
    mistaken for first use. A running worker verifies its original ID inside
    each database transaction. With a policy pin, require both files to
    match the pin and skip all creation and migration.
    """
    marker = path.with_name(path.name + ".ledger-id")
    try:
        expected = _read_identity(marker)
    except FileNotFoundError:
        if expected_id is not None:
            raise ConfigurationError("Missing budget ledger identity") from None
        expected = None
    if expected_id is not None and expected_id != expected:
        raise ConfigurationError("Budget ledger identity changed")
    try:
        _private_file(path)
    except FileNotFoundError:
        if expected is not None:
            raise ConfigurationError("Missing budget ledger") from None
        try:
            _create_ledger(path)
        except FileExistsError:
            pass
        _private_file(path)
    ledger_id = prepare_ledger(path, expected=expected)
    if expected is None:
        with NamedTemporaryFile(dir=path.parent, delete=False) as temporary:
            temporary.write(ledger_id.encode("ascii"))
            temporary.flush()
            os.fsync(temporary.fileno())
        try:
            os.link(temporary.name, marker)
        except FileExistsError:
            pass
        finally:
            os.unlink(temporary.name)
        if _read_identity(marker) != ledger_id:
            raise ConfigurationError("Budget ledger identity changed")
    return ledger_id


def _calendars(path: Path, limits: Mapping[str, Mapping[str, int]], namespace: str):
    return {
        bound: CalendarBudgets(
            path,
            {name: caps[bound] for name, caps in limits.items() if bound in caps},
            period=period,
            namespace=namespace,
        )
        for bound, period in (("daily", "day"), ("monthly", "month"))
    }


def self_usage_reader(path: Path, limits: Mapping[str, Mapping[str, int]], *, ledger_id: str):
    """Build a reader for explicitly visible personal budgets only."""
    calendars = _calendars(path, limits, _CLIENT_NAMESPACE)
    periods = {client: tuple(caps) for client, caps in limits.items()}

    async def read(client: str) -> dict[str, BudgetSnapshot] | None:
        bounds = periods.get(client)
        if not bounds:
            return None
        timestamp = time()
        stores = [calendars[bound].at(client, timestamp) for bound in bounds]
        snapshots = await SQLiteBudgetGroup(stores, ledger_id=ledger_id).snapshots()
        return dict(zip(bounds, snapshots, strict=True))

    return read


class _ClientBudgets(Mapping[str, SQLiteBudgetGroup]):
    def __init__(self, path, client_limits, team_limits, membership, ledger_id=None):
        self._ledger_id = ledger_id
        self._client = _calendars(path, client_limits, _CLIENT_NAMESPACE)
        self._team = _calendars(path, team_limits, "standalone-policy-team")
        self._membership = dict(membership)
        self._clients = self._membership.keys() if team_limits else frozenset(client_limits)

    def __iter__(self) -> Iterator[str]:
        return iter(self._clients)

    def __len__(self) -> int:
        return len(self._clients)

    def __getitem__(self, client: str) -> SQLiteBudgetGroup:
        if client not in self._clients:
            raise KeyError(client)
        team = self._membership.get(client)
        timestamp = time()
        stores = []
        for scope, calendars in ((client, self._client), (team, self._team)):
            if scope is None:
                continue
            for calendar in calendars.values():
                try:
                    stores.append(calendar.at(scope, timestamp))
                except KeyError:
                    continue  # Only explicitly configured caps apply.
        if not stores:
            raise KeyError(client)
        return SQLiteBudgetGroup(stores, evidence=budget_evidence.current(), ledger_id=self._ledger_id)


def _attempt_id(call) -> str:
    attempt = uuid4().hex
    budget_evidence.bind(attempt, call)
    return attempt


def budget_hooks(
    path: Path,
    client_limits: Mapping[str, Mapping[str, int]],
    team_limits: Mapping[str, Mapping[str, int]],
    membership: Mapping[str, str],
    text_prices: Mapping[tuple[str, str], TextRates],
    embedding_prices: Mapping[tuple[str, str], int],
    *,
    ledger_id: str | None = None,
    speech_prices: Mapping[tuple[str, str], int] | None = None,
    strict_embeddings: frozenset[tuple[str, str]] = frozenset(),
):
    stores = _ClientBudgets(path, client_limits, team_limits, membership, ledger_id)
    return priced_hooks(
        stores, text_prices, embedding_prices, _attempt_id, speech_prices=speech_prices,
        strict_embeddings=strict_embeddings,
    )


def _speech_admission(stores, rates, attempt_id):
    """Charge an explicitly selected fixed tariff for the exact submitted text."""
    prices = dict(rates or {})
    for rate in prices.values():
        _amount(rate)

    def quote(call):
        rate = prices.get((call.provider, call.upstream_model))
        length = call.estimated_quantity
        if (
            rate is None or call.provider not in ("openai", "elevenlabs")
            or call.unit != "characters" or call.n_documents is not None
            or not isinstance(length, Decimal) or not length.is_finite()
            or not 0 < length <= MAX_SPEECH_CHARACTERS or length != length.to_integral_value()
        ):
            raise GatewayError(400, NO_PRICE)
        return Hold(attempt_id(call), int(length) * rate)

    def measure(call, outcome):
        if outcome.unsent or outcome.turned_away:
            return 0
        actual = outcome.actual_quantity
        if (
            outcome.state != "complete" or type(outcome.status) is not int
            or not 200 <= outcome.status < 300 or outcome.usage_unverified
            or not isinstance(actual, Decimal) or not actual.is_finite()
            or actual != call.estimated_quantity
        ):
            return None
        return int(actual) * prices[call.provider, call.upstream_model]

    return scoped_budget_admit(stores, quote, measure)


def priced_hooks(
    stores, text_prices, embedding_prices, attempt_id, *, speech_prices=None, strict_embeddings=frozenset(),
):
    """Use identical model rates, refusals and measured costs for both policy stores."""
    admit_text = scoped_text_budget_admit(stores, text_prices, attempt_id)
    admit_speech = _speech_admission(stores, speech_prices, attempt_id)
    embeddings = dict(embedding_prices)

    async def text(client, call):
        try:
            return await admit_text(client, call)
        except (OSError, sqlite3.Error, ValueError, KeyError):
            raise GatewayError(503, "Gateway budget unavailable") from None

    async def units(client, call):
        if call.path == "/v1/moderations" and call.provider == "openai":
            return keep_estimate  # OpenAI's moderation guide: "The moderation endpoint is free to use".
        try:
            if call.path == "/v1/audio/speech":
                return await admit_speech(client, call)
            price = embeddings.get((call.provider, call.upstream_model))
            prices = {} if price is None else {(client, call.provider, call.upstream_model): price}
            # Use one client's exact price without copying the model catalog per client.
            strict = (call.provider, call.upstream_model) in strict_embeddings
            return await scoped_embeddings_budget_admit(stores, prices, attempt_id, strict=strict)(client, call)
        except (OSError, sqlite3.Error, ValueError, KeyError):
            raise GatewayError(503, "Gateway budget unavailable") from None

    return text, units
