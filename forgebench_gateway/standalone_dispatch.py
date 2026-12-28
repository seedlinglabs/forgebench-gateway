"""Send one authorized request to the provider configured for its model alias.

standalone.create_app builds one ProviderDispatch per app, after its settings are
validated. When a request arrives here it has been authenticated, authorized and
checked, and it is not a replay. standalone_attempt owns the sends and
standalone_response the client's reply.
"""

import os
from collections.abc import Awaitable, Callable, Mapping
from dataclasses import dataclass, field
from functools import partial

from fastapi import HTTPException, Request
from fastapi.responses import Response
from starlette.datastructures import Headers, MutableHeaders

from .gateway_core import chat_cache as chat_reuse
from .gateway_core.client_keys import ClientAccess
from .gateway_core.contracts import UpstreamContractViolation
from .gateway_core.deployment_pool import DeploymentLease, DeploymentRefusal
from .gateway_core.embedding_cache import EmbeddingCache, EmbeddingReuse, cache_mode, request_mode
from .gateway_core.errors import GatewayError
from .gateway_core.results import (
    PATH_COUNT_TOKENS, PATH_MESSAGES, PATH_RESPONSES, PATH_RESPONSES_COMPACT,
    GatewayCompletion, GatewayStream, PassthroughResult,
)
from .gateway_core.text_pricing import NO_PRICE
from .gateway_core.tool_permissions import ToolPermissionError, check_response_tools
from .providers import (
    checked_chat_stream, checked_messages, execution, messages_bridge, messages_reply, native, transport,
    unit_execution, web_search,
)
from .providers.deployment_config import DeploymentGroup
from .providers.gemini import routes as gemini
from .providers.openai_chat import HandBack, UnknownChatModel
from .providers.prepared_request import PreparedRequest
from .providers.request_json import strict_json
from .standalone_attempt import AttemptPolicy, ProviderAttempt
from .standalone_http import refusal_body
from .standalone_minute_limits import rate_tokens
from .standalone_response import (
    CompletedRefusal, ProviderStreamResponse, ToolRefusal, error_response, hide_chat_usage, limit_refusal,
    release_request, render,
)


def _translated_chat(adapter, payload, family, upstream, key, **options):
    # The model-specific builder may remove unsupported fields. Check its
    # actual output before reserving quota or opening the connection.
    messages_bridge.require_preserved(payload, upstream)
    return execution.chat(adapter, payload, family, upstream, key, **options)


