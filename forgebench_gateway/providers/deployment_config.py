"""Parse operator-managed deployments for one standalone model alias."""

import re
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from math import isfinite

from ..gateway_core.deployment_pool import (
    DEPLOYMENT_STRATEGIES, DeploymentPool, validate_allowed_fails, validate_routing_tag, validate_usage_based,
)
from . import cloud_config, customer_gateway, native

_ROUTE_FIELDS = {"model", "strategy", "cooldown_seconds", "allowed_fails", "retry_on_429", "deployments"}
_ENTRY_FIELDS = {
    "key_env", "weight", "max_parallel_requests", "rpm", "tpm", "max_input_tokens", "order", "routing_tag", "timeout",
}
_KEY_ENV = re.compile(r"FORGEBENCH_DEPLOYMENT_KEY_[A-Z0-9_]{1,64}")
_KEY = re.compile(r"[!-~]+")


@dataclass(frozen=True)
class DeploymentGroup:
    tag: str | None
    selector: DeploymentPool
    targets: tuple[native.Target, ...]
    retry_on_429: bool = False


@dataclass(frozen=True)
class DeploymentConfig:
    targets: tuple[native.Target, ...]
    strategy: str
    weights: tuple[int | None, ...]
    cooldown_seconds: int
    max_parallel_requests: tuple[int | None, ...] | None = None
    rpm: tuple[int | None, ...] | None = None
    order: tuple[int | None, ...] | None = None
    tpm: tuple[int | None, ...] | None = None
    routing_tags: tuple[str, ...] | None = None
    allowed_fails: int | None = None
    max_input_tokens: tuple[int | None, ...] | None = None
    retry_on_429: bool = False

    def bind_pools(self, pool_factory: Callable[..., DeploymentPool]) -> dict[str | None, DeploymentGroup]:
        """Keep targets and selector inputs aligned in each disjoint group."""
        groups: dict[str | None, list[int]] = {}
        for index, tag in enumerate(self.routing_tags or (None,) * len(self.targets)):
            groups.setdefault(tag, []).append(index)

        def bind(tag, indices):
            def subset(values):
                return None if values is None else tuple(values[i] for i in indices)

            selector = pool_factory(
                subset(self.weights), strategy=self.strategy, cooldown_seconds=self.cooldown_seconds,
                allowed_fails=self.allowed_fails,
                max_parallel_requests=subset(self.max_parallel_requests), rpm=subset(self.rpm),
                tpm=subset(self.tpm), order=subset(self.order),
                max_input_tokens=subset(self.max_input_tokens), allow_singleton=self.routing_tags is not None,
            )
            return DeploymentGroup(tag, selector, subset(self.targets), self.retry_on_429)

        return {tag: bind(tag, indices) for tag, indices in groups.items()}


