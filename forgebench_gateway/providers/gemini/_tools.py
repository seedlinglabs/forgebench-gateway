"""Tool translation lifted from LiteLLM 1.105.1. See LICENSE.litellm.

Sources: types/llms/vertex_ai.py, utils.py, litellm_core_utils/prompt_templates/common_utils.py,
llms/vertex_ai/common_utils.py and llms/vertex_ai/gemini/vertex_and_google_ai_studio_gemini.py.
Runtime dependencies replaced by plain dictionaries and stdlib logging. Schema fields
are resolved once at import. Retain the upstream recursion and reference expansion limits.
"""

from __future__ import annotations

import logging
import marshal
from collections import OrderedDict
from copy import deepcopy
from enum import Enum
from threading import Lock
from typing import Any, Final, Literal, TypedDict, cast

from ...gateway_core.tokens import exact_key

verbose_logger = logging.getLogger(__name__)
DEFAULT_MAX_RECURSE_DEPTH = 100


class Schema(TypedDict, total=False):
    type: Literal["STRING", "INTEGER", "BOOLEAN", "NUMBER", "ARRAY", "OBJECT"]
    format: Literal["enum", "date-time"]
    title: str
    description: str
    nullable: bool
    default: Any
    items: Schema
    minItems: str
    maxItems: str
    enum: list[str]
    properties: dict[str, Schema]
    propertyOrdering: list[str]
    required: list[str]
    minProperties: str
    maxProperties: str
    minimum: float
    maximum: float
    minLength: str
    maxLength: str
    pattern: str
    example: Any
    anyOf: list[Schema]


class VertexToolName(str, Enum):
    """Enum for Vertex AI tool field names."""

    GOOGLE_SEARCH = "googleSearch"
    GOOGLE_SEARCH_RETRIEVAL = "googleSearchRetrieval"
    ENTERPRISE_WEB_SEARCH = "enterpriseWebSearch"
    URL_CONTEXT = "url_context"
    CODE_EXECUTION = "code_execution"
    GOOGLE_MAPS = "googleMaps"
    COMPUTER_USE = "computerUse"


_SCHEMA_FIELDS = set(Schema.__annotations__)


def _remove_additional_properties(schema):
    """
    clean out 'additionalProperties = False'. Causes vertexai/gemini OpenAI API Schema errors - https://github.com/langchain-ai/langchainjs/issues/5240

    Relevant Issues: https://github.com/BerriAI/litellm/issues/6136, https://github.com/BerriAI/litellm/issues/6088
    """
    if isinstance(schema, dict):
        # Remove the 'additionalProperties' key if it exists and is set to False
        if "additionalProperties" in schema and schema["additionalProperties"] is False:
            del schema["additionalProperties"]

        # Recursively process all dictionary values
        for value in schema.values():
            _remove_additional_properties(value)

    elif isinstance(schema, list):
        # Recursively process all items in the list
        for item in schema:
            _remove_additional_properties(item)

    return schema


def _remove_strict_from_schema(schema):
    """
    Relevant Issues: https://github.com/BerriAI/litellm/issues/6136, https://github.com/BerriAI/litellm/issues/6088
    """
    if isinstance(schema, dict):
        # Remove the 'additionalProperties' key if it exists and is set to False
        if "strict" in schema:
            del schema["strict"]

        # Recursively process all dictionary values
        for value in schema.values():
            _remove_strict_from_schema(value)

    elif isinstance(schema, list):
        # Recursively process all items in the list
        for item in schema:
            _remove_strict_from_schema(item)

    return schema


def _remove_unsupported(schema: dict) -> None:
    """_remove_additional_properties and then _remove_strict_from_schema, in one pass."""
    pending: list = [schema]
    for node in pending:  # Visits the children appended below.
        if type(node) is dict:
            if node.get("additionalProperties") is False:
                del node["additionalProperties"]
            node.pop("strict", None)
            node = node.values()
        for child in node:
            if type(child) is dict or type(child) is list:
                pending.append(child)


def _estimate_json_bytes(obj: object) -> int:
    """Estimate the JSON-serialised byte size of ``obj`` without materialising
    JSON. Walks iteratively (no recursion stack risk).

    String length is read via ``len()`` (O(1) on Python ``str``) so a target
    containing a 100MB description costs ~one walk step, not a 100MB
    serialisation. Escape sequences are not counted exactly, so this is an
    approximation -- but always within a small constant factor of the real
    serialised size, which is what a schema-bomb budget needs.
    """
    total = 0
    stack: Final[list] = [obj]
    while stack:
        x = stack.pop()
        if isinstance(x, dict):
            total += 2  # `{}`
            for k, v in x.items():
                total += len(str(k)) + 4  # `"k":,`
                stack.append(v)
        elif isinstance(x, list):
            total += 2  # `[]`
            total += max(0, len(x) - 1)  # commas between items
            stack.extend(x)
        elif isinstance(x, str):
            total += len(x) + 2
        elif isinstance(x, bool):  # bool subclasses int -- check first
            total += 4 if x else 5
        elif x is None:
            total += 4
        elif isinstance(x, (int, float)):
            total += 24  # generous upper bound for stringified numbers
        else:
            total += 24
    return total


