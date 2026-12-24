"""Native Gemini Developer API chat, using the provider transport for both response modes."""

import json
import re
from typing import Any

import httpx

from ...gateway_core.errors import GatewayError, UnusableReply
from ...gateway_core.results import GatewayCompletion, GatewayStream, OwnedStream
from .. import errors, transport
from .request import (
    _ALLOWED,
    _DEVELOPER_LATEST,
    _GEMMA_2,
    _is_modern,
    gemini_request,
)
from .response import gemini_response
from .stream import GeminiStream
from ..usage import valid_gemini_text_usage

_ORIGIN = "https://generativelanguage.googleapis.com"
_MODEL = re.compile(r"gemini-(?:2\.5|3(?:\.[0-9]+)?)-[a-zA-Z0-9][a-zA-Z0-9_.-]*")


def _url(model: str, stream: bool, *, use_beta: bool = False) -> str:
    # Match LiteLLM 1.105.1 llms/vertex_ai/common_utils.py::_get_gemini_url.
    # Accept only a bare model ID, never a caller-supplied path, query or origin.
    if not isinstance(model, str) or (
        model != "gemini-robotics-er-2-preview"
        and model not in _DEVELOPER_LATEST
        and model not in _GEMMA_2
        and not _MODEL.fullmatch(model)
    ):
        raise GatewayError(400, "Unsupported Gemini model ID")
    version = "v1alpha" if _is_modern(model) and not use_beta else "v1beta"
    method = "streamGenerateContent?alt=sse" if stream else "generateContent"
    return f"{_ORIGIN}/{version}/models/{model}:{method}"


def _encode(
    body: dict[str, Any], model: str, stream: bool, *, inline_png: str | None = None, direct: bool = False,
) -> bytes:
    if body.keys() - _ALLOWED:
        raise GatewayError(400, "Unsupported Gemini request fields")
    options = body.get("stream_options")
    if options is not None and (
        not stream
        or not isinstance(options, dict)
        or options.keys() - {"include_usage"}
        or type(options.get("include_usage", True)) is not bool
    ):
        raise GatewayError(400, "Unsupported Gemini stream options")
    parallel = body.get("parallel_tool_calls", True)
    tools = body.get("tools")
    if type(parallel) is not bool or (
        tools is not None
        and (not isinstance(tools, list) or (not parallel and len(tools) > 1))
    ):
        raise GatewayError(400, "Unsupported Gemini tool options")
    if "max_tokens" in body and "max_completion_tokens" in body:
        raise GatewayError(400, "Conflicting token limits")
    try:
        request = gemini_request(body, model, direct=direct)
        if inline_png is not None:
            # LiteLLM 1.105.1 vertex_ai/gemini/transformation.py
            # _process_gemini_media (see LICENSE.litellm).
            (turn,) = request["contents"]
            turn["parts"].append({"inline_data": {"data": inline_png, "mime_type": "image/png"}})
        return json.dumps(
            request, allow_nan=False, ensure_ascii=False, separators=(",", ":")
        ).encode()
    except (TypeError, ValueError, RecursionError) as exc:
        raise GatewayError(400, "Invalid or unsupported Gemini chat request") from exc


def _decode(raw: bytes, alias: str, key: str, *, require_usage=False) -> dict[str, Any]:
    try:
        data = json.loads(raw)
        if not isinstance(data, dict):
            raise TypeError
        if "error" in data:
            error = data["error"]
            if not isinstance(error, dict):
                raise errors.stream_error(502, "Invalid Gemini response")
            code = error.get("code")
            status = code if type(code) is int and 400 <= code <= 599 else 502
            detail = errors.mask(str(error.get("message") or "Gemini error"), (key,))
            raise GatewayError(status, detail, upstream=True)
        if require_usage and not valid_gemini_text_usage(data.get("usageMetadata")):
            raise UnusableReply("Invalid Gemini usage")
        result = gemini_response(data, alias)
        if not result["choices"]:
            raise ValueError
    except (TypeError, ValueError, KeyError, AttributeError, RecursionError) as exc:
        raise UnusableReply("Invalid Gemini response") from exc
    result["model"] = alias
    return result


async def send_chat(
    body: dict[str, Any],
    *,
    model: str,
    key: str,
    timeout: float,
) -> GatewayCompletion | GatewayStream:
    """Return a gateway result for an already admitted request. The key travels only in a header."""
    if (
        not isinstance(body, dict)
        or not isinstance(body.get("model"), str)
        or not body["model"].strip()
    ):
        raise GatewayError(400, "Expected Gemini model alias")
    alias = body["model"]
    stream = body.get("stream", False)
    if type(stream) is not bool:
        raise GatewayError(400, "Expected boolean stream flag")
    return await _send(alias, model, key, stream, timeout, _encode(body, model, stream, direct=True))


async def _chunks_with_usage(opened, translator, key):
    """The failover reader rejects the complete chunk containing an error.
    Deliver any validated usage separately so partial settlement sees it.
    """
    try:
        async for chunk in opened:
            if translator.failure_frame:
                yield chunk.removesuffix(translator.failure_frame)
                yield translator.failure_frame
                return
            yield chunk
    except httpx.HTTPError as exc:
        if usage := translator._usage_chunk():
            yield usage
        raise errors.transport_error(exc, secrets=(key,)) from exc
    finally:
        await opened.aclose()


async def _send(
    alias, model, key, stream, timeout, content, *, require_usage=False, use_beta=False
):
    url = _url(model, stream, use_beta=use_beta)
    if not isinstance(key, str) or not re.fullmatch(r"[!-~]+", key):
        raise GatewayError(400, "Invalid Gemini credential")
    headers = {
        "x-goog-api-key": key,
        "content-type": "application/json",
        "accept": "text/event-stream" if stream else "application/json",
    }
    return await _send_encoded(alias, model, key, stream, timeout, content, url, headers,
                               require_usage=require_usage)


async def _send_encoded(alias, model, key, stream, timeout, content, url, headers, *, require_usage):
    if stream:
        translator = GeminiStream(
            model, alias=alias, secrets=(key,), require_usage=require_usage
        )
        opened = await transport.open_stream(
            url,
            headers=headers,
            content=content,
            timeout=timeout,
            secrets=(key,),
            translate=translator,
        )
        return GatewayStream(
            chunks=OwnedStream(_chunks_with_usage(opened, translator, key), opened)
            if require_usage
            else opened,
            served_model=alias,
            retry_count=0,
            fallback_count=0,
            headers=dict(opened.response.headers),
        )
    response = await transport.send(
        url, headers=headers, content=content, timeout=timeout, secrets=(key,)
    )
    return GatewayCompletion(
        body=_decode(response.content, alias, key, require_usage=require_usage),
        served_model=alias,
        retry_count=0,
        fallback_count=0,
        headers=dict(response.headers),
    )
