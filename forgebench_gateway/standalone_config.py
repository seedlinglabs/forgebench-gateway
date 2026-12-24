"""Parse the standalone gateway's environment into validated provider routes.

Every function reads the mapping it is given, never the process environment, so
one configuration can be checked without affecting another. Errors name the
setting to fix and never include its value.
"""

import json
import re
from collections.abc import Mapping
from math import isfinite

from .gateway_core.errors import ConfigurationError
from .providers import cloud_config, customer_gateway, direct_chat, native
from .providers.deployment_config import DeploymentConfig, parse_deployments
from .providers.native import Target

Route = Target | DeploymentConfig

_AZURE_REPLICA = re.compile(
    r"azure/([a-z0-9][a-z0-9-]{0,61}[a-z0-9])/([a-zA-Z0-9][a-zA-Z0-9_.-]{0,63})"
)
_VISIBLE_ASCII = re.compile(r"[!-~]+")


def positive_seconds(environ: Mapping[str, str], name: str) -> float | None:
    raw = environ.get(name)
    if raw is None:
        return None
    try:
        value = float(raw)
    except ValueError:
        value = 0
    if not isfinite(value) or value <= 0:
        raise ConfigurationError(f"{name} must be finite and positive")
    return value


def positive_integer(environ: Mapping[str, str], name: str) -> int | None:
    raw = environ.get(name)
    if raw is None:
        return None
    if not raw.isascii() or not raw.isdecimal() or int(raw) == 0:
        raise ConfigurationError(f"{name} must be a positive integer")
    return int(raw)


def _opted_in(setting: str, aliases: list[str] | None) -> frozenset[str]:
    if aliases is None:
        return frozenset()
    if not isinstance(aliases, list) or not all(isinstance(alias, str) for alias in aliases):
        raise ValueError(f"Expected a list of model aliases for {setting}")
    selected = frozenset(aliases)
    if len(selected) != len(aliases):
        raise ValueError(f"Duplicate {setting} alias")
    return selected


def direct_chat_aliases(
    setting: str, aliases: list[str] | None, routes: Mapping[str, Route], *,
    azure: bool = False, customer: bool = False,
) -> frozenset[str]:
    """Aliases opted in to ``setting``. Every destination must be the same direct OpenAI text Chat model.

    Pass azure=True to also accept Azure OpenAI destinations that share one deployment name,
    and customer=True to also accept one openai_compatible Chat target.
    """
    selected = _opted_in(setting, aliases)
    for alias in selected:
        route = routes.get(alias)
        targets = () if route is None else destinations(route)
        if azure and targets and all(t.family == "azure" and t.model == targets[0].model for t in targets):
            continue
        if customer and len(targets) == 1 and targets[0].family == "openai_compatible":
            continue
        if not targets or not direct_chat.supports_openai_bridge(targets[0].model) or any(
            target.family != "openai" or target.model != targets[0].model or target.destination or target.replicas
            for target in targets
        ):
            provider = "OpenAI text Chat or Azure OpenAI" if azure else "OpenAI text Chat"
            single = ", or a single openai_compatible target" if customer else ""
            raise ValueError(f"{setting} requires a single direct {provider} target or pool{single}")
    return selected


def direct_messages_aliases(
    setting: str, aliases: list[str] | None, routes: Mapping[str, Route],
) -> frozenset[str]:
    """Aliases opted in to ``setting``. Every destination must be direct Anthropic."""
    selected = _opted_in(setting, aliases)
    for alias in selected:
        if alias not in routes or any(target.family != "anthropic" for target in destinations(routes[alias])):
            raise ValueError(f"{setting} requires a direct Anthropic target or pool")
    return selected


def destinations(route: Route) -> tuple[Target, ...]:
    """Every physical target one alias can reach, starting with its primary."""
    return route.targets if isinstance(route, DeploymentConfig) else (route, *route.replicas)