def unpack_defs(
    schema: dict,
    defs: dict,
    max_inlined_bytes: int | None = None,
) -> None:
    """Expand *all* ``$ref`` entries pointing into ``$defs`` / ``definitions``.

    This utility walks the entire schema tree (dicts and lists) so it naturally
    resolves references hidden under any keyword – ``items``, ``allOf``,
    ``anyOf``, ``oneOf``, ``additionalProperties``, etc.

    It mutates *schema* in-place and does **not** return anything.  The helper
    keeps memory overhead low by resolving nodes as it encounters them rather
    than materialising a fully dereferenced copy first.

    ``max_inlined_bytes`` caps the cumulative JSON-byte size of every target
    that has been inlined and is checked *before* each ``copy.deepcopy``, so
    an oversized expansion is rejected without first materialising it. A byte
    bound is the universal measure of expansion -- it simultaneously caps
    ref-count fan-out, node-count amplification, and scalar-byte amplification
    (a target containing a large string, ``const``, or ``enum`` entry).
    Defaults to ``None`` (unbounded) so existing callers are unaffected;
    raises ``ValueError`` on overflow.
    """

    import copy
    from collections import deque

    # Combine the defs handed down by the caller with defs/definitions found on
    # the current node.  Local keys shadow parent keys to match JSON-schema
    # scoping rules.
    root_defs: Final[dict] = {
        **defs,
        **schema.get("$defs", {}),
        **schema.get("definitions", {}),
    }

    # Use iterative approach with queue to avoid recursion
    # Each item in queue is (node, parent_container, key/index, active_defs, ref_chain)
    queue: Final[deque[tuple[object, dict | list | None, str | int | None, dict, set]]] = deque(
        [(schema, None, None, root_defs, set())]
    )
    inlined_bytes = 0

    while queue:
        node, parent, key, active_defs, ref_chain = queue.popleft()

        # ----------------------------- dict -----------------------------
        if isinstance(node, dict):
            # --- Case 1: this node *is* a reference ---
            if "$ref" in node:
                ref_name = node["$ref"].split("/")[-1]

                # Check for circular reference in the resolution chain
                if ref_name in ref_chain:
                    # Circular reference detected - leave as-is to prevent infinite recursion
                    continue

                target_schema = active_defs.get(ref_name)
                # Unknown reference – leave untouched
                if target_schema is None:
                    continue

                if max_inlined_bytes is not None:
                    inlined_bytes += _estimate_json_bytes(target_schema)
                    if inlined_bytes > max_inlined_bytes:
                        raise ValueError(
                            f"unpack_defs: inlined schema exceeded the "
                            f"{max_inlined_bytes:,}-byte budget. Refusing to "
                            f"deep-copy further to prevent schema-bomb "
                            f"resource exhaustion."
                        )

                # Merge defs from the target to capture nested definitions
                child_defs = {
                    **active_defs,
                    **target_schema.get("$defs", {}),
                    **target_schema.get("definitions", {}),
                }

                # Replace the reference with resolved copy
                resolved = copy.deepcopy(target_schema)
                if parent is not None and key is not None:
                    if (
                        isinstance(parent, dict)
                        and isinstance(key, str)
                        or isinstance(parent, list)
                        and isinstance(key, int)
                    ):
                        parent[key] = resolved
                else:
                    # This is the root schema itself
                    schema.clear()
                    schema.update(resolved)
                    resolved = schema

                # Add to ref chain to track circular references
                new_ref_chain = ref_chain.copy()
                new_ref_chain.add(ref_name)

                # Add resolved node to queue for further processing
                queue.append((resolved, parent, key, child_defs, new_ref_chain))
                continue

            # --- Case 2: regular dict – process its values ---
            # Update defs with any nested $defs/definitions present *here*.
            current_defs = {
                **active_defs,
                **node.get("$defs", {}),
                **node.get("definitions", {}),
            }

            # Add all dict values to queue
            for k, v in node.items():
                queue.append((v, node, k, current_defs, ref_chain))

        # ---------------------------- list ------------------------------
        elif isinstance(node, list):
            # Add all list items to queue
            for idx, item in enumerate(node):
                queue.append((item, node, idx, active_defs, ref_chain))


def _fix_enum_empty_strings(schema, depth=0):
    """Fix empty strings in enum values by replacing them with None. Gemini doesn't accept empty strings in enums."""
    if depth > DEFAULT_MAX_RECURSE_DEPTH:
        raise ValueError(f"Max depth of {DEFAULT_MAX_RECURSE_DEPTH} exceeded while processing schema.")

    if "enum" in schema and isinstance(schema["enum"], list):
        schema["enum"] = [None if value == "" else value for value in schema["enum"]]

    # Reuse existing recursion pattern from convert_anyof_null_to_nullable
    properties: Final = schema.get("properties", None)
    if properties is not None:
        for value in properties.values():
            _fix_enum_empty_strings(value, depth=depth + 1)

    items: Final = schema.get("items", None)
    if items is not None:
        _fix_enum_empty_strings(items, depth=depth + 1)


