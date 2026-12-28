"""Load a versioned standalone operator policy as ``create_app`` kwargs.

An operator file requires ``version`` and ``key_db``. Embedded gateways can
supply a client key registry in place of ``key_db``. In this example, one
dollar equals 100 million units. Replace the sample rates with your prices
and ``budget_ledger_id`` with the ID printed by ``provision_budget``::

    {
      "version": 1,
      "key_db": "/srv/gateway/keys.db",
      "client_teams": {"client-a": "team-a"},
      "team_models": {"team-a": ["chat", "embed"]},
      "team_operations": {
        "team-a": ["/v1/models", "/v1/chat/completions", "/v1/embeddings"]
      },
      "client_limits": {"client-a": {"rpm": 10, "tpm": 5000}},
      "client_model_limits": {"client-a": {"chat": {"rpm": 4}}},
      "team_limits": {"team-a": {"rpm": 30}},
      "team_model_limits": {"team-a": {"chat": {"rpm": 12}}},
      "client_concurrency": {"client-a": 2},
      "team_concurrency": {"team-a": 4},
      "client_limits_db": "/srv/gateway/minutes.db",
      "client_concurrency_dir": "/srv/gateway/slots",
      "idempotency_db": "/srv/gateway/replay.db",
      "budget_db": "/srv/gateway/spend.db",
      "budget_ledger_id": "REPLACE_WITH_LEDGER_ID",
      "client_budgets": {"client-a": {"daily": 500000000, "monthly": 5000000000}},
      "team_budgets": {"team-a": {"monthly": 10000000000}},
      "model_prices": {
        "openai": {
          "gpt-4o-mini": {"text": {"input_per_token": 15, "output_per_token": 60}},
          "text-embedding-3-small": {"embeddings_input_per_token": 2}
        }
      }
    }

Use absolute paths and existing private state directories. Provision the key
database separately and keep credentials out of the policy. Use a separate
file for each database. Give each minute limit at least one of ``rpm`` or
``tpm``. Empty grant lists deny all grants of that type. The app checks model
aliases and operation paths against its configured routes at startup.

Set ``"self_key_info": true`` to enable GET /v1/key/info for client keys.
Include /v1/key/info in any restricted key and team operation lists. Send
the caller's usual credential without query parameters or a request body.
The response contains effective operation grants and public model aliases
visible through /v1/models. The unversioned /key/info path also requires
FORGEBENCH_GATEWAY_UNVERSIONED_ROUTES=1.

Budgets recur at UTC day and month boundaries. Specify caps and flat
per-token prices as nonnegative integers in the same monetary unit. Prices
are keyed by the configured provider and upstream model. Every inference
attempt requires an applicable budget and an exact price. A client can have
its own budgets alongside the budgets of its trusted team. All applicable
caps share spend across text and embeddings. Use these prices for inference
billed solely at the configured input and output token rates. Usage that
cannot be verified leaves a hold for offline reconciliation. Reservation and
settlement each commit across all applicable scopes together. After a crash,
stop all writers and back up the ledger. For ordinary SQLite policy holds,
use ``reconcile_policy`` to settle each attempt once across all its budgets.
Use zero only for confirmed non-spend. Share the private budget file across
local workers and keep it in place.

Set ``"response_cost_header": true`` and ``cost_estimate_units_per_usd`` (a
power of ten from 1 through 10^18) to return settled USD spend in
``x-litellm-response-cost`` on buffered Chat, Anthropic Messages, stateless
OpenAI, Azure and customer-operated Responses, and token embeddings.
For customer-operated Responses, configure flat text prices under
``openai_compatible_responses`` and the upstream model. This discloses
per-call costs to authorized callers. Verified local cache hits cost zero. For
Messages, the gateway adds cache reads and writes to the input count.
For Responses, input already includes cached tokens. Streams, stored
responses, idempotent replays, failed or incomplete calls and ambiguous
or unverified charges omit the header.
With text prices, the USD scale also enables the Chat cost estimate route.
Model info and model group info then show the same per-token rates to clients
that can request an estimate for that alias.

For opt-in personal spend reports add ``"self_usage_clients": ["client-a"]``
to a policy with client budgets. Each listed ID needs a personal cap and,
when using teams, membership. Omit the list or use [] to disable the route.
Include /v1/usage/self in any restricted key and team operation lists (use
``--operation /v1/usage/self`` alongside existing key grants). Restart all
workers with the same policy. Send GET /v1/usage/self with the usual bearer
token or x-api-key and no query parameters. A daily cap might return

    {"budgets": {"daily": {"cap": 100, "committed": 20, "pending": 15, "remaining": 65}}}

Only configured personal daily/monthly caps for current UTC periods appear.
Amounts use the policy's integer unit. Remaining deducts pending holds and
may be negative after settlement. Keys for the same client share spend.
Team balances are private and team limits can still prevent admission.
"""

