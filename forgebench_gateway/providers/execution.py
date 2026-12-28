"""Execute a native provider call after routing.

A caller with a reservation owns settlement across all attempts. Otherwise
an admission callback can supply a completion callback for each admitted
call. Keep credentials and request headers out of both callbacks.
"""

from __future__ import annotations

import asyncio
from collections import deque
from collections.abc import AsyncIterator, Awaitable, Callable, Mapping
from dataclasses import dataclass, replace
from typing import TYPE_CHECKING, Any, Literal

import anyio

from .. import harness_wire
from ..gateway_core import budget_evidence, chat_cache, strict_holds
from ..gateway_core.errors import GatewayError
from ..gateway_core.rate_limit import keep_estimate
from ..gateway_core.results import (
    PATH_COUNT_TOKENS,
    PATH_MESSAGES,
    PATH_RESPONSES,
    PATH_RESPONSES_COMPACT,
    PATH_RESPONSES_INPUT_TOKENS,
    GatewayCompletion,
)
from ..prompt_sizing import PromptBound, claude_media_sizes, claude_pdf_estimate, token_sizes, with_images
from ..request_limits import BODY_LENGTH
from ..sse_frame import event_pieces
from . import customer_gateway, plausible, web_search
from .responses import images as response_images, responses_usage
from .streams import SseEvents
from .usage import anthropic_usage

if TYPE_CHECKING:
    from .anthropic_messages import AnthropicMessagesSender
    from .dispatch import Dispatch
    from .openai_chat import Family, OpenAIChatSender
    from .prepared_request import PreparedRequest


def _requested_output_tokens(path: str, body: Mapping[str, Any]) -> int | None:
    """Return the explicit output allowance across all choices, if unambiguous."""
    if path == CHAT:
        if "max_output_tokens" in body or ("max_tokens" in body) == ("max_completion_tokens" in body):
            return None
        limit = body.get("max_completion_tokens", body.get("max_tokens"))
        count = body.get("n", 1)
    else:
        if "n" in body or "max_completion_tokens" in body:
            return None
        if path == PATH_MESSAGES and "max_output_tokens" not in body:
            limit = body.get("max_tokens")
        elif path == PATH_RESPONSES and "max_tokens" not in body:
            limit = body.get("max_output_tokens")
        else:
            return None
        count = 1
    if type(limit) is not int or limit <= 0 or type(count) is not int or count <= 0:
        return None
    return limit * count


def _choices(body: Mapping[str, Any]) -> int | None:
    count = body.get("n", 1)
    return count if type(count) is int and count > 0 else 1 if count is None else None


