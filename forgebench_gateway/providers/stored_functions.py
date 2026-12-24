"""Local function declarations and inert, buffered calls for stored Responses."""

import hashlib
import json
import re

from . import errors, openai_response_contract

# Provider item and call IDs must not reappear in visible text or data fields.
_PRIVATE_ID = re.compile(r"(?:resp|msg|rs|fc|call)_[A-Za-z0-9_-]+")
_CALL_ID = re.compile(r"call_(?!fb_)[A-Za-z0-9_-]{1,250}")
_SCALARS = {"string": (str,), "integer": (int,), "number": (int, float), "boolean": (bool,)}


def digest(value: dict) -> str:
    encoded = json.dumps(value, sort_keys=True, ensure_ascii=False, allow_nan=False, separators=(",", ":"))
    return hashlib.sha256(encoded.encode()).hexdigest()


def mask(text: str, secrets: tuple[str, ...], *, tools: bool = True) -> str:
    text = errors.mask(text, secrets)
    return _PRIVATE_ID.sub("***", text) if tools else re.sub(r"resp_[A-Za-z0-9_-]+", "***", text)


def _safe(text: str, secrets: tuple[str, ...]) -> bool:
    return mask(text, secrets) == text and not re.search(r"[\ud800-\udfff]", text)


def _parameters(tool: dict, secrets: tuple[str, ...]) -> bool:
    # Only a flat object whose arguments can be verified completely here.
    # Require explicit strictness to avoid implicit schema rewrites.
    schema = tool.get("parameters")
    if (not isinstance(schema, dict) or "strict" not in tool
            or schema.keys() - {"type", "properties", "required", "additionalProperties"}
            or schema.get("additionalProperties", False) is not False):
        return False
    props, required = schema.get("properties"), schema.get("required", [])
    if (not isinstance(props, dict) or not isinstance(required, list)
            or not all(isinstance(k, str) and k in props for k in required)
            or len(set(required)) != len(required)
            or tool["strict"] and (len(required) != len(props) or "additionalProperties" not in schema)):
        return False
    return all(
        isinstance(name, str) and openai_response_contract._NAME.fullmatch(name) and _safe(name, secrets)
        and isinstance(prop, dict) and not prop.keys() - {"type", "description"}
        and isinstance(prop.get("type"), str) and prop["type"] in _SCALARS
        and isinstance(prop.get("description", ""), str) and _safe(prop.get("description", ""), secrets)
        for name, prop in props.items()
    )


def supported(body: dict, secrets: tuple[str, ...] = ()) -> bool:
    if not openai_response_contract._local_tools(body):
        return False
    tools = body.get("tools", [])
    return len(tools) <= 128 and all(
        not tool["name"].startswith("mcp_") and _safe(tool["name"], secrets)
        and _safe(tool.get("description", ""), secrets) and _parameters(tool, secrets)
        for tool in tools
    )


def controls(body: dict) -> dict:
    return {
        "tools": body.get("tools", []), "tool_choice": body.get("tool_choice", "auto"),
        "parallel_tool_calls": body.get("parallel_tool_calls", True),
    }


def call(item: dict, args: dict | None, *, tools: dict, choice: str | dict, parallel: bool,
         seen: set[str], index: int, secrets: tuple[str, ...]) -> dict | None:
    # A call is data only. Never repair or redact arguments into a different call.
    name, call_id = item.get("name"), item.get("call_id")
    if (item.keys() - {"type", "id", "name", "call_id", "arguments", "status"}
            or not isinstance(name, str) or name not in tools
            or not isinstance(call_id, str) or not _CALL_ID.fullmatch(call_id) or call_id in seen
            or choice == "none" or isinstance(choice, dict) and choice["name"] != name
            or seen and not parallel):
        raise ValueError
    seen.add(call_id)
    # Truncated arguments cannot be parsed. Validate the pricing dimension
    # only, and never project any of a rejected response.
    if args is None:
        return None
    if item.get("status") != "completed" or not _safe(item["arguments"], secrets):
        raise ValueError
    schema = tools[name]["parameters"]
    props = schema["properties"]
    if (args.keys() - props.keys() or not all(k in args for k in schema.get("required", []))
            or any(type(value) not in _SCALARS[props[key]["type"]]
                   or isinstance(value, str) and not _safe(value, secrets) for key, value in args.items())):
        raise ValueError
    return {
        "type": "function_call", "status": "completed", "name": name, "arguments": item["arguments"],
        "id": f"fc_fb_{index}", "call_id": f"call_fb_{index}",
    }
