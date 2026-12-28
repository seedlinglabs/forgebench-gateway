"""Provider-neutral responses shared by standalone and embedded gateway entry points."""

from collections.abc import AsyncIterator, Mapping
from dataclasses import dataclass, field
from typing import Any, Literal, Protocol

UsageUnit = Literal["tokens", "images", "audio_seconds", "characters", "pages"]

PATH_MESSAGES = "/v1/messages"
PATH_COUNT_TOKENS = "/v1/messages/count_tokens"
PATH_RESPONSES = "/v1/responses"
PATH_RESPONSES_INPUT_TOKENS = "/v1/responses/input_tokens"
PATH_RESPONSES_COMPACT = "/v1/responses/compact"


@dataclass
class PassthroughResult:
    """One upstream answer: either ``json_body`` (buffered) or ``chunks``
    (a stream that owns its HTTP client and closes it once consumed)."""

    status_code: int
    headers: Mapping[str, str]
    json_body: dict[str, Any] | None = None
    chunks: AsyncIterator[bytes] | None = None
    # Responses can echo the accepted tool schemas in response.created. Bound
    # admission by that request, plus framing overhead, rather than 64 KiB.
    admission_limit_bytes: int = 65536
    # The actual model can differ from the alias the client requested.
    served_model: str | None = None
    # The native OpenAI wire translator masks failed Responses before relay.
    native_openai_responses: bool = False
    # Strictly decoded direct embedding response matched the requested model before aliasing.
    embedding_model_verified: bool = False


@dataclass
class GatewayCompletion:
    """The public body and actual serving identity, which may differ from its alias."""

    body: dict[str, Any]
    served_model: str | None
    fallback_count: int | None
    retry_count: int | None
    headers: dict[str, str] = field(default_factory=dict)
    provider_route: dict[str, Any] | None = None
    wire_json_verified: bool = False


@dataclass
class GatewayStream:
    """Serving identity and response headers are available before the first chunk."""

    chunks: AsyncIterator[bytes]
    served_model: str | None
    fallback_count: int | None
    retry_count: int | None
    headers: dict[str, str] = field(default_factory=dict)
    provider_route: dict[str, Any] | None = None


class _Closable(Protocol):
    async def aclose(self) -> None: ...


def by_event(chunks: AsyncIterator[bytes]) -> AsyncIterator[bytes]:
    """Let the reader of ``chunks`` judge each event before settlement sees usage that follows it."""
    source = chunks
    while isinstance(source, OwnedStream):
        source = source.opened
    if hasattr(source, "by_event"):
        source.by_event = True
    return chunks


class OwnedStream:
    """Close the response even if the client never iterates the relay generator."""

    def __init__(self, chunks: AsyncIterator[bytes], opened: _Closable):
        self.chunks = chunks
        self.opened = opened

    def __aiter__(self):
        return self

    def __anext__(self):
        return anext(self.chunks)

    async def aclose(self):
        try:
            close = getattr(self.chunks, "aclose", None)
            if close is not None:
                await close()
        finally:
            await self.opened.aclose()