import json
import logging
import os
import re
import sqlite3
import stat
from collections.abc import Mapping
from decimal import Decimal
from pathlib import Path
from typing import NamedTuple

from .chat_cache import ChatCache
from .client_keys import ClientKeys
from .deployment_pool import validate_routing_tag
from .embedding_cache import EmbeddingCache
from .cost_estimate import QuoteRates
from .errors import ConfigurationError
from .rate_limit import MinuteLimiter
from .sqlite_client_keys import SQLiteClientKeys
from .sqlite_idempotency import SQLiteIdempotencyStore
from .strict_holds import longest_reply
from .text_pricing import TextRates

_REQUIRED = {"version"}
_DATABASES = ("key_db", "client_limits_db", "idempotency_db", "budget_db")
_GRANTS = ("team_models", "team_operations")
_MINUTES = ("client_limits", "team_limits")
_CONCURRENCY = ("client_concurrency", "team_concurrency")
_BUDGETS = ("client_budgets", "team_budgets")
_TEAM_SETTINGS = {*_GRANTS, "team_deployment_tags", "team_limits", "team_concurrency"}
_VALKEY = {
    "valkey_concurrency_namespace",
    "valkey_budget_namespace", "valkey_limits_namespace", "valkey_idempotency_namespace",
    "valkey_idempotency_max_entries", "valkey_idempotency_max_replay_bytes",
}
_FIELDS = _REQUIRED | {
    "key_source",
    *_DATABASES, *_GRANTS, *_MINUTES, *_CONCURRENCY, "client_teams", "client_concurrency_dir",
    *_BUDGETS, "model_prices", "self_key_info", "self_usage_clients", "budget_ledger_id",
    "stored_responses", "managed_batches", "cost_estimate_units_per_usd", "response_cost_header",
    *_VALKEY, "valkey_stream_request_ids", "valkey_budget_allowances", "valkey_pipeline",
    "client_model_limits", "team_model_limits", "embedding_cache",
    "chat_cache", "team_deployment_tags", "tool_allowlists", "messages_via_chat",
    "checked_chat_streams", "checked_messages",
}


def _unique_object(pairs: list[tuple[str, object]]) -> dict:
    result = {}
    for name, value in pairs:
        if name in result:
            raise ValueError("Duplicate policy JSON key")
        result[name] = value
    return result


def _reject_constant(_: str) -> None:
    raise ValueError("Expected standard policy JSON")


def _read_policy(path: Path) -> dict:
    try:
        if stat.S_ISREG(path.stat().st_mode):
            contents = path.read_text(encoding="utf-8")
        else:
            raise ConfigurationError("Expected a regular policy file")
    except (OSError, UnicodeError):
        raise ConfigurationError("Unable to read policy file") from None
    try:
        data = json.loads(contents, object_pairs_hook=_unique_object, parse_constant=_reject_constant)
    except (ValueError, RecursionError):
        raise ConfigurationError("Invalid policy JSON") from None
    if not isinstance(data, dict) or not _REQUIRED <= data.keys() <= _FIELDS:
        raise ConfigurationError("Invalid policy fields")
    if "key_source" in data:
        if data["key_source"] != "external" or "key_db" in data:
            raise ConfigurationError("Configure either key_db or key_source set to external")
        if "stored_responses" in data or "managed_batches" in data:
            raise ConfigurationError("Stored responses and managed batches require key_db")
    elif "key_db" not in data:
        raise ConfigurationError("Invalid policy fields")
    if type(data["version"]) is not int or data["version"] != 1:
        raise ConfigurationError("Unsupported policy version")
    return data


