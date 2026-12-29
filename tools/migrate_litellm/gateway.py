from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
from dataclasses import dataclass
from pathlib import Path

_ROOT = Path(__file__).resolve().parents[2]
_TABLES = json.loads((_ROOT / "crates/gw-policy-config/data/tables.json").read_text())
_CATALOG = json.loads((_ROOT / "crates/gw-prov-openai/src/provider_catalog.json").read_text())

PROVIDERS = frozenset(_TABLES["providers"])
DIRECT_MODELS = {name: frozenset(models) for name, models in _TABLES["direct_models"].items()}
ENDPOINT_PROVIDERS = frozenset(_TABLES["endpoint_providers"])
VERTEX_EXPRESS = frozenset(_TABLES["vertex_express"])
MANTLE = frozenset(_TABLES["mantle"])
VERTEX_GLOBAL = frozenset(_TABLES["vertex_global"])
CUSTOMER = frozenset(_TABLES["customer_providers"])
STRATEGIES = tuple(_TABLES["strategies"])

_AZURE_RESOURCE = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]")
_NAME = re.compile(r"[a-zA-Z0-9][a-zA-Z0-9_.-]{0,63}")
_KEY_ENV = re.compile(r"FORGEBENCH_DEPLOYMENT_KEY_[A-Z0-9_]{1,64}")
_HOST = re.compile(
    r"(?:[A-Za-z0-9](?:[A-Za-z0-9-]{0,61}[A-Za-z0-9])?\.)+[A-Za-z][A-Za-z0-9-]{0,61}[A-Za-z0-9]"
)
_BEDROCK = re.compile(r"[a-z]{2}(?:-gov)?-[a-z]{1,20}-[1-9]")
_MANTLE = re.compile(r"[a-z]{2}(?:-[a-z]+){1,3}-[0-9]+")
_VERTEX_LOCATION = re.compile(r"[a-z]+-[a-z]+[1-9][0-9]*")
_VISIBLE = re.compile(r"[!-~]+")

_OPERATIONS = {
    "anthropic": {"chat", "messages"},
    "anthropic_compatible": {"messages"},
    "azure": {"chat", "embedding", "responses"},
    "azureai": {"chat"},
    "bedrock": {"chat"},
    "bedrock_mantle": {"responses"},
    "cohere": {"chat", "embedding", "rerank"},
    "deepgram": {"audio_transcription"},
    "deepinfra": {"embedding"},
    "deepseek": {"chat"},
    "elevenlabs": {"audio_speech"},
    "fireworks_ai": {"embedding", "rerank"},
    "gemini": {"chat", "embedding"},
    "groq": {"chat", "audio_transcription"},
    "jina_ai": {"embedding", "rerank"},
    "minimax": {"chat"},
    "mistral": {"chat", "embedding", "audio_transcription", "moderation", "ocr"},
    "moonshot": {"chat"},
    "nvidia": {"chat"},
    "openai": {
        "chat", "embedding", "responses", "audio_speech", "audio_transcription",
        "image_generation", "image_edit", "moderation",
    },
    "openai_compatible": {"chat"},
    "openai_compatible_embeddings": {"embedding"},
    "openai_compatible_responses": {"responses"},
    "openrouter": {"chat", "embedding", "responses"},
    "sarvam": {"chat"},
    "together_ai": {"chat", "embedding"},
    "vertex": {"chat", "embedding"},
    "vertex_express": {"chat"},
    "voyage": {"embedding", "rerank"},
    "vultr": {"chat"},
    "xai": {"chat", "responses"},
    "zai": {"chat"},
}

_MODE_PATH = {
    "chat": "/v1/chat/completions",
    "messages": "/v1/messages",
    "responses": "/v1/responses",
    "embedding": "/v1/embeddings",
    "rerank": "/v1/rerank",
    "image_generation": "/v1/images/generations",
    "image_edit": "/v1/images/edits",
    "audio_speech": "/v1/audio/speech",
    "audio_transcription": "/v1/audio/transcriptions",
    "moderation": "/v1/moderations",
    "ocr": "/v1/ocr",
}