def _fix_enum_types(schema, depth=0):
    """Remove `enum` fields when the schema type is not string.

    Gemini / Vertex APIs only allow enums for string-typed fields. When an enum
    is present on a non-string typed property (or when `anyOf` types do not
    include a string type), remove the enum to avoid provider validation errors.
    """
    if depth > DEFAULT_MAX_RECURSE_DEPTH:
        raise ValueError(f"Max depth of {DEFAULT_MAX_RECURSE_DEPTH} exceeded while processing schema.")

    if not isinstance(schema, dict):
        return

    # If enum exists but type is not string (and anyOf doesn't include string), drop enum
    if "enum" in schema and isinstance(schema["enum"], list):
        schema_type: Final = schema.get("type")
        keep_enum = False
        if isinstance(schema_type, str) and schema_type.lower() == "string":
            keep_enum = True
        else:
            anyof = schema.get("anyOf")
            if isinstance(anyof, list):
                for item in anyof:
                    if isinstance(item, dict):
                        item_type = item.get("type")
                        if isinstance(item_type, str) and item_type.lower() == "string":
                            keep_enum = True
                            break

        if not keep_enum:
            schema.pop("enum", None)

    # Recurse into nested structures
    properties: Final = schema.get("properties", None)
    if properties is not None:
        for value in properties.values():
            _fix_enum_types(value, depth=depth + 1)

    items: Final = schema.get("items", None)
    if items is not None:
        _fix_enum_types(items, depth=depth + 1)

    anyof = schema.get("anyOf", None)
    if anyof is not None and isinstance(anyof, list):
        for item in anyof:
            if isinstance(item, dict):
                _fix_enum_types(item, depth=depth + 1)


def _build_vertex_schema(parameters: dict, add_property_ordering: bool = False, *, has_refs: bool = True):
    """
    This is a modified version of https://github.com/google-gemini/generative-ai-python/blob/8f77cc6ac99937cd3a81299ecf79608b91b06bbb/google/generativeai/types/content_types.py#L419

    Updates the input parameters, removing extraneous fields, adjusting types, unwinding $defs, and adding propertyOrdering if specified, returning the updated parameters.

    Parameters:
        parameters: dict - the json schema to build from
        add_property_ordering: bool - whether to add propertyOrdering to the schema. This is only applicable to schemas for structured outputs. See
          set_schema_property_ordering for more details.
        has_refs: bool - pass False only if no key is "$ref", "$defs" or "definitions". There is nothing to expand then.
    Returns:
        parameters: dict - the input parameters, modified in place
    """
    # Get valid fields from Schema TypedDict
    valid_schema_fields: Final = _SCHEMA_FIELDS

    defs: Final = parameters.pop("$defs", {})
    # Expand $ref references in parameters using the definitions
    # Note: We don't pre-flatten defs as that causes exponential memory growth
    # with circular references (see issue #19098). unpack_defs handles nested
    # refs recursively and correctly detects/skips circular references.
    if has_refs:
        unpack_defs(parameters, defs, max_inlined_bytes=10_000_000)

    # 5. Nullable fields:
    #     * https://github.com/pydantic/pydantic/issues/1270
    #     * https://stackoverflow.com/a/58841311
    #     * https://github.com/pydantic/pydantic/discussions/4872
    convert_anyof_null_to_nullable(parameters)

    _convert_schema_types(parameters)

    # Handle empty strings in enum values - Gemini doesn't accept empty strings in enums
    _fix_enum_empty_strings(parameters)

    # Remove enums for non-string typed fields (Gemini requires enum only on strings)
    _fix_enum_types(parameters)

    # Handle empty items objects
    process_items(parameters)
    add_object_type(parameters)
    # Postprocessing
    # Filter out fields that don't exist in Schema

    parameters = filter_schema_fields(parameters, valid_schema_fields)

    if add_property_ordering:
        set_schema_property_ordering(parameters)

    return parameters


def _filter_anyof_fields(schema_dict: dict[str, object]) -> dict[str, object]:
    """
    When anyof is present, only keep the anyof field and its contents - otherwise VertexAI will throw an error - https://github.com/BerriAI/litellm/issues/11164
    Filter out other fields in the same dict.

    E.g. {"anyOf": [{"type": "string"}, {"type": "null"}], "default": "test"} -> {"anyOf": [{"type": "string"}, {"type": "null"}]}

    Case 2: If additional metadata is present, try to keep it
    E.g. {"anyOf": [{"type": "string"}, {"type": "null"}], "default": "test", "title": "test"} -> {"anyOf": [{"type": "string", "title": "test"}, {"type": "null", "title": "test"}]}
    """
    title: Final = schema_dict.get("title", None)
    description: Final = schema_dict.get("description", None)

    if isinstance(schema_dict, dict) and schema_dict.get("anyOf"):
        any_of: Final = schema_dict["anyOf"]
        if (title or description) and isinstance(any_of, list) and all(isinstance(item, dict) for item in any_of):
            for item in any_of:
                if title:
                    item["title"] = title
                if description:
                    item["description"] = description
        return {"anyOf": any_of}
    return schema_dict