@dataclass(frozen=True, slots=True)
class Call:
    path: str
    model: str
    provider: str
    upstream_model: str
    stream: bool
    estimated_prompt_tokens: int
    estimated_completion_tokens: int
    prompt_bound: PromptBound
    max_output_tokens: int | None
    requested_output_tokens: int | None = None
    # Reported usage above these cannot be true. See plausible.
    most_input: int = plausible.MOST_TOKENS
    most_output: int = plausible.MOST_TOKENS
    # For strict budgets. No fewer than the billed input tokens, apart from images.
    input_ceiling: int | None = None
    choices: int | None = 1  # None if the request asks for no valid number of them.
    searches: int | None = 0  # The most web searches that can run. None if nothing limits them.

    @classmethod
    def from_request(
        cls,
        path: str,
        model: str,
        provider: str,
        stream: bool,
        upstream: Mapping[str, Any],
        *,
        encrypted: tuple[str, ...] = (),
    ) -> Call:
        # Only size the request when the caller has not already reserved it.
        if path == CHAT:
            messages = upstream.get("messages", [])
        elif path in (PATH_RESPONSES_INPUT_TOKENS, PATH_RESPONSES_COMPACT) or (
            path == PATH_RESPONSES and (encrypted or provider == customer_gateway.RESPONSES)
        ):
            messages = harness_wire.responses_slots(upstream, replay=bool(encrypted))[2]
        elif path == PATH_RESPONSES:
            messages = (
                harness_wire.responses_slots(upstream, replay=True)[2]
                if provider == "azure" else harness_wire.responses_view(upstream)[2]
            )
        elif path == PATH_MESSAGES and provider == customer_gateway.MESSAGES:
            # The harness view deliberately excludes assistant turns. Every
            # inline turn on this stateless text route contributes to spend.
            messages = upstream["messages"]
            if "system" in upstream:
                messages = [{"role": "system", "content": upstream["system"]}, *messages]
        else:
            messages = harness_wire.anthropic_view(upstream)[2]
        extra = {k: v for k, v in upstream.items() if k != "messages"}
        if path == PATH_RESPONSES and (encrypted or provider == "azure") and "text" in upstream:
            extra["response_format"] = upstream["text"]
        sizes = token_sizes(
            messages, extra, opaque=encrypted,
            pdf_estimate=claude_pdf_estimate if provider == "anthropic" and path == CHAT else None,
        )
        if provider == "anthropic":
            # Chat already includes image_url and file parts. Messages exposes text only.
            sizes = claude_media_sizes(sizes, extra, None if path == CHAT else upstream.get("messages"))
        prompt, completion, bound = sizes
        if path == PATH_RESPONSES and (pictures := response_images(upstream)):
            prompt, completion, bound = with_images(sizes, extra, pictures)
        if strict_holds.beyond_tokens(upstream, path):
            bound = replace(bound, unbounded=True)
        limit = upstream.get(
            "max_completion_tokens",
            upstream.get("max_tokens", upstream.get("max_output_tokens")),
        )
        requested = _requested_output_tokens(path, upstream)
        return cls(
            path,
            model,
            provider,
            upstream["model"],
            stream,
            prompt,
            0 if path in (PATH_COUNT_TOKENS, PATH_RESPONSES_INPUT_TOKENS) else completion,
            bound,
            limit if type(limit) is int and limit > 0 else None,
            requested,
            *plausible.ceilings(BODY_LENGTH.get(), requested, upstream),
            input_ceiling=strict_holds.input_ceiling(BODY_LENGTH.get(), upstream, path=path, images=bound.images),
            choices=_choices(upstream), searches=web_search.most(path, upstream),
        )


def full_input_tokens(call: Call, upstream: Mapping[str, Any]) -> int:
    """The estimated input of ``call`` plus the history its estimate leaves out.

    Only max_input_tokens uses this. Rates, reservations and spend keep the
    estimate on ``call``. Just the omitted parts are sized, never the prompt again.
    """
    omitted: list[dict[str, Any]] = []
    schema = None
    if call.path == CHAT:
        for message in upstream["messages"]:
            if message.get("role") != "assistant":
                continue
            reasoning = message.get("reasoning_content")
            texts = [message.get("refusal"), reasoning]
            if not reasoning and isinstance(blocks := message.get("thinking_blocks"), list):
                texts.extend(block.get("thinking") for block in blocks if isinstance(block, dict))
            if any(texts):
                omitted.append({"content": [{"type": "text", "text": text} for text in texts if text]})
    elif call.path == PATH_MESSAGES:
        schema = upstream.get("output_config")
        for message in upstream["messages"]:
            if message.get("role") == "user":
                continue
            content = message.get("content")
            blocks = content if isinstance(content, list) else []
            tools = [block for block in blocks if block.get("type") == "tool_use"]
            omitted.append({"content": content, "tool_calls": tools or None})
    elif call.path == PATH_RESPONSES and call.provider != "azure":
        # Together with the estimate on call, this matches Azure's replay sizing.
        schema = upstream.get("text")
        items = upstream["input"] if isinstance(upstream["input"], list) else []
        omitted = harness_wire.responses_slots({"input": [
            {**item, "output": None} if item.get("type") == "function_call_output" else item
            for item in items
            if item.get("type") in ("function_call", "function_call_output") or item.get("role") == "assistant"
        ]}, replay=True)[2]
        omitted.extend(
            {"content": part["refusal"]}
            for item in items if item.get("role") == "assistant" and isinstance(item.get("content"), list)
            for part in item["content"]
            if isinstance(part, dict) and part.get("type") == "refusal" and isinstance(part.get("refusal"), str)
        )
    if not omitted and schema is None:
        return call.estimated_prompt_tokens
    return call.estimated_prompt_tokens + token_sizes(omitted, {"response_format": schema})[0]