def _absolute_path(value: object, field: str) -> Path:
    if isinstance(value, (str, Path)) and _is_text(str(value)):
        path = Path(value)
        if path.is_absolute():
            return path
    raise ConfigurationError(f"Expected an absolute path for {field}")


def _private_directory(path: Path) -> None:
    info = path.stat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.geteuid() or info.st_mode & 0o077:
        raise ConfigurationError("Expected a private policy state directory")


def _check_databases(paths: dict[str, Path], policy_path: Path) -> None:
    policy_info = policy_path.stat()
    used_paths = {policy_path.resolve()}
    used_files = {(policy_info.st_dev, policy_info.st_ino)}
    if "budget_db" in paths:
        budget = paths["budget_db"].resolve()
        other_paths = [policy_path, *(path for name, path in paths.items() if name != "budget_db")]
        marker = budget.with_name(budget.name + ".ledger-id")
        for path in other_paths:
            other = path.resolve()
            if other == marker or any(
                str(budget) == str(other) + suffix or str(other) == str(budget) + suffix
                or str(marker) == str(other) + suffix
                for suffix in ("-journal", "-shm", "-wal")
            ):
                raise ConfigurationError("Policy databases require separate files")
    for field, path in paths.items():
        _private_directory(path.parent)
        resolved = path.resolve()
        if resolved in used_paths:
            raise ConfigurationError("Policy databases require separate files")
        used_paths.add(resolved)
        try:
            info = path.lstat()
        except FileNotFoundError:
            if field == "key_db":
                raise ConfigurationError("Policy key database must already exist") from None
            continue
        if not stat.S_ISREG(info.st_mode):
            raise ConfigurationError(f"Expected a regular file for {field}")
        identity = (info.st_dev, info.st_ino)
        if identity in used_files:
            raise ConfigurationError("Policy databases require separate files")
        used_files.add(identity)
        if info.st_uid != os.geteuid() or info.st_mode & 0o077:
            if field == "idempotency_db":
                raise ConfigurationError("Expected a private idempotency database")
            if field == "budget_db":
                raise ConfigurationError("Expected a private budget database")


def _is_text(value: object) -> bool:
    if not isinstance(value, str) or not value or "\0" in value:
        return False
    try:
        value.encode("utf-8")
    except UnicodeError:
        return False
    return True


def _is_identifier(value: object) -> bool:
    return isinstance(value, str) and bool(value.strip()) and _is_text(value)


def _mapping(data: dict, field: str) -> dict:
    value = data[field]
    if not isinstance(value, dict) or not all(map(_is_identifier, value)):
        raise ConfigurationError(f"Expected an object with nonempty identifiers for {field}")
    return value


def deployment_tag_grants(configured: object, teams: set[str]) -> dict[str, dict[str, str]]:
    """Snapshot exact grants. The app validates aliases and tags against its routes."""
    if not teams or not isinstance(configured, Mapping) or configured.keys() != teams:
        raise ConfigurationError("Expected team_deployment_tags for exactly the teams in client_teams")
    grants = {}
    for team, aliases in configured.items():
        if not _is_identifier(team) or "*" in team or not isinstance(aliases, Mapping):
            raise ConfigurationError("Expected a team mapped to an alias object in team_deployment_tags")
        if any(not _is_identifier(alias) or "*" in alias for alias in aliases):
            raise ConfigurationError("Expected exact aliases in team_deployment_tags")
        grants[team] = {alias: validate_routing_tag(tag) for alias, tag in aliases.items()}
    return grants