@dataclass(frozen=True, slots=True)
class ProviderDispatch:
    """The send path of one app. Requests share it, so it holds no request state."""

    attempts: AttemptPolicy
    acquire_slots: Callable[[ClientAccess | None], Awaitable[Callable[[], Awaitable[None]] | None]]
    admission_hooks: Callable[
        [ClientAccess | None], tuple[execution.Admit | None, unit_execution.UnitAdmit | None]
    ]
    # None for an alias with a single configured target.
    deployment_group: Callable[[ClientAccess | None, str], DeploymentGroup | None]
    has_token_hook: bool  # An operator's hook. Minute limits can never price a call.
    embedding_cache: EmbeddingCache | None
    chat_cache: chat_reuse.ChatCache | None
    search_limits: Mapping[tuple[str, str], int]  # By family and model, for requests that set none.
    # Apps can share a cache object, but never its entries.
    cache_scope: bytes = field(default_factory=partial(os.urandom, 32), init=False, repr=False)

    async def __call__(
        self, request: Request, access: ClientAccess | None, target: native.Target, body: dict | PreparedRequest,
        offered: frozenset[str] | None = None, *, via_chat: bool = False,
    ) -> Response:
        # The client's slot covers the whole request. The attempt leases one replica
        # at a time. The finally block frees both unless a stream takes them over.
        release_slot = None
        attempt = ProviderAttempt(self.attempts, target)
        embedding_reuse = None
        try:
            path = request.scope["route"].path
            if path == PATH_RESPONSES_COMPACT and not self.has_token_hook:
                # Refuse here, before minute admission spends the client's quota.
                raise GatewayError(400, NO_PRICE)
            release_slot = await self.acquire_slots(access)
            headers = MutableHeaders(
                raw=[item for item in request.scope["headers"] if item[0] not in (b"authorization", b"x-api-key")]
            )
            token_hook, unit_hook = self.admission_hooks(access)
            if isinstance(body, dict) and (most := self.search_limits.get((target.family, target.model))) is not None:
                body = web_search.limited(path, body, most)
            operation = execution.CHAT if via_chat or path in gemini.POST else path
            options = {"chat_execute": _translated_chat} if via_chat else {}

            def send(replica):
                if isinstance(body, PreparedRequest):
                    return native.invoke_prepared(replica, body, headers, token_hook)
                return native.invoke(replica, operation, body, headers, token_hook, unit_hook, **options)

            cache_key = reuse = None
            group = self.deployment_group(access, body["model"])
            if group is not None:
                prepared, acquire = _prepare_deployment(
                    group, operation, body, headers, token_hook, unit_hook, translated=via_chat,
                )
                try:
                    attempt.select(group, acquire, retryable=path in (execution.CHAT, PATH_MESSAGES))
                except DeploymentRefusal as exc:
                    return limit_refusal(
                        request, exc.status_code, str(exc), code=exc.code,
                        retry_after=None if exc.retry_after is None else str(exc.retry_after),
                    )
                if prepared is not None:
                    send = prepared.send
            elif target.family == "openai" and not target.destination and not target.replicas:
                # Only answers from a single direct OpenAI target are reusable.
                if (
                    self.embedding_cache is not None and path == "/v1/embeddings"
                    and (unit_hook is not None or token_hook is None)
                ):
                    mode = await _embedding_mode(request, headers, coalesce=self.embedding_cache.coalesce)
                    if mode != "bypass":
                        cache_key = await self._cache_key(self.embedding_cache, request, access)
                        if self.embedding_cache.coalesce:
                            embedding_reuse = EmbeddingReuse(self.embedding_cache, cache_key, mode)
                            options["embedding_reuse"] = embedding_reuse
                        elif mode == "use" and (cached := self.embedding_cache.get(cache_key)) is not None:
                            with self.attempts.evidence_context():
                                await unit_execution.admit_embedding_hit(body, target.model, unit_hook)
                            return _embedding_hit(cached)
                elif self.chat_cache is not None and offered is None and path == execution.CHAT:
                    mode = await _chat_mode(request, headers, body)
                    if mode != "bypass":
                        key = await self._cache_key(self.chat_cache, request, access)
                        reuse = chat_reuse.ChatReuse(self.chat_cache, key, mode)
                        options["chat_execute"] = partial(execution.chat_with_reuse, reuse=reuse)
            result = await attempt.run(send, headers, stream=body.get("stream") is True)
            # Usage is already settled. Refuse a blocked reply without retrying.
            # Translated Messages streams check each tool call during conversion.
            if offered is not None and not (via_chat and isinstance(result, GatewayStream)):
                try:
                    choice = body.get("tool_choice")
                    named = isinstance(choice, dict) and choice.get("type") == "function"
                    _check_tools(result, offered, operation, target.family, named=named)
                except ToolPermissionError:
                    return ToolRefusal(messages=path in (PATH_MESSAGES, PATH_COUNT_TOKENS))
            if embedding_reuse is not None and isinstance(result, bytes):
                return _embedding_hit(result)
            if via_chat or path in gemini.POST:
                try:
                    if via_chat:
                        result = messages_reply.convert(result, body["model"], offered=offered)
                    else:
                        result = gemini.convert(result, body["model"])
                except (messages_reply.InvalidChatReply, TypeError, KeyError, ValueError, AttributeError,
                        RecursionError, OverflowError):
                    return CompletedRefusal(refusal_body(request, 502, "Upstream response could not be converted"))
            if path == execution.CHAT and isinstance(result, GatewayStream):
                if not _wants_usage(body):
                    result.chunks = hide_chat_usage(result.chunks)
            response = render(result, attempt)
            if isinstance(response, ProviderStreamResponse):
                # The response owns both releases through downstream disconnect.
                response.lease = attempt.detach()
                response.release_slot, release_slot = release_slot, None
                return response
            cache_status = None
            if reuse is not None:
                cache_status = reuse.status
            elif cache_key is not None and response.status_code == 200:
                cache_status = "miss"
                store = partial(
                    self.embedding_cache.put, cache_key, response.body, body, result.json_body, result.headers,
                )
                if embedding_reuse is None:
                    store()
                elif result.embedding_model_verified is True:
                    embedding_reuse.finish(store)
            if cache_status is not None:
                response.headers["x-forgebench-cache"] = cache_status
                response.headers["cache-control"] = "private, no-store"
            return response
        except UnknownChatModel as exc:
            raise HTTPException(400, "Model is not in the bundled OpenAI Chat catalog") from exc
        except HandBack as exc:
            raise HTTPException(400, "Unsupported chat parameters for this model") from exc
        except GatewayError as exc:
            exc = attempt.fail(exc)
            if exc.upstream and not exc.reply_rejected and (answer := transport.provider_answer.get()):
                answer.billable = False  # The provider reported an error in its 2xx. A retry is up to the client.
            if offered is not None and isinstance(exc, UpstreamContractViolation):
                return ToolRefusal(messages=via_chat)
            return error_response(request, exc, translated=via_chat)
        finally:
            lease = attempt.detach()
            if embedding_reuse is not None:
                # On cancellation, settlement failure or unusable response, just wake waiters.
                embedding_reuse.finish()
            if lease is not None or release_slot is not None:
                await release_request(lease, release_slot)

    async def _cache_key(
        self, cache: EmbeddingCache | chat_reuse.ChatCache, request: Request, access: ClientAccess,
    ) -> bytes:
        return cache.key(
            self.cache_scope, request.state.credential_digest, access.client_id, await request.body()
        )