def process_items(schema, depth=0):
    if depth > DEFAULT_MAX_RECURSE_DEPTH:
        raise ValueError(
            f"Max depth of {DEFAULT_MAX_RECURSE_DEPTH} exceeded while processing schema. Please check the schema for excessive nesting."
        )
    if isinstance(schema, dict):
        # Vertex requires `items` whenever `type == "array"` (even inside anyOf).
        # Normalize: empty `items: {}` and missing-items both become {"type": "object"}.
        type_val: Final = schema.get("type")
        if isinstance(type_val, str) and type_val.lower() == "array" and schema.get("items", {}) == {}:
            schema["items"] = {"type": "object"}
        for value in schema.values():
            if type(value) is str:
                continue
            if isinstance(value, dict):
                process_items(value, depth + 1)
            elif isinstance(value, list):
                for item in value:
                    if isinstance(item, dict):
                        process_items(item, depth + 1)


def set_schema_property_ordering(schema: dict[str, object], depth: int = 0) -> dict[str, object]:
    """
    vertex ai and generativeai apis order output of fields alphabetically, unless you specify the order.
    python dicts retain order, so we just use that. Note that this field only applies to structured outputs, and not tools.
    Function tools are not afflicted by the same alphabetical ordering issue, (the order of keys returned seems to be arbitrary, up to the model)
    https://cloud.google.com/vertex-ai/docs/reference/rest/v1/projects.locations.cachedContents#Schema.FIELDS.property_ordering

    Args:
        schema: The schema dictionary to process
        depth: Current recursion depth to prevent infinite loops
    """
    if depth > DEFAULT_MAX_RECURSE_DEPTH:
        raise ValueError(
            f"Max depth of {DEFAULT_MAX_RECURSE_DEPTH} exceeded while processing schema. Please check the schema for excessive nesting."
        )

    if "properties" in schema and isinstance(schema["properties"], dict):
        # retain propertyOrdering as an escape hatch if user already specifies it
        if "propertyOrdering" not in schema:
            schema["propertyOrdering"] = [k for k, v in schema["properties"].items()]
        for v in schema["properties"].values():
            if isinstance(v, dict):
                set_schema_property_ordering(cast("dict[str, object]", v), depth + 1)  # cast-ok: JSON Schema child
    items: Final = schema.get("items")
    if isinstance(items, dict):
        set_schema_property_ordering(cast("dict[str, object]", items), depth + 1)  # cast-ok: JSON Schema child
    return schema


def filter_schema_fields(schema_dict: dict[str, object], valid_fields: set[str], processed=None) -> dict[str, object]:
    """
    Recursively filter a schema dictionary to keep only valid fields.
    """
    if processed is None:
        processed = set()

    # Handle circular references
    schema_id: Final = id(schema_dict)
    if schema_id in processed:
        return schema_dict
    processed.add(schema_id)

    if not isinstance(schema_dict, dict):
        return schema_dict

    result: Final = {}
    if schema_dict.get("anyOf"):
        schema_dict = _filter_anyof_fields(schema_dict)
    for key, value in schema_dict.items():
        if key not in valid_fields:
            continue

        if key == "properties" and isinstance(value, dict):
            result[key] = {k: filter_schema_fields(v, valid_fields, processed) for k, v in value.items()}
        elif key == "format":
            if value in {"enum", "date-time"}:
                result[key] = value
            else:
                continue
        elif key == "items" and isinstance(value, dict):
            result[key] = filter_schema_fields(value, valid_fields, processed)
        elif key == "anyOf" and isinstance(value, list):
            result[key] = [filter_schema_fields(item, valid_fields, processed) for item in value]
        else:
            result[key] = value

    return result


def convert_anyof_null_to_nullable(schema, depth=0):
    if depth > DEFAULT_MAX_RECURSE_DEPTH:
        raise ValueError(
            f"Max depth of {DEFAULT_MAX_RECURSE_DEPTH} exceeded while processing schema. Please check the schema for excessive nesting."
        )
    """ Converts null objects within anyOf by removing them and adding nullable to all remaining objects """
    anyof: Final = schema.get("anyOf", None)
    if anyof is not None:
        contains_null = False
        for atype in anyof:
            if isinstance(atype, dict) and atype.get("type") == "null":
                # remove null type
                anyof.remove(atype)
                contains_null = True
            elif "type" not in atype and len(atype) == 0:
                # Handle empty object case
                atype["type"] = "object"

        if len(anyof) == 0:
            # Edge case: response schema with only null type present is invalid in Vertex AI
            raise ValueError(
                "Invalid input: AnyOf schema with only null type is not supported. Please provide a non-null type."
            )

        if contains_null:
            # set all types to nullable following guidance found here: https://cloud.google.com/vertex-ai/generative-ai/docs/samples/generativeaionvertexai-gemini-controlled-generation-response-schema-3#generativeaionvertexai_gemini_controlled_generation_response_schema_3-python
            # Empty `items: {}` on array branches is left in place; downstream
            # process_items() converts it to {"type": "object"}, which Vertex
            # requires whenever type == "array" (even inside anyOf).
            for atype in anyof:
                atype["nullable"] = True

    properties: Final = schema.get("properties", None)
    if properties is not None:
        for value in properties.values():
            convert_anyof_null_to_nullable(value, depth=depth + 1)

    items: Final = schema.get("items", None)
    if items is not None:
        convert_anyof_null_to_nullable(items, depth=depth + 1)


