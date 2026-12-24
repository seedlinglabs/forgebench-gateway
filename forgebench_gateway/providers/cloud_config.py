"""Validate operator-selected cloud destinations once at standalone startup."""

import re
from collections.abc import Mapping

from ..gateway_core.errors import ConfigurationError


# Never take these values from the request body or client headers.
_PARAMETERS = {
    "azureai": {
        "resource": ("AZURE_AI_RESOURCE", r"[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]")
    },
    "azure": {
        "resource": (
            "AZURE_OPENAI_RESOURCE",
            r"[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]",
        ),
    },
    "bedrock_mantle": {
        "region": ("BEDROCK_MANTLE_REGION", r"[a-z]{2}(?:-[a-z]+){1,3}-[0-9]+")
    },
    "bedrock": {
        "region": ("BEDROCK_REGION", r"[a-z]{2}(?:-gov)?-[a-z]{1,20}-[1-9]"),
    },
    "vertex": {
        "project": (
            "VERTEX_PROJECT",
            r"(?:[a-z][a-z0-9-]{4,28}[a-z0-9]|[1-9][0-9]{0,18})",
        ),
        "location": ("VERTEX_LOCATION", r"[a-z]+-[a-z]+[1-9][0-9]*"),
    },
}
CREDENTIAL_ENV = {"vertex": "VERTEX_ACCESS_TOKEN"}


def destination(
    family: str, environ: Mapping[str, str], *, model: str = ""
) -> tuple[tuple[str, str], ...]:
    options = []
    for parameter, (name, pattern) in _PARAMETERS.get(family, {}).items():
        value = environ.get(name, "")
        if family == "vertex" and parameter == "location" and value == "global":
            from .vertex_chat import supports_global_chat

            if not supports_global_chat(model):
                raise ConfigurationError(
                    "VERTEX_LOCATION=global requires a supported global Vertex chat ID"
                )
        elif not re.fullmatch(pattern, value):
            raise ConfigurationError(f"Set a valid {name} for the configured provider")
        options.append((parameter, value))
    return tuple(options)