@dataclass(frozen=True, slots=True)
class Outcome:
    state: Literal["complete", "failed", "interrupted", "incomplete"]
    usage: dict[str, Any] | None
    status: int | None
    # Positive evidence from a native stream, independent of transport completion.
    usage_final: bool = False
    # Buffered normalization may synthesize zeros for missing or invalid counts.
    usage_unverified: bool = False
    # None means unavailable or conflicting. An empty dict records witnessed
    # absence of cache_creation, distinct from malformed or incomplete buckets.
    messages_evidence: dict[str, Any] | None = None
    # Only witnessed counters. None means unavailable or invalid, {} means absent.
    responses_evidence: dict[str, int] | None = None
    # The adapter refused the request before any possible send.
    unsent: bool = False
    # More usage than the request allows. Also unverified. See plausible.
    implausible: bool = False
    # The provider was too busy to start, so it bills nothing.
    turned_away: bool = False
    claimed: Outcome | None = None  # What an implausible outcome said before the check.
    # Web searches that the provider charges for. None if it doesn't tell.
    searches: int | None = None


@dataclass(frozen=True, slots=True, kw_only=True)
class ChatReplayOutcome(Outcome):
    """A local replay reports zero provider usage and the delivered token count."""

    delivered_tokens: int


Finish = Callable[[Outcome], Awaitable[None]]
Admit = Callable[[Call], Awaitable[Finish]]
CHAT = "/v1/chat/completions"


def _count(value: Any) -> bool:
    return type(value) is int and value >= 0


def _final_chat_usage(event: dict, usage: dict) -> bool:
    prompt = usage.get("prompt_tokens")
    completion = usage.get("completion_tokens")
    total = usage.get("total_tokens")
    return (
        event.get("choices") == []
        and _count(prompt) and _count(completion) and _count(total)
        and total > 0 and total == prompt + completion
    )


def _valid_message_input(usage: dict) -> bool:
    return (
        _count(usage.get("input_tokens"))
        and _count(usage.get("cache_read_input_tokens", 0))
        and _count(usage.get("cache_creation_input_tokens", 0))
    )


def _responses_evidence(raw: dict) -> dict[str, int] | None:
    """Read only bounded counters from a verified Responses terminal snapshot."""
    evidence = {}
    for side, key in (("input_tokens", "cached_tokens"), ("output_tokens", "reasoning_tokens")):
        details = raw.get(f"{side}_details", {})
        if not isinstance(details, dict):
            return None
        if key in details:
            value = details[key]
            if not _count(value) or value > raw[side]:
                return None
            evidence[key] = value
    return evidence


def _cache_evidence(raw: dict) -> dict | None:
    """Capture integer TTL counters before metering discards the five-minute split."""
    if "cache_creation" not in raw:
        return {}
    mix = raw["cache_creation"]
    five, hour = "ephemeral_5m_input_tokens", "ephemeral_1h_input_tokens"
    if not isinstance(mix, dict) or mix.keys() - {five, hour}:
        return None
    short, long = mix.get(five, 0), mix.get(hour, 0)
    if not _count(short) or not _count(long) or short + long != raw.get("cache_creation_input_tokens", 0):
        return None
    return {"cache_creation": {five: short, hour: long}}


