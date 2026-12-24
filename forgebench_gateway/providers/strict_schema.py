"""Common response format checks for closed object schemas."""

import re

SCALAR_TYPES = ("string", "integer", "number", "boolean")


class StrictScalarFormat:
    """Read required fields before request gates, as both adapters do for malformed input."""

    def __init__(self, fmt):
        self.fmt = fmt
        self.spec = fmt["json_schema"]
        self.schema = self.spec["schema"]
        self.props = self.schema["properties"]
        self.required = self.schema["required"]

    def is_valid(self, *, scalar_types=SCALAR_TYPES):
        fmt, spec, schema = self.fmt, self.spec, self.schema
        return bool(
            fmt.keys() == {"type", "json_schema"} and fmt["type"] == "json_schema"
            and spec.keys() == {"name", "strict", "schema"} and spec["strict"] is True
            and re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", spec["name"])
            and closed_scalar_schema(schema, scalar_types=scalar_types)
        )


def closed_object_schema(fmt):
    """Return the caller's schema from a strict format, or raise. Nested rules are the provider's."""
    spec = fmt["json_schema"]
    schema = spec["schema"]
    # Neither Claude nor Gemini has a field for a schema description.
    if not (
        fmt.keys() == {"type", "json_schema"} and fmt["type"] == "json_schema"
        and spec.keys() == {"name", "strict", "schema"} and spec["strict"] is True
        and re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", spec["name"])
        and schema.get("type") == "object" and schema.get("additionalProperties") is False
    ):
        raise ValueError("Unsupported response format")
    return schema


def closed_scalar_schema(schema, *, scalar_types=SCALAR_TYPES):
    if not isinstance(schema, dict):
        return False
    props, required = schema.get("properties"), schema.get("required")
    return bool(
        schema.keys() == {"type", "properties", "required", "additionalProperties"}
        and schema["type"] == "object" and schema["additionalProperties"] is False
        and isinstance(props, dict) and props
        and isinstance(required, list) and len(required) == len(props)
        and all(isinstance(name, str) for name in required)
        and set(required) == props.keys()
        and all(
            isinstance(name, str) and name
            and isinstance(prop, dict) and prop.keys() == {"type"}
            and prop["type"] in scalar_types
            for name, prop in props.items()
        )
    )