HANDLERS = {
    (family, _MODE_PATH[mode])
    for family, modes in _OPERATIONS.items()
    for mode in modes
    if mode in _MODE_PATH
}

CREDENTIAL_ENV = {"vertex": "VERTEX_ACCESS_TOKEN"}
ENV_PREFIX = {
    "openai_compatible": "OPENAI_COMPATIBLE",
    "openai_compatible_embeddings": "OPENAI_COMPATIBLE",
    "openai_compatible_responses": "OPENAI_COMPATIBLE",
    "anthropic_compatible": "ANTHROPIC_COMPATIBLE",
}
EMBEDDINGS = "openai_compatible_embeddings"
RESPONSES = "openai_compatible_responses"
MESSAGES = "anthropic_compatible"
FAMILIES_CUSTOMER = frozenset(ENV_PREFIX)

_PARAMETERS = {
    "azureai": {"resource": ("AZURE_AI_RESOURCE", _AZURE_RESOURCE)},
    "azure": {"resource": ("AZURE_OPENAI_RESOURCE", _AZURE_RESOURCE)},
    "bedrock_mantle": {"region": ("BEDROCK_MANTLE_REGION", _MANTLE)},
    "bedrock": {"region": ("BEDROCK_REGION", _BEDROCK)},
    "vertex": {
        "project": ("VERTEX_PROJECT", None),
        "location": ("VERTEX_LOCATION", _VERTEX_LOCATION),
    },
}

_FIXED_BASES = {
    "openai": ("https://api.openai.com/v1",),
    "vultr": ("https://api.vultrinference.com/v1",),
    "openrouter": ("https://openrouter.ai/api/v1",),
    "xai": ("https://api.x.ai/v1",),
    "groq": ("https://api.groq.com/openai/v1",),
    "deepseek": ("https://api.deepseek.com/beta",),
    "mistral": ("https://api.mistral.ai/v1",),
    "moonshot": ("https://api.moonshot.ai/v1",),
    "minimax": ("https://api.minimax.io/v1",),
    "zai": ("https://api.z.ai/api/paas/v4",),
    "nvidia": ("https://integrate.api.nvidia.com/v1",),
    "together_ai": ("https://api.together.ai/v1",),
    "sarvam": ("https://api.sarvam.ai/v2",),
    "anthropic": ("https://api.anthropic.com",),
    "gemini": ("https://generativelanguage.googleapis.com", "https://generativelanguage.googleapis.com/v1beta"),
    "cohere": ("https://api.cohere.com", "https://api.cohere.ai"),
    "fireworks_ai": ("https://api.fireworks.ai/inference/v1",),
    "deepinfra": ("https://api.deepinfra.com/v1/openai",),
    "jina_ai": ("https://api.jina.ai/v1",),
    "voyage": ("https://api.voyageai.com/v1",),
}


class ConfigError(ValueError):
    pass


@dataclass(frozen=True)
class Family:
    api_base: str
    litellm_prefix: str


DIRECT_FAMILIES = {
    name: Family(_FIXED_BASES[name][0], f"{name}/")
    for name in DIRECT_MODELS
    if name in _FIXED_BASES
}
OPENAI_FAMILIES = {
    "openai": Family("https://api.openai.com/v1", "openai/"),
    "vultr": Family("https://api.vultrinference.com/v1", "openai/"),
    "openrouter": Family("https://openrouter.ai/api/v1", "openrouter/"),
}


@dataclass(frozen=True)
class Target:
    family: str
    model: str
    key: str = ""
    destination: tuple[tuple[str, str], ...] = ()
    timeout: float = 300.0
    replicas: tuple = ()


@dataclass(frozen=True)
class DeploymentConfig:
    targets: tuple[Target, ...]
    strategy: str


def catalog_mode(family: str, model: str) -> str | None:
    catalog_family = "gemini" if family in ("vertex", "vertex_express") else family
    row = _CATALOG.get("providers", {}).get(catalog_family, {}).get(model)
    if isinstance(row, dict):
        mode = row.get("mode")
        return mode if isinstance(mode, str) else None
    return None


def non_chat_mode(target: Target) -> str | None:
    mode = catalog_mode(target.family, target.model)
    return None if mode in (None, "chat") else mode


