"""Gemini transformations shared by AI Studio and Vertex. No network or SDK imports."""

from copy import deepcopy

from ._tools import ToolMapper, convert_functions

_mapper = ToolMapper()


def translate_tools(tools: list[dict], options: dict) -> list[dict]:
    """Keep caller tools intact for retries. Maps may add retrievalConfig to request-local options."""
    return _mapper._map_function(deepcopy(tools), options)


def translate_functions(tools: list[dict]) -> list[dict]:
    """translate_tools for a nonempty list whose entries all have type "function"."""
    converted = convert_functions(tools)
    return translate_tools(tools, {}) if converted is None else converted
