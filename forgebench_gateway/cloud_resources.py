"""Provider resource names shared by the settings schema and request adapters."""

AZURE_RESOURCE = r"[a-zA-Z0-9][a-zA-Z0-9-]{0,61}[a-zA-Z0-9]"
VERTEX_LOCATION = r"[a-z]+-[a-z]+[1-9][0-9]*"
VERTEX_PROJECT = r"(?:[a-z][a-z0-9-]{4,28}[a-z0-9]|[1-9][0-9]{0,18})"
