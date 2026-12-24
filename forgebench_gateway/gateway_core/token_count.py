"""Local token accounting for the pinned text and function-tool request format."""

from collections.abc import Callable, Iterator
from math import isfinite


class InvalidTokenInput(ValueError):
    """The request cannot be counted by the local text counter."""


_REQUEST_FIELDS = {"model", "prompt", "messages", "system", "tools", "tool_choice", "contents"}
_MESSAGE_STRINGS = {"role", "name", "tool_call_id"}
_MEDIA_FIELDS = {"audio", "input_audio", "image", "image_url", "video", "video_url", "file"}
_OBJECT_FIELDS = {"properties", "required", "additionalProperties"}
_MAX_SCHEMA_DEPTH = 32


def count_tokens(body: dict, encode: Callable[[str], int]) -> int:
    """Count prompt text or chat messages using the supplied ordinary token count.

    In prompt mode system text and tool definitions are validated but contribute
    zero tokens. Alongside a prompt or chat messages, the pinned route ignores
    the contents array and tool choice. Model and tokenizer selection belong to
    the caller.
    """
    if not isinstance(body, dict) or any(
        key not in _REQUEST_FIELDS for key, value in body.items() if value is not None
    ):
        raise InvalidTokenInput("Unsupported token count request")

    prompt = body.get("prompt")
    messages = body.get("messages")
    if (prompt is None) == (messages is None):
        raise InvalidTokenInput("Provide exactly one of prompt or messages")
    if prompt is not None and not isinstance(prompt, str):
        raise InvalidTokenInput("Prompt must be a string")
    if messages is not None and not isinstance(messages, list):
        raise InvalidTokenInput("Messages must be an array")

    contents = body.get("contents")
    if contents is not None and (
        not isinstance(contents, list) or any(not isinstance(item, dict) for item in contents)
    ):
        raise InvalidTokenInput("Contents must be an array of objects")

    system = body.get("system")
    system_parts = tuple(_text_parts(system))
    definitions = _tool_definitions(body.get("tools"))
    if prompt is not None:
        return encode(prompt)

    total = 3  # Assistant reply priming.
    has_system = bool(system)
    if has_system:
        total += 3 + encode("system") + sum(map(encode, system_parts))
    for message in messages:
        total += _message_tokens(message, encode)
        has_system |= message["role"] == "system"
    if definitions:
        total += encode(definitions) + (5 if has_system else 9)
    return total


def _text_parts(content: object) -> Iterator[str]:
    if content is None:
        return
    if isinstance(content, str):
        yield content
        return
    if not isinstance(content, list):
        raise InvalidTokenInput("Content must be a string or an array of text blocks")
    for block in content:
        if isinstance(block, str):
            yield block
        elif (
            isinstance(block, dict)
            and block.keys() == {"type", "text"}
            and block["type"] == "text"
            and isinstance(block["text"], str)
        ):
            yield block["text"]
        else:
            raise InvalidTokenInput("Only text content blocks are supported")


def _message_tokens(message: object, encode: Callable[[str], int]) -> int:
    if not isinstance(message, dict) or not isinstance(message.get("role"), str) or not message["role"]:
        raise InvalidTokenInput("Message must be an object with a role")

    total = 3
    for key, value in message.items():
        if not isinstance(key, str):
            raise InvalidTokenInput("Unsupported message field")
        if value is None:
            continue
        if key in _MEDIA_FIELDS:
            raise InvalidTokenInput("Media is unsupported")
        if key == "content":
            total += sum(map(encode, _text_parts(value)))
        elif key == "tool_calls":
            if not isinstance(value, list):
                raise InvalidTokenInput("Tool calls must be an array")
            for call in value:
                if (
                    not isinstance(call, dict)
                    or call.keys() - {"id", "type", "function"}
                    or call.get("type", "function") != "function"
                    or ("id" in call and not isinstance(call["id"], str))
                ):
                    raise InvalidTokenInput("Only function tool calls are supported")
                total += encode(_arguments(call.get("function")))
        elif key == "function_call":
            total += encode(_arguments(value))
        elif isinstance(value, str):
            total += encode(value) + (key == "name")
        elif key in _MESSAGE_STRINGS or not isinstance(value, (int, float)):
            raise InvalidTokenInput("Unsupported message field")
    return total


