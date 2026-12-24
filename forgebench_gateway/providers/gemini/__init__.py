"""Gemini transformations shared by AI Studio and Vertex. No network or SDK imports."""

from copy import deepcopy

from ._tools import ToolMapper

_mapper = ToolMapper()


def translate_tools(tools: list[dict], options: dict) -> list[dict]:
    """Keep caller tools intact for retries. Maps may add retrievalConfig to request-local options."""
    return _mapper._map_function(deepcopy(tools), options)
