"""Direct Anthropic Messages and token counting for already routed requests.

An invalid thinking signature allows one retry within the original deadline
when retries are enabled.
Routing and model eligibility stay with the caller.
"""

from __future__ import annotations

import asyncio
import json
import re
from collections.abc import Callable, Mapping
from dataclasses import replace
from typing import Any

from ..gateway_core.errors import GatewayError, NativeHTTPError
from ..gateway_core.results import PATH_MESSAGES, PassthroughResult
from . import errors, transport
from .dispatch import Dispatch
from .request_json import decode_request, unique_members
from .request_json import encode_request as _encode
from .usage import decode_usage_response
from ..sse_frame import split_events

API_BASE = "https://api.anthropic.com"
DEFAULT_VERSION = "2023-06-01"
_OAUTH_PREFIX = "sk-ant-oat"
_SEARCH_TOOLS = ("tool_search_tool_regex_20251119", "tool_search_tool_bm25_20251119")
_TOOL_USE_ID = re.compile(r"[A-Za-z0-9_-]+")


def _valid_tool_use_id(value: Any) -> bool:
    return not isinstance(value, str) or (_TOOL_USE_ID.fullmatch(value) is not None and "__thought__" not in value)


def _without_blocks(messages: list[Any], drop: Callable[[Any], bool]) -> list[Any]:
    """``messages`` without the content blocks ``drop`` matches; a message left with no content is omitted."""
    out = []
    for message in messages:
        content = message.get("content") if isinstance(message, dict) else None
        if not isinstance(content, list):
            out.append(message)
            continue
        kept = [block for block in content if not drop(block)]
        if len(kept) == len(content):
            out.append(message)
        elif kept:
            out.append({**message, "content": kept})
    return out


def _thinking_block(block: Any) -> bool:
    return isinstance(block, dict) and block.get("type") in ("thinking", "redacted_thinking")


def _invalid_thinking(exc: GatewayError) -> bool:
    """Anthropic refused a replayed thinking block (another deployment's signature, or one with no text)."""
    text = str(exc.detail or "").lower()
    return exc.status_code == 400 and "thinking" in text and ("signature" in text or "must contain thinking" in text)


def _headers(
    client_headers: Mapping[str, str], key: str | None = None, *, messages_body: Mapping[str, Any] | None = None,
) -> dict[str, str]:
    lowered = {str(k).lower(): str(v) for k, v in client_headers.items()}
    headers = {
        "anthropic-version": lowered.get("anthropic-version") or DEFAULT_VERSION,
        "content-type": "application/json",
    }
    if key is not None:
        headers["x-api-key"] = key
    betas = {beta.strip() for beta in lowered.get("anthropic-beta", "").split(",") if beta.strip()}
    if messages_body is not None:
        config = messages_body.get("output_config")
        if messages_body.get("output_format") is not None or (
            isinstance(config, dict) and config.get("format") is not None
        ):
            betas.add("structured-outputs-2025-11-13")
        context = messages_body.get("context_management")
        edits = context.get("edits") if isinstance(context, dict) else None
        if isinstance(edits, list):
            for edit in edits:
                if isinstance(edit, dict):
                    betas.add(
                        "compact-2026-01-12" if edit.get("type") == "compact_20260112"
                        else "context-management-2025-06-27"
                    )
        messages = messages_body.get("messages")
        if isinstance(messages, list) and any(
            isinstance(message, dict) and "output_config" in message for message in messages
        ):
            betas.add("per-turn-control-2026-07-01")
        tools = messages_body.get("tools")
        if isinstance(tools, list) and any(
            isinstance(tool, dict) and tool.get("type") == "advisor_20260301" for tool in tools
        ):
            betas.add("advisor-tool-2026-03-01")
        if isinstance(tools, list) and any(
            isinstance(tool, dict) and tool.get("type") in _SEARCH_TOOLS for tool in tools
        ):
            betas.add("advanced-tool-use-2025-11-20")
    if betas:
        headers["anthropic-beta"] = ",".join(sorted(betas))
    return headers


_SSE_FIELDS = re.compile(r"^(?:data:|[^\n]+)", re.MULTILINE)
_SSE_EVENT = re.compile(rb"^event: ?([^\r\n]*)", re.MULTILINE)
_JSON_SPACE = re.compile(r"[ \t\r\n]*")
_JSON = json.JSONDecoder(object_pairs_hook=unique_members)


def _member_start(data: str, start: int, name: str) -> int:
    """Locate a member in a JSON object that has already been validated."""
    pos = _JSON_SPACE.match(data, start + 1).end()
    while True:
        key, end = _JSON.raw_decode(data, pos)
        value = _JSON_SPACE.match(data, _JSON_SPACE.match(data, end).end() + 1).end()
        if key == name:
            return value
        _, end = _JSON.raw_decode(data, value)
        pos = _JSON_SPACE.match(data, _JSON_SPACE.match(data, end).end() + 1).end()


def _alias_start(raw: bytes, model: str) -> bytes | None:
    if b"message_start" not in raw and b"\\u" not in raw:
        return None
    names = _SSE_EVENT.findall(raw)
    if names and names[-1] not in (b"", b"message", b"message_start"):
        return None
    text = raw.decode("utf-8", errors="surrogateescape")
    # Mask SSE fields in place so the JSON value's span also indexes the
    # original text, including when the JSON spans several data lines.
    data = _SSE_FIELDS.sub(lambda field: " " * len(field[0]), text)
    try:
        event = _JSON.decode(data)
    except (ValueError, RecursionError):
        return None
    if not isinstance(event, dict) or event.get("type") != "message_start":
        return None
    message = event.get("message")
    if not isinstance(message, dict) or not isinstance(message.get("model"), str) or message["model"] == model:
        return raw
    message_start = _member_start(data, _JSON_SPACE.match(data).end(), "message")
    start = _member_start(data, message_start, "model")
    _, end = _JSON.raw_decode(data, start)
    return (text[:start] + json.dumps(model, ensure_ascii=False) + text[end:]).encode(
        "utf-8", errors="surrogateescape"
    )