def _arguments(function: object) -> str:
    if (
        not isinstance(function, dict)
        or function.keys() != {"name", "arguments"}
        or not isinstance(function["name"], str)
        or not function["name"]
        or not isinstance(function["arguments"], str)
    ):
        raise InvalidTokenInput("Function call requires a name and an argument string")
    # The pinned estimate counts the argument text as supplied, even if it's incomplete JSON.
    return function["arguments"]


def _tool_definitions(tools: object) -> str:
    if tools is None:
        return ""
    if not isinstance(tools, list):
        raise InvalidTokenInput("Tools must be an array")
    if not tools:
        return ""

    declarations = []
    for tool in tools:
        if (
            not isinstance(tool, dict)
            or tool.keys() != {"type", "function"}
            or tool["type"] != "function"
            or not isinstance(tool["function"], dict)
        ):
            raise InvalidTokenInput("Only function tool definitions are supported")
        function = tool["function"]
        name = function.get("name")
        strict = function.get("strict")
        if (
            function.keys() - {"name", "description", "parameters", "strict"}
            or not isinstance(name, str)
            or not name
            or (strict is not None and not isinstance(strict, bool))
        ):
            raise InvalidTokenInput("Invalid function tool definition")

        parameters = function.get("parameters")
        members = []
        if parameters is not None:
            if (
                not isinstance(parameters, dict)
                or parameters.get("type", "object") != "object"
                or parameters.keys() - (_OBJECT_FIELDS | {"type", "description"})
            ):
                raise InvalidTokenInput("Function parameters must be an object schema")
            _description(parameters)
            members = _object_members(parameters, 0, 0)

        description = _description(function)
        comment = f"// {description}\n" if description else ""
        argument = "_: {\n" + "\n".join(members) + "\n}" if members else ""
        declarations.append(f"{comment}type {name} = ({argument}) => any;\n\n")

    return "namespace functions {\n\n" + "".join(declarations) + "} // namespace functions"


def _description(schema: dict) -> str:
    value = schema.get("description")
    if value is None:
        return ""
    if not isinstance(value, str):
        raise InvalidTokenInput("Description must be a string")
    return value


def _object_members(schema: dict, indent: int, depth: int) -> list[str]:
    properties = schema.get("properties", {})
    required = schema.get("required", [])
    if (
        not isinstance(properties, dict)
        or not isinstance(required, list)
        or any(not isinstance(name, str) or name not in properties for name in required)
        or not isinstance(schema.get("additionalProperties", False), bool)
    ):
        raise InvalidTokenInput("Invalid object schema")
    required = set(required)
    prefix = " " * indent
    lines = []
    for name, field in properties.items():
        if not isinstance(name, str) or not isinstance(field, dict):
            raise InvalidTokenInput("Invalid tool property")
        description = _description(field)
        if description:
            lines.append(f"{prefix}// {description}")
        marker = "" if name in required else "?"
        lines.append(f"{prefix}{name}{marker}: {_field_type(field, indent, depth + 1)},")
    return lines


def _field_type(schema: dict, indent: int, depth: int) -> str:
    if depth > _MAX_SCHEMA_DEPTH:
        raise InvalidTokenInput("Tool schema is too deeply nested")
    kind = schema.get("type")
    extra = schema.keys() - {"type", "description"}

    if kind == "object" and extra <= _OBJECT_FIELDS:
        # The closing brace starts at column zero in the pinned estimate.
        return "{\n" + "\n".join(_object_members(schema, indent + 2, depth)) + "\n}"
    if kind == "array" and extra == {"items"} and isinstance(schema["items"], dict):
        item = schema["items"]
        _description(item)
        return _field_type(item, indent, depth + 1) + "[]"
    if kind in ("string", "integer", "number") and extra <= {"enum"}:
        if "enum" in schema:
            return _enum_type(schema["enum"], kind)
        return "string" if kind == "string" else "number"
    if kind in ("boolean", "null") and not extra:
        return kind
    raise InvalidTokenInput("Unsupported tool parameter schema")


def _enum_type(values: object, kind: str) -> str:
    if not isinstance(values, list) or not values:
        raise InvalidTokenInput("Tool parameter enum must be a nonempty array")
    for value in values:
        if kind == "string":
            valid = isinstance(value, str)
        else:
            valid = type(value) is int or (
                kind == "number" and type(value) is float and isfinite(value)
            )
        if not valid:
            raise InvalidTokenInput("Invalid tool parameter enum value")
    try:
        return " | ".join(f'"{value}"' for value in values)
    except ValueError:
        raise InvalidTokenInput("Invalid tool parameter enum value") from None