def supports_target(family: str, model: str) -> bool:
    if family not in PROVIDERS or not model or model != model.strip():
        return False
    if family in CUSTOMER:
        return model.isprintable()
    if family == "vertex_express":
        return model in VERTEX_EXPRESS
    if family == "azure":
        return bool(_NAME.fullmatch(model))
    if family == "bedrock_mantle":
        return model in MANTLE
    if family == "together_ai":
        return True
    if family == "groq" and model in {"whisper-large-v3", "whisper-large-v3-turbo"}:
        return True
    models = DIRECT_MODELS.get(family)
    if models is not None and family not in ENDPOINT_PROVIDERS:
        return model in models
    return True


def operations(family: str) -> frozenset[str]:
    return frozenset(_OPERATIONS.get(family, ()))


def _vertex_project(value: str) -> bool:
    ident = (
        6 <= len(value) <= 30
        and value[0].islower()
        and all(c.islower() or c.isdigit() or c == "-" for c in value)
        and value[-1].isalnum()
    )
    number = 1 <= len(value) <= 19 and value[0] != "0" and value.isdigit()
    return ident or number


def destination(family: str, environ: dict[str, str], *, model: str = "") -> tuple[tuple[str, str], ...]:
    options = []
    for parameter, (name, pattern) in _PARAMETERS.get(family, {}).items():
        value = environ.get(name, "")
        if family == "vertex" and parameter == "project":
            valid = _vertex_project(value)
        elif family == "vertex" and parameter == "location" and value == "global":
            valid = model in VERTEX_GLOBAL
        elif pattern is None:
            valid = bool(value)
        else:
            valid = bool(pattern.fullmatch(value))
        if not valid:
            raise ConfigError(f"Set a valid {name} for the configured provider")
        options.append((parameter, value))
    return tuple(options)


def customer_destination(host: str, family: str = "openai_compatible") -> tuple[tuple[str, str], ...]:
    if not isinstance(host, str) or len(host) > 253 or not _HOST.fullmatch(host):
        raise ConfigError(
            f"Set {ENV_PREFIX[family]}_HOST to a trusted DNS hostname without scheme, port or path"
        )
    return (("host", host.lower()),)


def validate_allowed_fails(value: object, cooldown_seconds: int) -> None:
    if type(value) is not int or not 0 <= value <= 100:
        raise ValueError("allowed_fails must be an integer from 0 to 100")
    if cooldown_seconds <= 0:
        raise ValueError("allowed_fails requires positive cooldown_seconds")


def validate_usage_based(weights, rpm) -> None:
    if rpm is None or None in rpm:
        raise ValueError("usage_based requires a positive rpm on every deployment")
    if any((weight or 1) != 1 for weight in weights):
        raise ValueError("For usage_based, omit weight or set it to 1")


def _credential_name(family: str) -> str:
    prefix = ENV_PREFIX.get(family)
    if prefix:
        return f"{prefix}_API_KEY"
    return CREDENTIAL_ENV.get(family, f"{family.upper()}_API_KEY")


def load_routes(environ: dict[str, str], *, single_token: bool = True):
    token = environ.get("FORGEBENCH_GATEWAY_TOKEN", "") if single_token else ""
    if single_token and (not _VISIBLE.fullmatch(token) or token != token.strip()):
        raise ConfigError("Set FORGEBENCH_GATEWAY_TOKEN to a nonempty ASCII token")
    try:
        config = json.loads(environ.get("FORGEBENCH_GATEWAY_MODELS", "{}"))
    except json.JSONDecodeError as exc:
        raise ConfigError("FORGEBENCH_GATEWAY_MODELS must be valid JSON") from exc
    if not isinstance(config, dict) or not config:
        raise ConfigError("Configure at least one model in FORGEBENCH_GATEWAY_MODELS")
    routes = {}
    for alias, route in config.items():
        if not isinstance(alias, str) or not alias:
            raise ConfigError("Expected a model alias mapped to provider/model")
        if isinstance(route, str):
            routes[alias] = _direct(environ, route, token)
        elif isinstance(route, dict):
            routes[alias] = _pool(environ, route, token)
        else:
            raise ConfigError("Expected a model alias mapped to provider/model")
    _check_with_binary(environ)
    return token, routes