class _MessageAlias:
    """Restore the caller's alias in the opening event, then relay the stream directly."""

    def __init__(self, model: str) -> None:
        self.model = model
        self.pending: bytearray | None = bytearray()

    def feed(self, chunk: bytes) -> bytes:
        if self.pending is None:
            return chunk
        tail = self.pending
        frames = split_events(tail, chunk)
        for frame in frames:
            updated = _alias_start(frame.raw, self.model)
            if updated is not None:
                frame.raw = updated
                break
        else:
            # Never hold a large or unframed response waiting for message_start.
            if len(tail) <= 65536:
                return b"".join(frame.raw for frame in frames)
        self.pending = None
        return b"".join([*(frame.raw for frame in frames), tail])

    def finish(self) -> bytes:
        tail, self.pending = self.pending, None
        return bytes(tail) if tail else b""


class AnthropicMessagesSender:
    """Optionally restore the client model alias in streamed events."""

    def __init__(self, base_url: str = API_BASE, *, alias_stream_model: bool = False) -> None:
        self.base_url = base_url.rstrip("/")
        self.alias_stream_model = alias_stream_model

    def compose(self, path: str, upstream: Mapping[str, Any], *, client_headers: Mapping[str, str]) -> Dispatch:
        headers = _headers(client_headers, messages_body=upstream if path == PATH_MESSAGES else None)
        return Dispatch(f"{self.base_url}{path}", tuple(headers.items()), _encode(upstream), upstream.get("model"))

    def compose_encoded(
        self, path: str, content: bytes, model: str | None, *, client_headers: Mapping[str, str],
    ) -> Dispatch:
        """Only for a body with no feature that needs a beta header."""
        return Dispatch(f"{self.base_url}{path}", tuple(_headers(client_headers).items()), content, model)

    async def send_messages(
        self, path: str, upstream: Mapping[str, Any], *, stream: bool, model: str, key: str,
        client_headers: Mapping[str, str], timeout: float, credential: str | None = None,
    ) -> PassthroughResult:
        deadline = asyncio.get_running_loop().time() + timeout
        dispatch = self.compose(path, upstream, client_headers=client_headers)
        return await self.send_dispatch(
            dispatch, path, stream=stream, model=model, key=key, timeout=timeout,
            credential=credential, retry_deadline=deadline,
        )

    async def send_dispatch(
        self, dispatch: Dispatch, path: str, *, stream: bool, model: str, key: str, timeout: float,
        credential: str | None = None, retry_deadline: float | None = None,
    ) -> PassthroughResult:
        secrets = (credential or key, key)
        if retry_deadline is None:
            retry_deadline = asyncio.get_running_loop().time() + timeout
        try:
            return await self._send(path, dispatch, stream=stream, model=model, key=key, timeout=timeout,
                                    secrets=secrets)
        except GatewayError as exc:
            if (
                path != PATH_MESSAGES or not _invalid_thinking(exc) or not transport.response_retries_allowed()
                or isinstance(exc, NativeHTTPError) and exc.refuses_retry
            ):
                raise
        # Retry once without thinking blocks or a top-level thinking directive. Start from the bytes the provider
        # refused: nothing else is certain to be what it was sent.
        upstream = decode_request(dispatch.content)
        upstream.pop("thinking", None)
        upstream["messages"] = _without_blocks(upstream.get("messages") or [], _thinking_block)
        remaining = retry_deadline - asyncio.get_running_loop().time()
        if remaining <= 0:
            exc = TimeoutError()
            raise errors.transport_error(exc) from exc
        return await self._send(path, replace(dispatch, content=_encode(upstream)), stream=stream, model=model,
                                key=key, timeout=remaining, secrets=secrets)

    async def _send(
        self, path: str, dispatch: Dispatch, *, stream: bool, model: str, key: str, timeout: float,
        secrets: tuple[str, ...],
    ) -> PassthroughResult:
        url, content = dispatch.url, dispatch.content
        headers = dict(dispatch.headers)
        headers["x-api-key"] = key
        if stream and path == PATH_MESSAGES:
            translate = _MessageAlias(model) if self.alias_stream_model and model != dispatch.model else None
            opened = await transport.open_stream(
                url, headers=headers, content=content, timeout=timeout, secrets=secrets, translate=translate,
            )
            return PassthroughResult(
                status_code=opened.response.status_code, headers=dict(opened.response.headers), chunks=opened,
                admission_limit_bytes=65536 + len(content), served_model=model,
            )
        response = await transport.send(url, headers=headers, content=content, timeout=timeout, secrets=secrets)
        try:
            parsed = decode_usage_response(response, path)
        except ValueError as exc:
            raise GatewayError(502, f"non-JSON response from the provider: {exc}", reply_rejected=True) from exc
        if not isinstance(parsed, dict):
            parsed = {"data": parsed}
        if "model" in parsed:
            parsed["model"] = model  # Preserve the caller's model alias.
        return PassthroughResult(
            status_code=response.status_code, headers=dict(response.headers), json_body=parsed, served_model=model,
        )


MESSAGES = AnthropicMessagesSender(alias_stream_model=True)