def _positive_integer(value: object) -> bool:
    return type(value) is int and value > 0


def _minute_limit(bounds: object, field: str) -> MinuteLimiter:
    if (
        not isinstance(bounds, dict) or not bounds or not bounds.keys() <= {"rpm", "tpm"}
        or not all(map(_positive_integer, bounds.values()))
    ):
        raise ConfigurationError(f"Expected positive integer rpm or tpm in {field}")
    return MinuteLimiter(**bounds)


def _nonnegative_integer(value: object) -> bool:
    return type(value) is int and value >= 0


def _budget_limits(data: dict, field: str) -> dict[str, dict[str, int]]:
    limits = _mapping(data, field)
    if not limits or any(
        not isinstance(bounds, dict)
        or not bounds
        or not bounds.keys() <= {"daily", "monthly"}
        or not all(map(_nonnegative_integer, bounds.values()))
        for bounds in limits.values()
    ):
        raise ConfigurationError(f"Expected nonnegative integer daily or monthly caps in {field}")
    return limits


logger = logging.getLogger(__name__)


_TEXT_OPTIONS = {"reserve_max_output", "max_output_tokens", "web_search_per_call", "max_web_searches"}


def _listed_search_price(provider: str, units_per_usd: object) -> int | None:
    """OpenAI and Anthropic both list $10 for 1,000 searches. Budgets have no currency without this field."""
    if provider not in ("openai", "anthropic") or type(units_per_usd) is not int or units_per_usd <= 0:
        return None
    return -(-units_per_usd // 100)


class _UnitPrices(NamedTuple):
    embeddings: dict[tuple[str, str], int]
    speech: dict[tuple[str, str], int]
    strict_embeddings: frozenset[tuple[str, str]]
    listed_searches: frozenset[tuple[str, str]] = frozenset()


def _model_prices(data: dict) -> tuple[dict[tuple[str, str], TextRates], _UnitPrices]:
    text, embeddings, speech, strict, listed = {}, {}, {}, set(), set()
    prices = _mapping(data, "model_prices")
    if not prices:
        raise ConfigurationError("Expected at least one model price")
    for provider, models in prices.items():
        if not isinstance(models, dict) or not models or not all(map(_is_identifier, models)):
            raise ConfigurationError("Expected upstream model identifiers in model_prices")
        for model, prices_by_type in models.items():
            if (
                not isinstance(prices_by_type, dict) or not prices_by_type
                or not prices_by_type.keys() <= {
                    "text", "embeddings_input_per_token", "speech_per_character", "reserve_max_output",
                }
                or prices_by_type.keys() == {"reserve_max_output"}
            ):
                raise ConfigurationError("Expected text, embeddings or speech prices in model_prices")
            # Next to the prices it applies to all of them. In a text price it applies to that one.
            strict_model = prices_by_type.get("reserve_max_output", True)
            if type(strict_model) is not bool:
                raise ConfigurationError("Expected a boolean for reserve_max_output")
            if "text" in prices_by_type:
                rate = prices_by_type["text"]
                if (
                    not isinstance(rate, dict)
                    or rate.keys() - _TEXT_OPTIONS != {"input_per_token", "output_per_token"}
                ):
                    raise ConfigurationError(
                        "Expected input_per_token, output_per_token and optional reserve_max_output, max_output_tokens, "
                        "web_search_per_call or max_web_searches"
                    )
                if not all(_nonnegative_integer(rate[key]) for key in ("input_per_token", "output_per_token")):
                    raise ConfigurationError("Use nonnegative whole units per token in the ledger's pricing unit.")
                rate = {"reserve_max_output": strict_model, "max_output_tokens": None, **rate}
                if rate["max_output_tokens"] is None:
                    rate["max_output_tokens"] = longest_reply(provider, model)
                if rate.get("web_search_per_call") is None:
                    price = _listed_search_price(provider, data.get("cost_estimate_units_per_usd"))
                    rate["web_search_per_call"] = price
                    if price is not None:
                        listed.add((provider, model))
                elif not _nonnegative_integer(rate["web_search_per_call"]):
                    raise ConfigurationError("Expected a nonnegative integer for web_search_per_call")
                text[provider, model] = TextRates(**rate)
            if "embeddings_input_per_token" in prices_by_type:
                rate = prices_by_type["embeddings_input_per_token"]
                if not _nonnegative_integer(rate):
                    raise ConfigurationError("Expected a nonnegative integer embeddings price")
                embeddings[provider, model] = rate
                if strict_model:
                    strict.add((provider, model))
            if "speech_per_character" in prices_by_type:
                rate = prices_by_type["speech_per_character"]
                if provider not in ("openai", "elevenlabs") or not _nonnegative_integer(rate):
                    raise ConfigurationError("Expected a nonnegative integer speech price for OpenAI or ElevenLabs")
                speech[provider, model] = rate
    return text, _UnitPrices(embeddings, speech, frozenset(strict), frozenset(listed))


def _describe_holds(text: Mapping[tuple[str, str], TextRates], units: _UnitPrices) -> str:
    """One line for the operator: how much each model holds before a call."""
    listed = units.listed_searches
    named = {"strict": [], "strict, needs a limit in the request": [], "relaxed": []}
    for key, rate in text.items():
        mode = "relaxed"
        if rate.reserve_max_output:
            mode = "strict" if rate.max_output_tokens else "strict, needs a limit in the request"
        named[mode].append("/".join(key))
    for key in units.embeddings.keys() - text.keys():
        named["strict" if key in units.strict_embeddings else "relaxed"].append("/".join(key))
    named["strict"] += ["/".join(key) for key in units.speech.keys() - text.keys() - units.embeddings.keys()]
    for key, rate in text.items():
        price = rate.web_search_per_call
        mode = "web search refused, no price"
        if price is not None:
            mode = "web search at the list price of $10 per 1,000" if key in listed else "web search at the policy's price"
        named.setdefault(mode, []).append("/".join(key) + ("" if price is None else f" ({price} units)"))
    return "Budget holds: " + "; ".join(f"{mode}: {', '.join(sorted(names))}" for mode, names in named.items() if names)


def load_policy(
    path: str | Path, *, environ: Mapping[str, str] | None = None, client_keys: ClientKeys | None = None,
) -> dict:
    """Read a standalone policy and return validated keyword arguments.

    Supply the same environment mapping to load_policy and create_app when
    wiring them directly. The from_environment factory does this for you.
    """
    if environ is None:
        environ = os.environ
    policy_path = _absolute_path(path, "policy file")
    if client_keys is not None and not callable(getattr(client_keys, "lookup", None)):
        raise ConfigurationError("Expected a client key registry")
    data = _read_policy(policy_path)
    if (client_keys is not None) != ("key_source" in data):
        raise ConfigurationError("An external key registry and key_source set to external must be configured together")
    if client_keys is not None and environ.get("FORGEBENCH_GATEWAY_TOKEN"):
        raise ConfigurationError("Remove FORGEBENCH_GATEWAY_TOKEN when using an external key registry")
    kwargs = {}
    for name in ("messages_via_chat", "checked_chat_streams", "checked_messages"):
        if name in data:
            aliases = data[name]
            if (
                not isinstance(aliases, list) or not all(map(_is_identifier, aliases))
                or len(set(aliases)) != len(aliases)
            ):
                raise ConfigurationError(f"Expected distinct model aliases for {name}")
            kwargs[name] = aliases
    if "tool_allowlists" in data:
        # create_app validates function names and resolves the configured aliases.
        kwargs["tool_allowlists"] = _mapping(data, "tool_allowlists")
    if "self_key_info" in data:
        if type(data["self_key_info"]) is not bool:
            raise ConfigurationError("Expected a boolean for self_key_info")
        kwargs["self_key_info"] = data["self_key_info"]
    for name, cache_type in (("embedding_cache", EmbeddingCache), ("chat_cache", ChatCache)):
        if name in data:
            bounds = _mapping(data, name)
            if "ttl_seconds" not in bounds or bounds.keys() - {"ttl_seconds", "max_bytes", "max_entries", "coalesce"}:
                raise ConfigurationError(f"Expected ttl_seconds and optional max_entries, max_bytes and coalesce in {name}")
            kwargs[name] = cache_type(**bounds)
    if "client_teams" in data:
        members = _mapping(data, "client_teams")
        if not all(map(_is_identifier, members.values())):
            raise ConfigurationError("Expected team identifiers in client_teams")
        kwargs["client_teams"] = members

    if "team_deployment_tags" in data:
        kwargs["team_deployment_tags"] = deployment_tag_grants(
            data["team_deployment_tags"], set(kwargs.get("client_teams", {}).values()),
        )

    for field in _GRANTS:
        if field in data:
            grants = _mapping(data, field)
            if any(
                not isinstance(items, list) or not all(map(_is_text, items))
                for items in grants.values()
            ):
                raise ConfigurationError(f"Expected lists of nonempty strings in {field}")
            kwargs[field] = {team: frozenset(items) for team, items in grants.items()}

    for field in _MINUTES:
        if field in data:
            kwargs[field] = {
                name: _minute_limit(bounds, field) for name, bounds in _mapping(data, field).items()
            }

    for owner in ("client", "team"):
        field = f"{owner}_model_limits"
        if field not in data:
            continue
        rules = _mapping(data, field)
        if not rules or not rules.keys() <= kwargs.get(f"{owner}_limits", {}).keys():
            raise ConfigurationError(f"Model limits require a minute limit for each listed {owner}")
        model_limits = {}
        for account, aliases in rules.items():
            if not isinstance(aliases, dict) or not aliases or not all(map(_is_identifier, aliases)):
                raise ConfigurationError(f"Expected model aliases in {field}")
            for alias, bounds in aliases.items():
                model_limits[account, alias] = _minute_limit(bounds, field)
        kwargs[field] = model_limits

    for field in _CONCURRENCY:
        if field in data:
            caps = _mapping(data, field)
            if not all(map(_positive_integer, caps.values())):
                raise ConfigurationError(f"Expected positive integer caps in {field}")
            kwargs[field] = caps

    budgets = {field: _budget_limits(data, field) for field in _BUDGETS if field in data}
    response_cost = data.get("response_cost_header", False)
    if type(response_cost) is not bool:
        raise ConfigurationError("Expected a boolean for response_cost_header")
    if response_cost and "cost_estimate_units_per_usd" not in data:
        raise ConfigurationError("response_cost_header requires cost_estimate_units_per_usd")
    units = data.get("cost_estimate_units_per_usd")
    if "cost_estimate_units_per_usd" in data:
        if not budgets or type(units) is not int or units not in {10**i for i in range(19)}:
            raise ConfigurationError("cost_estimate_units_per_usd requires spend limits and a power of ten from 1 to 10^18")
    shared = "valkey_budget_namespace" in data
    if "valkey_stream_request_ids" in data and (not shared or type(data["valkey_stream_request_ids"]) is not bool):
        raise ConfigurationError("valkey_stream_request_ids requires a boolean and valkey_budget_namespace")
    if "valkey_budget_allowances" in data and (not shared or type(data["valkey_budget_allowances"]) is not bool):
        raise ConfigurationError("valkey_budget_allowances requires a boolean and valkey_budget_namespace")
    if "valkey_pipeline" in data and (not _VALKEY & data.keys() or type(data["valkey_pipeline"]) is not bool):
        raise ConfigurationError("valkey_pipeline requires a boolean and a Valkey namespace")
    if shared:
        from .valkey_policy import configure, validate_namespace

        namespace = validate_namespace(data["valkey_budget_namespace"])
        if {"budget_db", "budget_ledger_id", "stored_responses", "managed_batches"} & data.keys():
            raise ConfigurationError("Valkey spend limits cannot share a SQLite ledger or its managed resources")
        if not budgets or "model_prices" not in data:
            raise ConfigurationError("Configure shared spend limits with model_prices")
    elif bool(budgets) != ("budget_db" in data) or bool(budgets) != ("model_prices" in data):
        raise ConfigurationError("Configure spend limits with budget_db and model_prices")
    expected_id = data.get("budget_ledger_id")
    if "stored_responses" in data and "budget_ledger_id" not in data:
        raise ConfigurationError("Stored responses require a pinned budget_ledger_id")
    if "managed_batches" in data and "budget_ledger_id" not in data:
        raise ConfigurationError("Managed batches require a pinned budget_ledger_id")
    if "budget_ledger_id" in data:
        if not budgets:
            raise ConfigurationError("budget_ledger_id requires spend limits")
        if not isinstance(expected_id, str) or not re.fullmatch("[0-9a-f]{32}", expected_id):
            raise ConfigurationError("Invalid budget_ledger_id")

    team_fields = kwargs.keys() & _TEAM_SETTINGS
    team_budgets = budgets.get("team_budgets", {})
    members = kwargs.get("client_teams", {})
    if ("client_teams" in kwargs) != bool(team_fields or team_budgets):
        raise ConfigurationError("Configure client_teams with team limits or grants")
    visible = data.get("self_usage_clients", [])
    clients = budgets.get("client_budgets", {})
    if not isinstance(visible, list) or not all(map(_is_identifier, visible)):
        raise ConfigurationError("Expected a list of client IDs in self_usage_clients")
    selected = set(visible)
    if (
        len(selected) != len(visible) or not selected <= clients.keys()
        or ("client_teams" in kwargs and not selected <= members.keys())
    ):
        raise ConfigurationError("Expected distinct eligible client budget IDs in self_usage_clients")
    teams = set(members.values())
    if "team_limits" in team_fields and not teams:
        raise ConfigurationError("Team minute limits require team members")
    if team_budgets and (not teams or not teams <= team_budgets.keys()):
        raise ConfigurationError("Team spend limits require a budget for every configured team")
    if team_budgets and not clients.keys() <= members.keys():
        raise ConfigurationError("Every ID in client_budgets must also appear in client_teams when using team budgets")
    for field in team_fields:
        if not teams <= kwargs[field].keys():
            raise ConfigurationError(f"Missing team entry in {field}")
    if ("client_limits_db" in data or "valkey_limits_namespace" in data) and not any(
        kwargs.get(field) for field in _MINUTES
    ):
        raise ConfigurationError("Shared minute limits require client or team minute limits")
    if {"client_concurrency_dir", "valkey_concurrency_namespace"} <= data.keys():
        raise ConfigurationError("Choose one shared concurrency store")
    if {"client_concurrency_dir", "valkey_concurrency_namespace"} & data.keys() and not any(
        kwargs.get(field) for field in _CONCURRENCY
    ):
        raise ConfigurationError("Shared concurrency requires client or team concurrency caps")

    paths = {field: _absolute_path(data[field], field) for field in _DATABASES if field in data}
    try:
        _check_databases(paths, policy_path)
        if "client_concurrency_dir" in data:
            directory = _absolute_path(data["client_concurrency_dir"], "client_concurrency_dir")
            _private_directory(directory)
            kwargs["client_concurrency_dir"] = directory
    except (OSError, RuntimeError):
        raise ConfigurationError("Invalid policy state path") from None
    if client_keys is None:
        try:
            client_keys = SQLiteClientKeys(paths["key_db"], create=False)
        except (OSError, ValueError, sqlite3.Error):
            raise ConfigurationError("Unable to open policy key database") from None
    kwargs["client_keys"] = client_keys
    if _VALKEY & data.keys():
        from .valkey_policy import shared_stores

        kwargs.update(shared_stores(data, environ=environ))
    if "client_limits_db" in paths:
        kwargs["client_limits_db"] = paths["client_limits_db"]
    if "idempotency_db" in paths:
        kwargs["idempotency_store"] = SQLiteIdempotencyStore(paths["idempotency_db"])
    if budgets:
        text_prices, unit_prices = _model_prices(data)
        # The default log level hides anything below a warning.
        logger.warning("%s", _describe_holds(text_prices, unit_prices))
        kwargs["_web_search_limits"] = {
            key: rate.max_web_searches for key, rate in text_prices.items() if rate.web_search_per_call is not None
        }
        if response_cost:
            if not text_prices and not unit_prices.embeddings:
                raise ConfigurationError("response_cost_header requires text or embeddings prices")
            kwargs["_response_cost_units_per_usd"] = units
        elif units is not None and not text_prices:
            raise ConfigurationError("Cost estimates require text prices")
        if units is not None and text_prices:
            places = len(str(units)) - 1
            quotes = {}
            for key, price in text_prices.items():
                # The policy's flat TextRates bill all input at the same rate,
                # including cache hits and writes. No provider discounts apply.
                input_rate = Decimal(f"{price.input_per_token}e-{places}")
                output_rate = Decimal(f"{price.output_per_token}e-{places}")
                quotes[key] = QuoteRates(input_rate, output_rate, input_rate, input_rate)
            kwargs["cost_estimate_rates"] = quotes
            # Budget-only policies bind the billing scope inside their admission
            # hook. Quotes must enforce the same membership without taking a hold.
            kwargs["_cost_estimate_clients"] = frozenset(members if team_budgets else clients)
        if any(field in kwargs for field in _MINUTES):
            kwargs["compose_client_limits"] = True
        if not team_fields:
            # Budget-only membership is enforced by the scoped hooks.
            kwargs.pop("client_teams", None)
            if team_budgets and kwargs.get("self_key_info"):
                kwargs["_key_info_team_members"] = frozenset(members)
        if shared:
            kwargs.update(configure(
                kwargs["_owned_valkey_client"], namespace, clients, team_budgets, members,
                text_prices, unit_prices.embeddings, selected, speech_prices=unit_prices.speech,
                stream_request_ids=data.get("valkey_stream_request_ids", False),
                allowances=data.get("valkey_budget_allowances", False), strict_embeddings=unit_prices.strict_embeddings,
            ))
            return kwargs

        from .budget_policy import budget_hooks, prepare_budget_db, self_usage_reader

        try:
            ledger_id = prepare_budget_db(paths["budget_db"], expected_id=expected_id)
        except (OSError, sqlite3.Error):
            raise ConfigurationError("Unable to open policy budget database") from None
        kwargs["client_admit"], kwargs["client_unit_admit"] = budget_hooks(
            paths["budget_db"], clients, team_budgets, members,
            text_prices, unit_prices.embeddings, ledger_id=ledger_id, speech_prices=unit_prices.speech,
            strict_embeddings=unit_prices.strict_embeddings,
        )
        if visible:
            kwargs["self_usage"] = self_usage_reader(
                paths["budget_db"], {client: clients[client] for client in visible}, ledger_id=ledger_id,
            )
        if "stored_responses" in data or "managed_batches" in data:
            resources = dict(
                path=paths["budget_db"], ledger_id=ledger_id, clients=clients, teams=team_budgets,
                membership=members, prices=text_prices, registry=kwargs["client_keys"],
                admit=kwargs["client_admit"], team_grants=bool(team_fields), environ=environ,
            )
        try:
            if "stored_responses" in data:
                from ..providers.standalone_stored import ManagedResponses

                kwargs["stored_responses"] = ManagedResponses(data["stored_responses"], **resources)
            if "managed_batches" in data:
                from ..providers.standalone_batches import ManagedBatches

                kwargs["managed_batches"] = ManagedBatches(
                    data["managed_batches"], embedding_prices=unit_prices.embeddings,
                    strict_embeddings=unit_prices.strict_embeddings, **resources,
                )
        except sqlite3.Error:
            raise ConfigurationError("Unable to open managed resource tables. Check the budget database.") from None
    return kwargs