def _direct(environ, route, token) -> Target:
    family, _, model = route.partition("/")
    if not supports_target(family, model):
        raise ConfigError("Invalid or unsupported provider/model in FORGEBENCH_GATEWAY_MODELS")
    name = _credential_name(family)
    key = environ.get(name, "")
    if not _VISIBLE.fullmatch(key) or key == token:
        raise ConfigError(f"Set a separate {name} for the configured provider")
    if family in CUSTOMER:
        dest = customer_destination(environ.get(f"{ENV_PREFIX[family]}_HOST", ""), family)
    else:
        dest = destination(family, environ, model=model)
    return Target(family, model, key, dest)


def _pool(environ, route, token) -> DeploymentConfig:
    model_route = route.get("model")
    if not isinstance(model_route, str):
        raise ConfigError("Expected a deployment model in provider/model form")
    family, _, model = model_route.partition("/")
    if family in CUSTOMER or not supports_target(family, model):
        raise ConfigError("Invalid or unsupported deployment provider/model")
    strategy = route.get("strategy")
    if strategy not in STRATEGIES:
        raise ConfigError("Invalid deployment strategy")
    deployments = route.get("deployments")
    if not isinstance(deployments, list) or not 2 <= len(deployments) <= 32:
        raise ConfigError("Expected 2 to 32 deployments")
    cooldown = route.get("cooldown_seconds", 0)
    if type(cooldown) is not int or not 0 <= cooldown <= 3600:
        raise ConfigError("Deployment cooldown_seconds must be an integer from 0 to 3600")
    if "allowed_fails" in route:
        validate_allowed_fails(route["allowed_fails"], cooldown)
    seen = {token}
    targets = []
    rpms = []
    weights = []
    for index, entry in enumerate(deployments, 1):
        if not isinstance(entry, dict):
            raise ConfigError(f"Invalid fields for deployment {index}")
        key_env = entry.get("key_env")
        if not isinstance(key_env, str) or not _KEY_ENV.fullmatch(key_env):
            raise ConfigError(f"Deployment {index} requires a dedicated key_env name")
        key = environ.get(key_env, "")
        if not _VISIBLE.fullmatch(key) or key in seen:
            raise ConfigError(f"Deployment {index} requires a valid, separate credential")
        seen.add(key)
        dest_env = {}
        for parameter, (name, _) in _PARAMETERS.get(family, {}).items():
            dest_env[name] = entry.get(parameter, "")
        dest = () if family not in _PARAMETERS else destination(family, dest_env, model=model)
        targets.append(Target(family, model, key, dest))
        rpms.append(entry.get("rpm"))
        weights.append(entry.get("weight"))
    if strategy == "usage_based":
        validate_usage_based(weights, rpms)
    return DeploymentConfig(tuple(targets), strategy)


def find_binary() -> str | None:
    override = os.environ.get("FORGEBENCH_GATEWAY")
    candidates = [override] if override else []
    for folder in ("target/debug", "target/release"):
        candidates.append(str(_ROOT / folder / "forgebench-gateway"))
    found = shutil.which("forgebench-gateway")
    if found:
        candidates.append(found)
    for path in candidates:
        if path and Path(path).is_file() and _is_native(path):
            return path
    return None


def _is_native(path: str) -> bool:
    try:
        result = subprocess.run(
            [path, "--help"], capture_output=True, text=True, timeout=10, check=False,
        )
    except (OSError, subprocess.TimeoutExpired):
        return False
    text = result.stdout + result.stderr
    return "check" in text and "serve" in text


def _check_with_binary(environ: dict[str, str]) -> None:
    binary = find_binary()
    if binary is None:
        return
    clean = {key: value for key, value in os.environ.items() if not key.startswith("FORGEBENCH_")}
    clean.update(environ)
    result = subprocess.run(
        [binary, "check"], env=clean, capture_output=True, text=True, timeout=30, check=False,
    )
    if result.returncode != 0:
        message = (result.stderr or result.stdout or "gateway check failed").strip().splitlines()
        raise ConfigError(message[-1] if message else "gateway check failed")