def _message_usage(raw: Any, verified: bool) -> dict | None:
    # Shared metering treats all-zero counts as absent. Standalone reservations
    # can settle at zero only when both counters were explicitly verified.
    usage = anthropic_usage({"usage": raw})
    if verified and usage is None and not any(raw.get(k, 0) for k in (
        "input_tokens", "output_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"
    )):
        return {"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}
    return usage


class _ObservedStream:
    """Settle on consumption or explicit close, even when no chunk was requested."""

    def __init__(self, chunks: AsyncIterator[bytes], call: Call, finish: Finish):
        self.chunks = chunks
        self.call = call
        self.finish = finish
        self.by_event = False  # Set by results.by_event.
        self.pieces: deque[bytes] = deque()
        self.visible: Callable[[bytes], bytes] | None = None  # Applied after settlement has seen the chunk.
        self.events = SseEvents()
        self.usage = None
        self.usage_final = False
        self.responses_evidence = None
        self.responses_usage_seen = False
        self.chat_usage_seen = False
        self.messages_evidence = None
        self.message_input_seen = False
        self.closed = False
        self.terminal = False
        self.failed = False
        self.stream_error = False
        self.incomplete = False
        self.searches = None
        self.server_tool_seen = False

    def __aiter__(self):
        return self

    def _plain(self, chunk):
        # Small whole events that _observe would skip, checked before splitting them into frames.
        if chunk.find(b'"usage"') >= 0 or chunk.find(b'"error"') >= 0 or chunk.find(b"\\u") >= 0:
            return False
        if self.call.searches != 0:
            return False
        if self.call.path == CHAT:
            if self.usage_final or chunk.find(b"[DONE]") >= 0:
                return False
        elif self.call.path != PATH_MESSAGES or chunk.find(b'"message_') >= 0:
            return False
        return self.events.small(chunk, 512)

    def _observe(self, frame):
        # Look for settlement fields in the assembled frame, never in a
        # transport chunk. Folding inserts a newline, so it cannot split a
        # JSON name. Unicode escapes and large/deep events use the full parser.
        raw = frame.raw
        if (
            self.call.path in (CHAT, PATH_MESSAGES) and len(raw) <= 512 and self.call.searches == 0
            and raw.find(b'"usage"') < 0 and raw.find(b'"error"') < 0 and raw.find(b"\\u") < 0
        ):
            if self.call.path == CHAT:
                # Any subsequent nonempty object invalidates a final snapshot.
                if not self.usage_final and raw.find(b"[DONE]") < 0:
                    return
            elif raw.find(b'"message_') < 0:  # message_start, message_delta, message_stop
                return
        if frame.done:
            if self.call.path == CHAT:
                self.terminal = True
            return
        if self.call.path == PATH_RESPONSES and self.terminal and frame.data:
            # A terminal snapshot must be the last data event (comments and DONE are harmless).
            self.usage_final = False
        event = frame.event
        if not event:
            return
        if event.get("type") == "error" or "error" in event:
            self.failed = True
            self.stream_error = True
        if self.call.path == PATH_RESPONSES:
            kind = event.get("type")
            response = event.get("response")
            if event.get("usage") is not None:
                self.responses_usage_seen = True
            if kind in ("response.completed", "response.failed", "response.incomplete"):
                self.usage_final = (
                    self.call.provider in ("openai", "azure")
                    and not self.terminal
                    and not self.responses_usage_seen
                    and harness_wire.verified_response_usage(response, kind)
                )
                self.terminal = True
                self.failed |= kind == "response.failed"
                self.incomplete = kind == "response.incomplete"
                self.responses_evidence = (
                    _responses_evidence(event["response"]["usage"]) if self.usage_final else None
                )
                self.usage = responses_usage(event)
                self.searches = web_search.in_response(response)
            elif (
                kind != "response.in_progress"
                and isinstance(response, dict)
                and response.get("usage") is not None
            ):
                self.responses_usage_seen = True
        elif self.call.path == CHAT:
            self.usage_final = False
            # Even a malformed non-null snapshot makes a later report ambiguous.
            usage = event.get("usage")
            if usage is not None and self.call.provider in ("openai", "azure"):
                self.usage_final = (
                    not self.chat_usage_seen and not self.terminal
                    and isinstance(usage, dict) and _final_chat_usage(event, usage)
                )
                self.chat_usage_seen = True
            if isinstance(usage, dict) and usage:
                self.usage = usage
        else:
            kind = event.get("type")
            if kind == "message_stop":
                self.terminal = True
            if kind == "content_block_start" and isinstance(block := event.get("content_block"), dict):
                self.server_tool_seen |= block.get("type") == "server_tool_use"
            if kind == "message_start":
                self.message_input_seen = False
            if kind in ("message_start", "message_delta") or "usage" in event:
                self.usage_final = False
            source = event.get("message") if kind == "message_start" else event
            if isinstance(source, dict) and isinstance(source.get("usage"), dict):
                # Messages sends cumulative output after an initial input/cache snapshot.
                snapshot = source["usage"]
                previous = self.usage or {}
                self.usage = {**previous, **snapshot}
                if kind == "message_start":
                    self.message_input_seen = not previous and _valid_message_input(snapshot)
                    if self.message_input_seen:
                        self.messages_evidence = _cache_evidence(snapshot)
                elif kind == "message_delta":
                    # Never use the opening output count to fill a missing final count.
                    # A cumulative update cannot revise an already observed input count.
                    # Only a tool that ran at the provider adds input, such as search results.
                    changes = [
                        (previous[k], snapshot[k])
                        for k in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
                        if k in previous and k in snapshot and previous[k] != snapshot[k]
                    ]
                    grew = (
                        (self.server_tool_seen or snapshot.get("server_tool_use"))
                        and all(_count(old) and _count(new) and new > old for old, new in changes)
                    )
                    if changes and not grew:
                        self.message_input_seen = False
                    if self.messages_evidence is not None and "cache_creation" in self.usage:
                        evidence = _cache_evidence(self.usage)
                        if self.messages_evidence and evidence != self.messages_evidence and not (changes and grew):
                            self.messages_evidence = None
                        else:
                            self.messages_evidence = evidence
                    delta = event.get("delta")
                    self.usage_final = (
                        self.call.path == PATH_MESSAGES
                        and self.call.provider in ("anthropic", customer_gateway.MESSAGES)
                        and self.message_input_seen
                        and isinstance(delta, dict)
                        and isinstance(delta.get("stop_reason"), str)
                        and bool(delta["stop_reason"].strip())
                        and _count(snapshot.get("output_tokens"))
                        and _valid_message_input(self.usage)
                    )
                else:
                    self.message_input_seen = False

    async def __anext__(self):
        if self.closed:
            raise StopAsyncIteration
        try:
            while True:
                if self.pieces:
                    chunk = self.pieces.popleft()
                else:
                    try:
                        chunk = await self.chunks.__anext__()
                    except StopAsyncIteration:
                        break
                    if self.by_event and (
                        self.usage_final or chunk.find(b'"usage"') >= 0 or chunk.find(b"\\u") >= 0
                    ):
                        self.pieces.extend(event_pieces(chunk))
                        chunk = self.pieces.popleft()
                if not self._plain(chunk):
                    for frame in self.events.feed(chunk):
                        self._observe(frame)
                if self.visible is None or (chunk := self.visible(chunk)):
                    return chunk
            tail = self.events.finish()
            if (
                self.call.path == CHAT
                and self.call.provider in ("gemini", "vertex", "vertex_express", "anthropic", "bedrock")
                and self.terminal and tail is None
            ):
                # Vertex also serves partner adapters. A synthetic DONE and
                # plausible counters alone cannot certify a native report.
                self.usage_final = getattr(self.chunks, "usage_final", False) is True
                if self.usage_final and self.usage is None:
                    self.usage = getattr(self.chunks, "private_usage", None)
            if self.call.path == PATH_RESPONSES and self.call.provider == customer_gateway.RESPONSES:
                # The customer translator checks the raw counters and output limit.
                # Only natural exhaustion after delivery certifies its terminal.
                self.usage_final = (
                    self.terminal and tail is None and not self.responses_usage_seen
                    and getattr(self.chunks, "usage_final", False) is True
                )
            if tail is not None:
                self._observe(tail)
                # Preserve legacy tail parsing without trusting an unframed snapshot.
                if tail.event:
                    self.usage_final = False
        except BaseException as exc:
            if isinstance(exc, Exception) and (
                self.call.path == PATH_RESPONSES and self.call.provider == "azure"
            ):
                self.stream_error = True
            await self.aclose()
            raise
        await self.aclose()
        raise StopAsyncIteration

    async def aclose(self):
        if self.closed:
            return
        self.closed = True
        with anyio.CancelScope(shield=True):
            try:
                close = getattr(self.chunks, "aclose", None)
                if close is not None:
                    await close()
            finally:
                usage = self.usage
                if self.call.path == PATH_MESSAGES:
                    self.searches = web_search.in_message(usage, ran=self.server_tool_seen)
                    usage = _message_usage(usage, self.usage_final and not self.stream_error)
                state = (
                    "failed"
                    if self.failed
                    else "incomplete"
                    if self.incomplete
                    else "complete"
                    if self.terminal
                    else "interrupted"
                )
                final = self.usage_final and usage is not None and not self.stream_error
                if self.call.path == CHAT and self.call.provider == "azure":
                    final = final and self.terminal
                await self.finish(plausible.checked(self.call, Outcome(
                    state, usage, 200, usage_final=final,
                    responses_evidence=self.responses_evidence if final else None,
                    messages_evidence=self.messages_evidence if final and self.terminal else None,
                    searches=self.searches if final else None,
                )))


async def execute(call: Call, admit: Admit, send: Callable[[], Awaitable]):
    """Admit one sized request and settle it after completion, failure or stream closure."""
    finish = await admit(call)
    if finish is keep_estimate:
        return await send()
    try:
        result = await send()
    except BaseException as exc:
        error = exc if isinstance(exc, GatewayError) else None
        with anyio.CancelScope(shield=True):
            await finish(
                plausible.checked(call, Outcome(
                    "failed" if isinstance(exc, Exception) else "interrupted",
                    error.usage if error else None,
                    error.status_code if error else None,
                    unsent=budget_evidence.local_refusal(error),
                    turned_away=budget_evidence.turned_away(error),
                ))
            )
        raise
    if isinstance(result, GatewayCompletion):
        usage = result.body.get("usage")
        outcome = Outcome("complete", usage if isinstance(usage, dict) else None, 200)
    elif result.chunks is not None:
        result.chunks = _ObservedStream(result.chunks, call, finish)
        return result
    elif call.path in (PATH_RESPONSES, PATH_RESPONSES_COMPACT):
        data = result.json_body or {}
        # Compaction replies carry no status. Their adapter checks the finished window.
        status = data.get("status", "completed" if call.path == PATH_RESPONSES_COMPACT else None)
        if not isinstance(status, str):
            status = None
        state = {
            "completed": "complete",
            "failed": "failed",
            "incomplete": "incomplete",
        }.get(status, "interrupted")
        usage = responses_usage(data)
        verified = (
            state != "interrupted"
            and "response" not in data
            and harness_wire.verified_response_usage(data, f"response.{status}")
        )
        outcome = Outcome(
            state, usage, result.status_code, usage_unverified=usage is not None and not verified,
            responses_evidence=(
                _responses_evidence(data["usage"])
                if call.provider in ("openai", "azure") and verified and usage is not None else None
            ),
            searches=web_search.in_response(data),
        )
    else:
        # Count endpoints return sizing information without inference usage.
        raw = (result.json_body or {}).get("usage")
        verified = (
            isinstance(raw, dict)
            and _valid_message_input(raw)
            and _count(raw.get("output_tokens"))
        )
        usage = _message_usage(raw, verified) if call.path == PATH_MESSAGES else None
        outcome = Outcome(
            "complete", usage, result.status_code, usage_unverified=usage is not None and not verified,
            messages_evidence=_cache_evidence(raw) if verified and call.path == PATH_MESSAGES else None,
            searches=web_search.in_message(raw, ran=any(
                isinstance(block, dict) and block.get("type") == "server_tool_use"
                for block in (result.json_body or {}).get("content") or ()
            )),
        )
    with anyio.CancelScope(shield=True):
        await finish(plausible.checked(call, outcome))
    return result


# Encoding a smaller body takes less time than arranging to do it early.
_EARLY_BYTES = 32_768


class _Early:
    """Compose a large request while its reservation is in flight.

    Nothing here sends. Only ``take`` hands over the result, and callers use it
    after admission, so a refused reservation just discards the bytes.
    """

    __slots__ = ("_compose", "_dispatch", "_handle", "_loop")

    def __init__(self, compose: Callable[[], Dispatch]):
        self._compose = compose
        self._dispatch: Dispatch | None = None
        self._loop = asyncio.get_running_loop()
        # Let the reservation leave first. It may be written on the next pass of
        # the loop, so start one pass later.
        self._handle = self._loop.call_soon(self._next_pass)

    def _next_pass(self) -> None:
        self._handle = self._loop.call_soon(self._run)

    def _run(self) -> None:
        try:
            self._dispatch = self._compose()
        except Exception:  # noqa: BLE001 - take() repeats it, so the error still follows admission
            pass

    def cancel(self) -> None:
        self._handle.cancel()
        self._dispatch = None

    def take(self) -> Dispatch:
        dispatch = self._dispatch
        self.cancel()
        return self._compose() if dispatch is None else dispatch


async def _execute_early(call: Call, admit: Admit, compose: Callable[[], Dispatch], send):
    """``execute`` with ``send`` given the dispatch that ``compose`` returns."""
    early = _Early(compose)
    try:
        return await execute(call, admit, lambda: send(early.take()))
    finally:
        early.cancel()


async def chat(
    adapter: OpenAIChatSender,
    payload: dict,
    family: Family,
    upstream: dict,
    key: str,
    *,
    stream: bool,
    timeout: float,
    admit: Admit | None = None,
):
    send = adapter.send_stream if stream else adapter.send_chat
    if admit is None:
        return await send(payload, family, upstream, key, timeout=timeout)
    call = Call.from_request(CHAT, payload["model"], family.name, stream, upstream)
    if call.prompt_bound.text >= _EARLY_BYTES:
        return await _execute_early(
            call, admit, lambda: adapter.compose(family, upstream),
            lambda dispatch: send(payload, family, dispatch, key, timeout=timeout),
        )
    return await execute(
        call, admit, lambda: send(payload, family, upstream, key, timeout=timeout)
    )


async def prepared_chat(
    adapter: OpenAIChatSender, request: PreparedRequest, family: Family, key: str, *,
    timeout: float, admit: Admit | None,
):
    """``chat`` for a request that is already sized and encoded."""
    call = request.call
    send = adapter.send_stream if call.stream else adapter.send_chat

    def dispatch():
        return send(
            request, family, adapter.compose_encoded(family, request.content, call.upstream_model), key,
            timeout=timeout,
        )

    return await dispatch() if admit is None else await execute(call, admit, dispatch)


async def prepared_messages(
    adapter: AnthropicMessagesSender, request: PreparedRequest, key: str, *,
    client_headers: Mapping[str, str], timeout: float, admit: Admit | None,
):
    """``messages`` for a request that is already sized and encoded."""
    call = request.call

    def dispatch():
        return adapter.send_dispatch(
            adapter.compose_encoded(call.path, request.content, call.upstream_model, client_headers=client_headers),
            call.path, stream=call.stream, model=call.model, key=key, timeout=timeout,
        )

    return await dispatch() if admit is None else await execute(call, admit, dispatch)


async def chat_with_reuse(
    adapter: OpenAIChatSender,
    payload: dict,
    family: Family,
    upstream: dict,
    key: str,
    *,
    stream: bool,
    timeout: float,
    admit: Admit | None,
    reuse: chat_cache.ChatReuse,
) -> GatewayCompletion:
    if (
        stream or family.name != "openai" or reuse.mode not in ("use", "refresh")
        or not chat_cache.eligible(upstream)
    ):
        return await chat(adapter, payload, family, upstream, key, stream=stream, timeout=timeout, admit=admit)

    # Also partition the authorized request by translated model and response contract.
    cache_key = reuse.cache.key(
        reuse.key, b"", adapter.standalone_contract, upstream["model"].encode(),
    )
    hit = owner = None
    dispatched = False

    async def send():
        nonlocal hit, owner, dispatched
        hit, owner, remaining = await reuse.cache.acquire(cache_key, reuse.mode, timeout)
        if hit is not None:
            return GatewayCompletion(hit, upstream["model"], 0, 0)
        if reuse.cache.coalesce and remaining <= 0:
            raise GatewayError(504, "Chat cache wait exceeded the request timeout")
        dispatched = True
        return await adapter.send_chat(
            payload, family, upstream, key, timeout=remaining, verify_wire_json=True,
        )

    async def reserve(call):
        finish = await admit(call)
        if finish is keep_estimate:
            return finish

        async def settle(outcome):
            if hit is not None or (reuse.cache.coalesce and not dispatched):
                # A cancelled waiter incurred no spend. Preserve its interrupted
                # state and distinguish it from a successfully delivered replay.
                zero = {
                    "prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0,
                    "prompt_tokens_details": {"cached_tokens": 0},
                }
                if hit is not None and outcome.state == "complete":
                    outcome = ChatReplayOutcome(
                        "complete", zero, 200, delivered_tokens=hit["usage"]["total_tokens"],
                    )
                else:
                    outcome = Outcome(outcome.state, zero, outcome.status)
            await finish(outcome)

        return settle

    result = None
    try:
        if admit is None:
            result = await send()
        else:
            call = Call.from_request(CHAT, payload["model"], family.name, False, upstream)
            result = await execute(call, reserve, send)
    finally:
        # Assignment occurs only after the reply may go out. On any exception
        # (including cancellation), release waiters without publishing.
        if owner is not None:
            reuse.cache.finish(cache_key, owner, payload, result)
    if not reuse.cache.coalesce and hit is None and result.wire_json_verified:
        reuse.cache.put(cache_key, payload, result.body, result.headers)
    reuse.status = "miss" if hit is None else "hit"
    return result


async def messages(
    adapter: AnthropicMessagesSender,
    path: str,
    upstream: Mapping[str, Any],
    *,
    stream: bool,
    model: str,
    key: str,
    client_headers: Mapping[str, str],
    timeout: float,
    credential: str | None = None,
    admit: Admit | None = None,
):
    def send():
        return adapter.send_messages(
            path,
            upstream,
            stream=stream,
            model=model,
            key=key,
            client_headers=client_headers,
            timeout=timeout,
            credential=credential,
        )

    if admit is None:
        return await send()
    call = Call.from_request(path, model, "anthropic", stream, upstream)
    if call.prompt_bound.text >= _EARLY_BYTES:
        return await _execute_early(
            call, admit, lambda: adapter.compose(path, upstream, client_headers=client_headers),
            lambda dispatch: adapter.send_dispatch(
                dispatch, path, stream=stream, model=model, key=key, timeout=timeout, credential=credential,
            ),
        )
    return await execute(call, admit, send)


async def native_request(send, path, provider, body, *, model, key, timeout, admit):
    """Run an adapter that performs its own wire conversion after admission."""

    def dispatch():
        return send(body, model=model, key=key, timeout=timeout)

    if admit is None:
        return await dispatch()
    call = Call.from_request(
        path,
        body["model"],
        provider,
        body.get("stream", False),
        {**body, "model": model},
    )
    return await execute(call, admit, dispatch)
