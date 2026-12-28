"""Optional request correlation for a single standalone policy invocation.

Only the direct provider's response can supply an ID. Never retain raw
headers, payloads or charges. A possible second send makes a match ambiguous.
"""

from __future__ import annotations

import asyncio
import re
from collections.abc import Awaitable, Callable, Iterable, Iterator
from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from typing import TYPE_CHECKING

from .error_context import redact

if TYPE_CHECKING:
    import httpx

    from .errors import GatewayError

_ROUTES = {
    ("openai", "/v1/chat/completions"): "https://api.openai.com/v1/chat/completions",
    ("openai", "/v1/responses"): "https://api.openai.com/v1/responses",
    ("openai", "/v1/responses/compact"): "https://api.openai.com/v1/responses/compact",
    ("openai", "/v1/embeddings"): "https://api.openai.com/v1/embeddings",
    ("openai", "/v1/audio/speech"): "https://api.openai.com/v1/audio/speech",
    ("anthropic", "/v1/chat/completions"): "https://api.anthropic.com/v1/messages",
    ("anthropic", "/v1/messages"): "https://api.anthropic.com/v1/messages",
}
_HEADERS = {"openai": "x-request-id", "anthropic": "request-id"}
_IDS = {
    "openai": re.compile(r"req_[0-9a-f]{32}"),
    "anthropic": re.compile(r"req_01[1-9A-HJ-NP-Za-km-z]{22}"),
}


def valid_id(provider: str, value: str) -> bool:
    return (
        type(provider) is str and provider in _IDS
        and type(value) is str and _IDS[provider].fullmatch(value) is not None
    )


@dataclass(slots=True)
class Capture:
    attempt: str | None = None
    provider: str | None = None
    endpoint: str | None = None
    sends: int = 0
    observed: bool = False
    request_id: str | None = None
    stream_checkpoint: Callable[[str, str], Awaitable[None]] | None = None
    checkpointed: bool = False

    def match(self, attempt: str) -> tuple[str, str] | None:
        if self.attempt == attempt and self.sends == 1 and self.provider and self.request_id:
            return self.provider, self.request_id
        return None

    async def checkpoint_stream(self) -> None:
        """Best-effort correlation after provider selection and before streaming."""
        save, self.stream_checkpoint = self.stream_checkpoint, None
        if save is None or not self.attempt or not (match := self.match(self.attempt)):
            return
        try:
            # Optional metadata must not inherit a store's full retry budget.
            async with asyncio.timeout(0.1):
                await save(*match)
        except Exception:  # noqa: BLE001 - An interrupted stream can still record its ID at settlement.
            return
        self.checkpointed = True


_current = ContextVar[Capture | None]("budget_evidence", default=None)


@contextmanager
def capture() -> Iterator[Capture]:
    state = Capture()
    token = _current.set(state)
    try:
        yield state
    finally:
        _current.reset(token)


def current() -> Capture | None:
    # The admitted group owns this reference through stream close, even if
    # the request context has already exited or cleanup runs in another task.
    return _current.get()


def bind(attempt: str, call) -> None:
    state = _current.get()
    if state is None:
        return
    if state.attempt is not None or state.sends:
        state.request_id = state.endpoint = None
        return
    state.attempt = attempt
    state.endpoint = _ROUTES.get((call.provider, call.path))
    if state.endpoint:
        state.provider = call.provider


def sent() -> None:
    state = _current.get()
    if state is not None:
        state.sends += 1
        state.request_id = None


def local_refusal(error: GatewayError | None) -> bool:
    """Only release an admitted request refused before its first possible send.

    Standalone admission opens a fresh capture per deployment attempt. The
    transport counts sends before I/O and never resets them after an error.
    Without that evidence, leave the hold pending.
    """
    state = _current.get()
    return (
        state is not None and state.sends == 0 and error is not None
        and error.status_code == 400 and not error.upstream and error.usage is None
    )


def turned_away(error: GatewayError | None) -> bool:
    """Whether the only send of this attempt met a provider that was too busy to start."""
    state = _current.get()
    return (
        state is not None and state.sends == 1 and error is not None
        and getattr(error, "turned_away", False) and error.usage is None
    )


def _overlaps_secret(value: str, secrets: Iterable[str]) -> bool:
    # Never consume an iterator needed for upstream error redaction.
    if type(secrets) not in (tuple, list) or redact(value) != value:
        return True
    lowered = value.lower()
    for key in secrets:
        if type(key) is not str:
            return True
        key = key.lower()
        if key and key in lowered:
            return True
        if any(lowered[i:i + 8] in key for i in range(len(lowered) - 7)):
            return True
    return False


def observe(url: httpx.URL, headers: httpx.Headers, *, secrets: Iterable[str] = ()) -> None:
    state = _current.get()
    if state is None or not state.provider or not state.endpoint or state.sends != 1:
        return
    if state.observed:
        state.request_id = None
        return
    state.observed = True
    try:
        if str(url) != state.endpoint:
            return
        values = headers.get_list(_HEADERS[state.provider])
        if len(values) != 1 or not valid_id(state.provider, values[0]):
            return
        if not _overlaps_secret(values[0], secrets):
            state.request_id = values[0]
    except Exception:  # noqa: BLE001 - Optional metadata must never disrupt delivery.
        return