def add_object_type(schema):
    # Gemini requires all function parameters to be type OBJECT
    # Handle case where schema has no properties and no type (e.g. tools with no arguments)
    if "type" not in schema and "anyOf" not in schema and "oneOf" not in schema and "allOf" not in schema:
        schema["type"] = "object"

    properties: Final = schema.get("properties", None)
    if properties is not None:
        if "required" in schema and schema["required"] is None:
            schema.pop("required", None)
        # Gemini doesn't accept empty properties for object types
        # If properties is empty, remove it but keep type as object
        if not properties:
            schema.pop("properties", None)
            schema.pop("required", None)
            schema["type"] = "object"
        else:
            schema["type"] = "object"
            for value in properties.values():
                add_object_type(value)

    items: Final = schema.get("items", None)
    if items is not None:
        add_object_type(items)

    for key in ["anyOf", "oneOf", "allOf"]:
        values = schema.get(key, None)
        if values is not None and isinstance(values, list):
            for value in values:
                if isinstance(value, dict):
                    add_object_type(value)


def _convert_schema_types(schema, depth=0):
    """
    Convert type arrays and lowercase types for Vertex AI compatibility.

    Transforms OpenAI-style schemas to Vertex AI format by converting type arrays
    like ["string", "number"] to anyOf format and converting all types to uppercase.
    """
    if depth > DEFAULT_MAX_RECURSE_DEPTH:
        raise ValueError(
            f"Max depth of {DEFAULT_MAX_RECURSE_DEPTH} exceeded while processing schema. Please check the schema for excessive nesting."
        )

    if not isinstance(schema, dict):
        return

    # Handle type field
    if "type" in schema:
        type_val: Final = schema["type"]
        if isinstance(type_val, list) and len(type_val) > 1:
            # Convert type arrays to anyOf format
            # Fields that are specific to object/array types and should move into anyOf
            type_specific_fields: Final = {
                "properties",
                "required",
                "additionalProperties",
                "items",
                "minItems",
                "maxItems",
                "minProperties",
                "maxProperties",
            }

            any_of: Final[list[dict[str, object]]] = []
            for t in type_val:
                if not isinstance(t, str):
                    continue
                if t == "null":
                    # Keep null entry minimal so we can strip it later.
                    any_of.append({"type": "null"})
                    continue

                # For object/array types, include type-specific fields
                if t in ("object", "array"):
                    item_schema: dict[str, object] = {"type": t}
                    # Move type-specific fields into this anyOf item
                    for field in type_specific_fields:
                        if field in schema:
                            item_schema[field] = deepcopy(schema[field])
                    any_of.append(item_schema)
                else:
                    # For primitive types, only include the type
                    any_of.append({"type": t})

            # Remove type-specific fields from parent if we moved them into anyOf
            has_object_or_array: Final = any(t in ("object", "array") for t in type_val if isinstance(t, str))
            if has_object_or_array:
                for field in type_specific_fields:
                    schema.pop(field, None)

            schema["anyOf"] = any_of
            schema.pop("type")
        elif isinstance(type_val, list) and len(type_val) == 1:
            schema["type"] = type_val[0]
        elif isinstance(type_val, str):
            schema["type"] = type_val

    # Recursively process nested properties, items, and anyOf
    for key in ["properties", "items", "anyOf"]:
        if key in schema:
            value = schema[key]
            if key == "properties" and isinstance(value, dict):
                for prop_schema in value.values():
                    _convert_schema_types(prop_schema, depth + 1)
            elif key == "items":
                _convert_schema_types(value, depth + 1)
            elif key == "anyOf" and isinstance(value, list):
                for anyof_schema in value:
                    _convert_schema_types(anyof_schema, depth + 1)


class _ConvertedSchemas:
    """Converted tool schemas, bounded by their total size. Agents resend the same tools with every turn.

    Keys and values are marshal bytes, so nothing a request holds is shared with another one.
    """

    def __init__(self, max_bytes: int, max_entry_bytes: int) -> None:
        self.max_bytes = max_bytes
        self.max_entry_bytes = max_entry_bytes
        self.size = 0
        self._entries: OrderedDict[bytes, bytes] = OrderedDict()
        self._lock = Lock()

    def __len__(self) -> int:
        return len(self._entries)

    def get(self, key: bytes) -> bytes | None:
        with self._lock:
            value = self._entries.get(key)
            if value is not None:
                self._entries.move_to_end(key)
            return value

    def put(self, key: bytes, value: bytes) -> None:
        size = len(key) + len(value)
        if size > self.max_entry_bytes:
            return
        with self._lock:
            if key in self._entries:
                return
            self._entries[key] = value
            self.size += size
            while self.size > self.max_bytes:
                old, converted = self._entries.popitem(last=False)
                self.size -= len(old) + len(converted)

    def clear(self) -> None:
        with self._lock:
            self._entries.clear()
            self.size = 0