def load_routes(environ: Mapping[str, str], *, single_token: bool = True) -> tuple[bytes, dict[str, Route]]:
    """Return the shared gateway token and the route for each public model alias.

    Pass single_token=False when a client key registry authenticates callers.
    The returned token is then empty and must not be used for authentication.
    """
    token = _gateway_token(environ) if single_token else ""
    try:
        config = json.loads(environ.get("FORGEBENCH_GATEWAY_MODELS", "{}"), object_pairs_hook=_unique_fields)
    except json.JSONDecodeError as exc:
        raise ConfigurationError(
            f"FORGEBENCH_GATEWAY_MODELS must be valid JSON (line {exc.lineno}, column {exc.colno})"
        ) from None
    if not isinstance(config, dict) or not config:
        raise ConfigurationError("Configure at least one model in FORGEBENCH_GATEWAY_MODELS")
    timeout = positive_seconds(environ, "FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S") or 300.0
    routes: dict[str, Route] = {}
    for alias, route in config.items():
        if not alias or not isinstance(route, (dict, list, str)):
            raise ConfigurationError("Expected a model alias mapped to provider/model")
        if isinstance(route, dict):
            routes[alias] = parse_deployments(route, token=token, timeout=timeout, environ=environ)
        elif isinstance(route, list):
            routes[alias] = _azure_replicas(environ, route, token, timeout)
        else:
            routes[alias] = _direct_target(environ, route, token, timeout)
    _require_dedicated_customer_keys(routes)
    families = {target.family for route in routes.values() for target in destinations(route)}
    if "vertex" in families:
        families.add("gemini")
    for family in families.intersection({"openai", "gemini", "anthropic"}):
        if not direct_chat.text_models().get(family):
            raise ConfigurationError(f"Bundled model catalog has no Chat models for {family}")
    return token.encode(), routes


def _gateway_token(environ: Mapping[str, str]) -> str:
    token = environ.get("FORGEBENCH_GATEWAY_TOKEN", "")
    if not token.strip() or not token.isascii() or token != token.strip():
        raise ConfigurationError("Set FORGEBENCH_GATEWAY_TOKEN to a nonempty ASCII token")
    return token


def _unique_fields(pairs):
    data = dict(pairs)
    if len(data) != len(pairs):
        raise ConfigurationError("Duplicate model or deployment configuration field")
    return data


def _direct_target(environ: Mapping[str, str], route: str, token: str, timeout: float) -> Target:
    family, _, model = route.partition("/")
    if not native.supports_target(family, model):
        raise ConfigurationError("Invalid or unsupported provider/model in FORGEBENCH_GATEWAY_MODELS")
    customer = customer_gateway.ENV_PREFIX.get(family)
    name = (
        f"{customer}_API_KEY" if customer
        else cloud_config.CREDENTIAL_ENV.get(family, f"{family.upper()}_API_KEY")
    )
    key = environ.get(name, "")
    if not _VISIBLE_ASCII.fullmatch(key) or key == token:
        raise ConfigurationError(f"Set a separate {name} for the configured provider")
    if family == customer_gateway.MESSAGES and key in (
        environ.get("ANTHROPIC_API_KEY"), environ.get("OPENAI_COMPATIBLE_API_KEY"),
    ):
        raise ConfigurationError("Use a dedicated ANTHROPIC_COMPATIBLE_API_KEY")
    destination = (
        customer_gateway.destination(environ.get(f"{customer}_HOST", ""), family)
        if customer
        else cloud_config.destination(family, environ, model=model)
    )
    version = environ.get("FORGEBENCH_GATEWAY_AZURE_RESPONSES_API_VERSION")
    if family == "azure" and version is not None:
        from .providers.azure_responses import v1_destination

        destination = v1_destination(destination, version)
    return Target(family, model, key, destination, timeout)


def _azure_replicas(environ: Mapping[str, str], routes: list, token: str, timeout: float) -> Target:
    if not 2 <= len(routes) <= 3:
        raise ConfigurationError("Expected two or three Azure replicas")
    replicas: list[Target] = []
    seen = set()
    for route in routes:
        match = isinstance(route, str) and _AZURE_REPLICA.fullmatch(route)
        if not match:
            raise ConfigurationError("Expected azure/resource/deployment")
        resource, model = match.groups()
        if resource in seen or (replicas and replicas[0].model != model):
            raise ConfigurationError("Expected distinct Azure resources with the same deployment name")
        seen.add(resource)
        name = "AZURE_API_KEY_" + resource.upper().replace("-", "_")
        key = environ.get(name, "")
        if not _VISIBLE_ASCII.fullmatch(key) or key == token or any(t.key == key for t in replicas):
            raise ConfigurationError("Set a distinct AZURE_API_KEY_<RESOURCE> for each replica")
        replicas.append(Target("azure", model, key, (("resource", resource),), timeout))
    first = replicas[0]
    return Target("azure", first.model, first.key, first.destination, timeout, tuple(replicas[1:]))


def _require_dedicated_customer_keys(routes: Mapping[str, Route]) -> None:
    # The three OpenAI-compatible operations share one credential. Messages
    # must be isolated from that group and every direct deployment or replica.
    external = {
        customer_gateway.ENV_PREFIX[t.family]: t.key
        for t in routes.values()
        if isinstance(t, Target) and t.family in customer_gateway.FAMILIES
    }
    for prefix, key in external.items():
        if any(
            t.key == key and customer_gateway.ENV_PREFIX.get(t.family) != prefix
            for route in routes.values() for t in destinations(route)
        ):
            raise ConfigurationError(f"Use a dedicated {prefix}_API_KEY")