def _wants_usage(body: dict | PreparedRequest) -> bool:
    if isinstance(body, PreparedRequest):
        return body.wants_usage
    options = body.get("stream_options")
    return isinstance(options, dict) and options.get("include_usage") is True


def _check_tools(
    result: GatewayCompletion | GatewayStream | PassthroughResult, offered: frozenset[str], operation: str, family: str,
    *, named: bool,
) -> None:
    """Check replies before rendering. Wrap timed chunks so validation adds no provider latency."""
    if operation in (PATH_MESSAGES, PATH_COUNT_TOKENS):
        if not isinstance(result, PassthroughResult):
            raise ToolPermissionError("Expected a Messages result")
        if operation == PATH_COUNT_TOKENS:
            result.json_body = checked_messages.count_reply(result.json_body)
        elif result.chunks is None:
            result.json_body = checked_messages.check_reply(result.json_body, offered)
        else:
            result.chunks = checked_messages.check_stream(result.chunks, offered)
    elif isinstance(result, GatewayStream):
        result.chunks = checked_chat_stream.check_stream(result.chunks, offered, azure=family == "azure", named=named)
    elif not isinstance(result, GatewayCompletion):
        raise ToolPermissionError("Expected a Chat result")
    elif family == "openai_compatible":
        result.body = checked_chat_stream.check_reply(result.body, offered, named=named)
    elif family in checked_chat_stream.DIRECT_FAMILIES:
        result.body = checked_chat_stream.check_direct_reply(result.body, offered)
    else:
        # The Anthropic and Gemini adapters build Chat replies themselves.
        check_response_tools(result.body, offered)


def _prepare_deployment(
    group: DeploymentGroup, operation: str, body: dict, headers: Headers,
    token_hook: execution.Admit | None, unit_hook: unit_execution.UnitAdmit | None, *, translated: bool,
) -> tuple[native.PreparedDeployment | None, Callable[..., DeploymentLease]]:
    """Check and size the request if needed. Return its prepared send, if any, and a bound acquire."""
    selector = group.selector
    limited = selector.tpm_limited or selector.input_limited
    if not limited and not translated and operation != PATH_RESPONSES:
        return None, selector.acquire
    prepared = native.prepare_deployment(
        group.targets[0], operation, body, headers, token_hook, unit_hook,
        tpm_limited=selector.tpm_limited, input_limited=selector.input_limited,
        check_upstream=messages_bridge.require_preserved if translated else None,
    )
    if not limited:
        return prepared, selector.acquire
    assert prepared.call is not None
    return prepared, partial(
        selector.acquire, tokens=rate_tokens(prepared.call), input_tokens=prepared.input_tokens,
    )


async def _embedding_mode(request: Request, headers: Headers, *, coalesce: bool) -> str:
    if "idempotency-key" in headers or "pragma" in headers:
        return "bypass"
    if not coalesce:
        return cache_mode(headers.getlist("cache-control"))
    mode = "bypass" if request.scope["query_string"] else request_mode(headers)
    if mode != "bypass":
        try:
            strict_json(await request.body())
        except (ValueError, RecursionError):
            return "bypass"
    return mode


async def _chat_mode(request: Request, headers: Headers, body: dict) -> str:
    if request.scope["query_string"] or not chat_reuse.eligible(body):
        return "bypass"
    mode = request_mode(headers)
    if mode != "bypass":
        try:
            exact = chat_reuse.eligible(strict_json(await request.body()))
        except (ValueError, RecursionError):
            exact = False
        if not exact:
            return "bypass"
    return mode


def _embedding_hit(payload: bytes) -> Response:
    return Response(
        payload, media_type="application/json",
        headers={"x-forgebench-cache": "hit", "cache-control": "private, no-store"},
    )