_converted = _ConvertedSchemas(max_bytes=8 * 1024 * 1024, max_entry_bytes=256 * 1024)


def _convert_parameters(parameters: dict) -> dict:
    """What _map_function does to one function's schema, leaving the caller's schema intact."""
    key = exact_key(parameters)
    if key is None:  # Nested too deeply, or not plain JSON data.
        schema = _remove_strict_from_schema(_remove_additional_properties(deepcopy(parameters)))
        return _build_vertex_schema(schema)
    if (known := _converted.get(key)) is not None:
        return marshal.loads(known)
    schema = marshal.loads(key)
    # Key names appear in the bytes as they are. A name that is absent leaves its step nothing to do.
    if b"additionalProperties" in key or b"strict" in key:
        _remove_unsupported(schema)
    schema = _build_vertex_schema(
        schema, has_refs=b"$ref" in key or b"$defs" in key or b"definitions" in key,
    )
    if (converted := exact_key(schema)) is not None:
        _converted.put(key, converted)
    return schema


def convert_functions(tools: list[dict]) -> list[dict] | None:
    """Convert a list that holds only function tools, as ToolMapper does, without copying it.

    Returns None if a field has an unexpected type. ToolMapper handles that list.
    """
    declarations = []
    for tool in tools:
        function = tool["function"]
        if type(function) is not dict or type(function["name"]) is not str:
            return None
        declaration = {"name": function["name"]}
        description, parameters = function.get("description"), function.get("parameters")
        if description is not None:
            if type(description) is not str:
                return None
            declaration["description"] = description
        if type(parameters) is dict:
            declaration["parameters"] = _convert_parameters(parameters)
        elif parameters is not None:
            if type(parameters) is not str:
                return None
            declaration["parameters"] = parameters or {"type": "object"}
        declarations.append(declaration)
    return [{"function_declarations": declarations}]