def parse_deployments(
    route: object, *, token: str, timeout: float, environ: Mapping[str, str]
) -> DeploymentConfig:
    if not isinstance(route, Mapping) or route.keys() - _ROUTE_FIELDS:
        raise ValueError("Invalid deployment route fields")

    model_route = route.get("model")
    if not isinstance(model_route, str):
        raise ValueError("Expected a deployment model in provider/model form")
    family, _, model = model_route.partition("/")
    if family in customer_gateway.FAMILIES or not native.supports_target(family, model):
        raise ValueError("Invalid or unsupported deployment provider/model")

    strategy = route.get("strategy")
    if type(strategy) is not str or strategy not in DEPLOYMENT_STRATEGIES:
        raise ValueError(f"Deployment strategy must be one of {', '.join(DEPLOYMENT_STRATEGIES)}")
    cooldown = route.get("cooldown_seconds", 0)
    if type(cooldown) is not int or not 0 <= cooldown <= 3600:
        raise ValueError("Deployment cooldown_seconds must be an integer from 0 to 3600")
    allowed_fails = route.get("allowed_fails")
    if "allowed_fails" in route:
        validate_allowed_fails(allowed_fails, cooldown)
    retry_on_429 = route.get("retry_on_429", False)
    if type(retry_on_429) is not bool:
        raise ValueError("Deployment retry_on_429 must be a boolean")
    if retry_on_429 and family not in ("openai", "anthropic"):
        raise ValueError("Deployment retry_on_429 requires an OpenAI or Anthropic model")
    deployments = route.get("deployments")
    if not isinstance(deployments, list) or not 2 <= len(deployments) <= 32:
        raise ValueError("Expected 2 to 32 deployments")

    parameters = cloud_config._PARAMETERS.get(family, {})
    entry_fields = _ENTRY_FIELDS | parameters.keys()
    seen_keys = {token}
    targets = []
    weights = []
    limits = []
    rates = []
    token_rates = []
    input_limits = []
    tags = []
    orders: list[int | None] | None = None
    for index, entry in enumerate(deployments, 1):
        if not isinstance(entry, Mapping) or entry.keys() - entry_fields:
            raise ValueError(f"Invalid fields for deployment {index}")
        if "routing_tag" in entry:
            tags.append(validate_routing_tag(entry["routing_tag"]))
        key_env = entry.get("key_env")
        if not isinstance(key_env, str) or not _KEY_ENV.fullmatch(key_env):
            raise ValueError(f"Deployment {index} requires a dedicated key_env name")
        key = environ.get(key_env, "")
        if not isinstance(key, str) or not _KEY.fullmatch(key) or key in seen_keys:
            raise ValueError(f"Deployment {index} requires a valid, separate credential")
        seen_keys.add(key)

        weight = entry.get("weight", 1)
        if type(weight) is not int or not 1 <= weight <= 1000:
            raise ValueError(f"Deployment {index} weight must be an integer from 1 to 1000")
        limit = entry.get("max_parallel_requests")
        if "max_parallel_requests" in entry and (type(limit) is not int or limit < 1):
            raise ValueError(f"Deployment {index} max_parallel_requests must be a positive integer")
        rpm = entry.get("rpm")
        if "rpm" in entry and (type(rpm) is not int or rpm < 1):
            raise ValueError(f"Deployment {index} rpm must be a positive integer")
        tpm = entry.get("tpm")
        if "tpm" in entry and (type(tpm) is not int or tpm < 1):
            raise ValueError(f"Deployment {index} tpm must be a positive integer")
        max_input = entry.get("max_input_tokens")
        if "max_input_tokens" in entry and (type(max_input) is not int or max_input < 1):
            raise ValueError(f"Deployment {index} max_input_tokens must be a positive integer")
        if "order" in entry:
            order = entry["order"]
            if type(order) is not int:
                raise ValueError(f"Deployment {index} order must be an integer")
            if orders is None:
                orders = [None] * len(deployments)
            orders[index - 1] = order

        target_timeout = timeout
        if "timeout" in entry:
            seconds = entry["timeout"]
            if type(seconds) not in (int, float) or seconds <= 0 or (type(seconds) is float and not isfinite(seconds)):
                raise ValueError(f"Deployment {index} timeout must be a positive finite JSON number in seconds")
            target_timeout = float(min(seconds, timeout))

        # Cloud validation sees this entry's settings only.
        destination_env = {}
        for field, (name, _) in parameters.items():
            value = entry.get(field)
            if not isinstance(value, str):
                raise ValueError(f"Deployment {index} requires an explicit {field}")
            destination_env[name] = value
        destination = cloud_config.destination(family, destination_env, model=model)
        targets.append(native.Target(family, model, key, destination, target_timeout))
        weights.append(None if strategy == "simple_shuffle" and "weight" not in entry else weight)
        limits.append(limit)
        rates.append(rpm)
        token_rates.append(tpm)
        input_limits.append(max_input)

    if tags and len(tags) != len(deployments):
        raise ValueError("Configure routing_tag on every deployment or none")
    if strategy == "usage_based":
        validate_usage_based(weights, rates)

    return DeploymentConfig(
        tuple(targets), strategy, tuple(weights), cooldown,
        max_parallel_requests=tuple(limits) if any(limits) else None,
        rpm=tuple(rates) if any(rates) else None,
        tpm=tuple(token_rates) if any(token_rates) else None,
        routing_tags=tuple(tags) if tags else None,
        order=tuple(orders) if orders is not None else None,
        allowed_fails=allowed_fails,
        max_input_tokens=tuple(input_limits) if any(input_limits) else None,
        retry_on_429=retry_on_429,
    )