class ToolMapper:
    def _transform_computer_use_config(self, computer_use_config: dict) -> dict:
        """
        Transform Computer Use configuration to Gemini API format.

        Args:
            computer_use_config: The computer use configuration from LiteLLM

        Returns:
            Transformed computer use configuration for Gemini API
        """
        transformed_config: Final = {}

        # Transform environment values if needed
        if "environment" in computer_use_config:
            env_value: Final = computer_use_config["environment"]
            if env_value == "browser":
                transformed_config["environment"] = "ENVIRONMENT_BROWSER"
            elif env_value == "unspecified":
                transformed_config["environment"] = "ENVIRONMENT_UNSPECIFIED"
            elif env_value in ["ENVIRONMENT_BROWSER", "ENVIRONMENT_UNSPECIFIED"]:
                # Already in correct format
                transformed_config["environment"] = env_value
            else:
                verbose_logger.info(
                    "Invalid environment value for computer_use: %s. Supported: 'browser', 'unspecified', 'ENVIRONMENT_BROWSER', 'ENVIRONMENT_UNSPECIFIED'",
                    env_value,
                )

        # Transform excluded_predefined_functions to camelCase
        if "excluded_predefined_functions" in computer_use_config:
            transformed_config["excludedPredefinedFunctions"] = computer_use_config["excluded_predefined_functions"]
        elif "excludedPredefinedFunctions" in computer_use_config:
            transformed_config["excludedPredefinedFunctions"] = computer_use_config["excludedPredefinedFunctions"]

        return transformed_config


    def _extract_google_maps_retrieval_config(self, google_maps_config: dict) -> tuple[dict, dict | None]:
        """
        Extract location configuration from googleMaps tool for Vertex AI toolConfig.

        Supports two interface styles:
        1. Nested (recommended): {"enableWidget": "...", "retrievalConfig": {"latitude": ..., "longitude": ...}}
        2. Flat (backward compat): {"enableWidget": "...", "latitude": ..., "longitude": ...}

        Args:
            google_maps_config: The googleMaps tool configuration from LiteLLM

        Returns:
            Tuple of (cleaned_google_maps_config, retrieval_config):
                - cleaned_google_maps_config: googleMaps config without location fields
                - retrieval_config: Location config for toolConfig.retrievalConfig or None
        """
        retrieval_config = None
        latitude: Final = google_maps_config.get("latitude")
        longitude: Final = google_maps_config.get("longitude")
        language_code: Final = google_maps_config.get("languageCode")

        if latitude is not None and longitude is not None:
            retrieval_config = {
                "latLng": {
                    "latitude": latitude,
                    "longitude": longitude,
                }
            }
            if language_code is not None:
                retrieval_config["languageCode"] = language_code

        # Remove location fields from tool definition
        cleaned_config: Final = {
            k: v for k, v in google_maps_config.items() if k not in ["latitude", "longitude", "languageCode"]
        }

        return cleaned_config, retrieval_config


    def get_tool_value(self, tool: dict, tool_name: str) -> dict | None:
        """
        Helper function to get tool value handling both camelCase and underscore_case variants

        Args:
            tool (dict): The tool dictionary
            tool_name (str): The base tool name (e.g. "codeExecution")

        Returns:
            Optional[dict]: The tool value if found, None otherwise
        """
        # Convert camelCase to underscore_case
        underscore_name: Final = "".join(["_" + c.lower() if c.isupper() else c for c in tool_name]).lstrip("_")
        # Try both camelCase and underscore_case variants

        if tool.get(tool_name) is not None:
            return tool.get(tool_name)
        elif tool.get(underscore_name) is not None:
            return tool.get(underscore_name)
        else:
            return None


    @staticmethod
    def _resolve_search_tool_conflict(
        gtool_func_declarations: list,
        googleSearch: dict | None,
        googleSearchRetrieval: dict | None,
        enterpriseWebSearch: dict | None,
        urlContext: dict | None,
        optional_params: dict,
    ) -> tuple:
        """
        Resolve Vertex AI constraint: multiple Tool objects in a request must
        ALL be search tools. When function declarations are mixed with search
        tools, drop search tools to avoid 400 error.

        Skip when include_server_side_tool_invocations is enabled (Gemini 3+
        supports tool combination natively).

        Note: code_execution, computerUse, and googleMaps are NOT search tools
        and CAN coexist with function declarations, so they are preserved.

        Ref: https://github.com/BerriAI/litellm/issues/23337

        Returns:
            tuple of (googleSearch, googleSearchRetrieval, enterpriseWebSearch, urlContext)
        """
        has_search_tools: Final = any(
            v is not None
            for v in [
                googleSearch,
                googleSearchRetrieval,
                enterpriseWebSearch,
                urlContext,
            ]
        )
        server_side_tool_invocations: Final = optional_params.get("include_server_side_tool_invocations", False)
        if gtool_func_declarations and has_search_tools and not server_side_tool_invocations:
            verbose_logger.warning(
                "Vertex AI does not support mixing function declarations with "
                "search tools (googleSearch, enterpriseWebSearch, urlContext, "
                "googleSearchRetrieval) in the same request. Dropping search "
                "tools and keeping function declarations. To use search tools, "
                "send a request without function calling tools."
            )
            googleSearch = None
            googleSearchRetrieval = None
            enterpriseWebSearch = None
            urlContext = None

        return googleSearch, googleSearchRetrieval, enterpriseWebSearch, urlContext


    def _map_function(self, value: list[dict], optional_params: dict) -> list[dict]:
        """
        Map OpenAI-style tools/functions to Vertex AI format.

        Args:
            value: List of tool definitions
            optional_params: Request-scoped parameters to store retrieval config

        Returns:
            List of mapped tools in Vertex AI format

        Side effects:
            May add 'toolConfig' with 'retrievalConfig' to optional_params if
            googleMaps tools contain location data
        """
        gtool_func_declarations: Final = []
        googleSearch: dict | None = None
        googleSearchRetrieval: dict | None = None
        enterpriseWebSearch: dict | None = None
        urlContext: dict | None = None
        code_execution: dict | None = None
        googleMaps: dict | None = None
        google_maps_retrieval_config: dict | None = None
        computerUse: dict | None = None
        # remove 'additionalProperties' from tools
        value = _remove_additional_properties(value)
        # remove 'strict' from tools
        value = _remove_strict_from_schema(value)

        for tool in value:
            openai_function_object: dict | None = None
            if "function" in tool:  # tools list
                _openai_function_object = dict(**tool["function"])

                if (
                    "parameters" in _openai_function_object
                    and _openai_function_object["parameters"] is not None
                    and isinstance(_openai_function_object["parameters"], dict)
                ):  # OPENAI accepts JSON Schema, Google accepts OpenAPI schema.
                    _openai_function_object["parameters"] = _build_vertex_schema(_openai_function_object["parameters"])

                openai_function_object = _openai_function_object

            elif "name" in tool:  # functions list
                openai_function_object = dict(**tool)

            if "type" in tool and tool["type"] == "computer_use":
                computer_use_config = {k: v for k, v in tool.items() if k != "type"}
                tool = {VertexToolName.COMPUTER_USE.value: computer_use_config}
            # Handle OpenAI-style web_search and web_search_preview tools
            # Transform them to Gemini's googleSearch tool
            elif "type" in tool and tool["type"] in (
                "web_search",
                "web_search_preview",
            ):
                verbose_logger.info("Gemini: Transforming OpenAI-style '%s' tool to googleSearch", tool["type"])
                tool = {VertexToolName.GOOGLE_SEARCH.value: {}}
            # Handle tools with 'type' field (OpenAI spec compliance) Ignore this field -> https://github.com/BerriAI/litellm/issues/14644#issuecomment-3342061838
            elif "type" in tool:
                tool = {k: tool[k] for k in tool if k != "type"}
            tool_name = next(iter(tool.keys())) if len(tool.keys()) == 1 else None
            if tool_name and (
                tool_name == "codeExecution" or tool_name == VertexToolName.CODE_EXECUTION.value
            ):  # code_execution maintained for backwards compatibility
                code_execution = self.get_tool_value(tool, "codeExecution")
            elif tool_name and (tool_name == VertexToolName.GOOGLE_SEARCH.value or tool_name == "google_search"):
                googleSearch = self.get_tool_value(tool, tool_name)
            elif tool_name and (
                tool_name == VertexToolName.GOOGLE_SEARCH_RETRIEVAL.value or tool_name == "google_search_retrieval"
            ):
                googleSearchRetrieval = self.get_tool_value(tool, tool_name)
            elif tool_name and (
                tool_name == VertexToolName.ENTERPRISE_WEB_SEARCH.value or tool_name == "enterprise_web_search"
            ):
                enterpriseWebSearch = self.get_tool_value(tool, tool_name)
            elif tool_name and (tool_name == VertexToolName.URL_CONTEXT.value or tool_name == "urlContext"):
                urlContext = self.get_tool_value(tool, tool_name)
            elif tool_name and (tool_name == VertexToolName.GOOGLE_MAPS.value or tool_name == "google_maps"):
                google_maps_value = self.get_tool_value(tool, VertexToolName.GOOGLE_MAPS.value)

                # Extract and transform location configuration for toolConfig
                if google_maps_value is not None:
                    (
                        googleMaps,
                        google_maps_retrieval_config,
                    ) = self._extract_google_maps_retrieval_config(google_maps_config=google_maps_value)
            elif tool_name and (tool_name == VertexToolName.COMPUTER_USE.value or tool_name == "computer_use"):
                computer_use_value = self.get_tool_value(tool, VertexToolName.COMPUTER_USE.value)

                # Transform Computer Use configuration to Gemini API format
                if computer_use_value is not None:
                    computerUse = self._transform_computer_use_config(computer_use_config=computer_use_value)
                else:
                    # Empty config - Gemini will use defaults
                    computerUse = {}
            elif openai_function_object is not None:
                gtool_func_declaration = {
                    "name": openai_function_object["name"],
                }
                _description = openai_function_object.get("description", None)
                _parameters = openai_function_object.get("parameters", None)
                if isinstance(_parameters, str) and len(_parameters) == 0:
                    _parameters = {
                        "type": "object",
                    }
                if _description is not None:
                    gtool_func_declaration["description"] = _description
                if _parameters is not None:
                    gtool_func_declaration["parameters"] = _parameters
                gtool_func_declarations.append(gtool_func_declaration)
            else:
                # assume it's a provider-specific param
                verbose_logger.warning(
                    "Invalid tool={}. Use `litellm.set_verbose` or `litellm --detailed_debug` to see raw request."
                )

        # Build list of Tool objects - each Tool should contain exactly one type
        # per Vertex AI API spec: "A Tool object should contain exactly one type of Tool"
        _tools_list: Final[list[dict]] = []

        (
            googleSearch,
            googleSearchRetrieval,
            enterpriseWebSearch,
            urlContext,
        ) = self._resolve_search_tool_conflict(
            gtool_func_declarations=gtool_func_declarations,
            googleSearch=googleSearch,
            googleSearchRetrieval=googleSearchRetrieval,
            enterpriseWebSearch=enterpriseWebSearch,
            urlContext=urlContext,
            optional_params=optional_params,
        )

        # Function declarations can be grouped together in one Tool
        if gtool_func_declarations:
            func_tool: Final = {}
            func_tool["function_declarations"] = gtool_func_declarations
            _tools_list.append(func_tool)

        # Each special tool type must be in its own Tool object
        if googleSearch is not None:
            search_tool: Final = {}
            search_tool[VertexToolName.GOOGLE_SEARCH.value] = googleSearch
            _tools_list.append(search_tool)
        if googleSearchRetrieval is not None:
            retrieval_tool: Final = {}
            retrieval_tool[VertexToolName.GOOGLE_SEARCH_RETRIEVAL.value] = googleSearchRetrieval
            _tools_list.append(retrieval_tool)
        if enterpriseWebSearch is not None:
            enterprise_tool: Final = {}
            enterprise_tool[VertexToolName.ENTERPRISE_WEB_SEARCH.value] = enterpriseWebSearch
            _tools_list.append(enterprise_tool)
        if code_execution is not None:
            code_tool: Final = {}
            code_tool[VertexToolName.CODE_EXECUTION.value] = code_execution
            _tools_list.append(code_tool)
        if urlContext is not None:
            url_tool: Final = {}
            url_tool[VertexToolName.URL_CONTEXT.value] = urlContext
            _tools_list.append(url_tool)
        if googleMaps is not None:
            maps_tool: Final = {}
            maps_tool[VertexToolName.GOOGLE_MAPS.value] = googleMaps
            _tools_list.append(maps_tool)
        if computerUse is not None:
            computer_tool: Final = {}
            computer_tool[VertexToolName.COMPUTER_USE.value] = computerUse
            _tools_list.append(computer_tool)

        # Add retrieval config to toolConfig if googleMaps has location data
        if google_maps_retrieval_config is not None:
            if "toolConfig" not in optional_params:
                optional_params["toolConfig"] = {}
            optional_params["toolConfig"]["retrievalConfig"] = google_maps_retrieval_config

        return _tools_list
