"""Standalone HTTP route aliases, request checks and response headers."""

from __future__ import annotations

import logging
import os
import re
from binascii import hexlify
from collections.abc import Awaitable, Callable
from itertools import takewhile

from fastapi import FastAPI, HTTPException, Request
from fastapi.exception_handlers import http_exception_handler
from fastapi.responses import JSONResponse, Response
from starlette._utils import get_route_path
from starlette.exceptions import HTTPException as StarletteHTTPException
from starlette.middleware import Middleware
from starlette.routing import Match, Route as StarletteRoute, Router
from starlette.types import ASGIApp, Message, Receive, Scope, Send

from . import standalone_discovery as discovery
from .body_memory import ROOM, BodyRefused, Room
from .gateway_core.results import PATH_COUNT_TOKENS, PATH_MESSAGES, PATH_RESPONSES_COMPACT
from .providers import cost_estimate, token_counter
from .providers.request_json import strict_json
from .providers.transport import ProviderAnswer, provider_answer


logger = logging.getLogger(f"{__package__}.standalone")

_MESSAGES_PATHS = frozenset((PATH_MESSAGES, PATH_COUNT_TOKENS))
# The outermost wrapper sees the path before UnversionedRoutes rewrites it.
_COMPACT_PATHS = frozenset((PATH_RESPONSES_COMPACT, PATH_RESPONSES_COMPACT.removeprefix("/v1")))
_REQUEST_ID_HEADERS = frozenset((b"x-request-id", b"request-id"))
_CORRELATION_HEADERS = _REQUEST_ID_HEADERS | {b"x-litellm-call-id", b"x-litellm-model-group"}
_GRANTED_ALIAS = "forgebench.gateway.granted_alias"
# Scope key for the send this app received, or None if an inner wrapper may need every message.
DIRECT_SEND = "forgebench_gateway.direct_send"
# LiteLLM maps any body naming invalid_request_error to a 400 before it reads the
# status, so other refusals need their own type. The Anthropic SDK uses these names too.
_ERROR_TYPES = {
    401: "authentication_error", 403: "permission_error", 404: "not_found_error",
    413: "request_too_large", 429: "rate_limit_error",
}


class UnversionedRoutes:
    """Accept selected LiteLLM SDK base paths without duplicating any route handlers."""

    passes_send_through = True

    # Keep this list explicit. In particular, new management endpoints must
    # never become reachable outside an operator's /v1 ingress rules by default.
    _paths = frozenset({
        "/chat/completions", "/embeddings", "/moderations", "/rerank", "/ocr",
        "/audio/speech", "/audio/transcriptions", "/images/generations", "/images/edits",
        "/models", "/responses", "/responses/input_tokens", "/responses/compact",
        "/files", "/batches",
        discovery.CHAT_PARAMS_PATH.removeprefix("/v1"), discovery.KEY_INFO_PATH.removeprefix("/v1"),
        discovery.MODEL_INFO_PATH.removeprefix("/v1"), discovery.MODEL_GROUP_INFO_PATH.removeprefix("/v1"),
        token_counter.PATH.removeprefix("/v1"),
        cost_estimate.PATH.removeprefix("/v1"),
    })
    _item = re.compile(r"/(?:models/.+|responses/[^/]+|files/[^/]+(?:/content)?|batches/[^/]+(?:/cancel)?)")

    def __init__(self, app: ASGIApp) -> None:
        self.app = app

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] == "http":
            path = get_route_path(scope)
            if not path.startswith("/v1/") and (path in self._paths or self._item.fullmatch(path)):
                # Let Starlette resolve the original operation, including
                # resource ownership, method guards and idempotency scope.
                prefix = scope["path"][:-len(path)]
                scope = dict(scope, path=prefix + "/v1" + path, unversioned=True)
                scope.pop("raw_path", None)
        await self.app(scope, receive, send)


class _GrantedAlias:
    """Mutable, because middleware may copy the scope before the handler runs."""

    __slots__ = ("value",)

    def __init__(self) -> None:
        self.value: str | None = None


def record_granted_alias(scope: Scope, alias: str) -> None:
    """Set the public response alias only after the caller's model check passes."""
    if (granted := scope.get(_GRANTED_ALIAS)) is not None:
        granted.value = alias


async def require_unambiguous(request: Request, body: dict, name: str) -> None:
    """Refuse JSON that another parser could read differently from body."""
    try:
        if strict_json(await request.body()) != body:
            raise ValueError
    except (ValueError, RecursionError) as exc:
        raise HTTPException(400, f"Expected unambiguous {name} JSON") from exc


def _with_request_ids(app: ASGIApp, *, litellm_correlation: bool, direct: bool = False) -> ASGIApp:
    """Give every HTTP response a fresh ID in place of any the app or provider set.

    With ``direct``, offer the server's own send for stream bodies. Every wrapper
    inside this one then only looks at the start of a response.
    """
    replaced = _CORRELATION_HEADERS if litellm_correlation else _REQUEST_ID_HEADERS

    async def with_request_id(scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] != "http":
            await app(scope, receive, send)
            return
        if litellm_correlation:
            scope[_GRANTED_ALIAS] = _GrantedAlias()
        scope[DIRECT_SEND] = send if direct else None
        scope[ROOM] = room = Room()
        provider_answer.set(answer := ProviderAnswer())

        def send_with_request_id(message: Message) -> Awaitable[None]:
            if message["type"] == "http.response.start":
                request_id = hexlify(os.urandom(16))
                headers = [
                    header for header in message.get("headers", ())
                    if header[0].lower() not in replaced
                ]
                headers.append((b"x-request-id", request_id))
                path = get_route_path(scope).rstrip("/")
                if path in _MESSAGES_PATHS:
                    headers.append((b"request-id", request_id))
                if litellm_correlation and (alias := scope[_GRANTED_ALIAS].value) is not None:
                    headers.append((b"x-litellm-call-id", request_id))
                    if len(alias) <= 512 and alias.isascii() and alias.isprintable() and alias == alias.strip():
                        headers.append((b"x-litellm-model-group", alias.encode("ascii")))
                if (status := message["status"]) >= 400:
                    # The provider may have billed an answer that failed here, whatever the reason.
                    # Compaction refuses marked retries. Without this, an SDK would retry anyway
                    # and report that refusal instead of the original failure.
                    if (
                        (answer.billable and status >= 500 or answer.refuses_retry or path in _COMPACT_PATHS)
                        and not any(name == b"x-should-retry" for name, _ in headers)
                    ):
                        headers.append((b"x-should-retry", b"false"))
                    if (upstream_id := answer.request_id) is not None:
                        headers.append((b"x-upstream-request-id", upstream_id.encode("ascii")))
                        logger.warning(
                            "Request %s failed with HTTP %d. The provider's request ID is %s",
                            request_id.decode("ascii"), status, upstream_id,
                        )
                message["headers"] = headers
            return send(message)

        try:
            await app(scope, receive, send_with_request_id)
        finally:
            # The server's send refers to this scope. Left in place, every request
            # would wait for the garbage collector, whose pauses delay other requests.
            scope[DIRECT_SEND] = None
            room.release()
            answer.clear()

    return with_request_id


def refusal_body(
    request: Request, status: int, message: str, *, code: str | None = None, param: str | None = None,
) -> dict:
    """Format a local refusal for the SDK that sent the request."""
    kind = _ERROR_TYPES.get(status, "invalid_request_error" if status < 500 else "api_error")
    error = {"message": message, "type": kind}
    if get_route_path(request.scope) in _MESSAGES_PATHS or discovery.wants_anthropic(request):
        return {"type": "error", "error": error}
    return {"error": {**error, "param": param, "code": code}}


async def _refusal(request: Request, exc: StarletteHTTPException) -> Response:
    """Give the gateway's own refusals the error object that SDKs parse.

    Clients written against FastAPI's default body can still read detail.
    """
    status = exc.status_code
    if status < 400 or not isinstance(exc.detail, str):
        return await http_exception_handler(request, exc)
    code = "invalid_api_key" if status == 401 else None
    param = None
    if isinstance(exc, discovery.ModelNotConfigured):
        code, param = "model_not_found", "model"
    elif isinstance(exc, BodyRefused):
        code = exc.code
    body = refusal_body(request, status, exc.detail, code=code, param=param)
    return JSONResponse(body | {"detail": exc.detail}, status_code=status, headers=exc.headers)


_OUTCOME = "forgebench.gateway.outcome"


class RawRoute(StarletteRoute):
    """A POST operation whose handler reads the request itself and always returns a response."""

    def __init__(self, path: str, handler: Callable[[Request], Awaitable[Response]]) -> None:
        self.handler = handler

        async def endpoint(request: Request) -> Response:
            # DirectRoutes may already have run the handler.
            outcome = request.scope.pop(_OUTCOME, None)
            if outcome is None:
                return await handler(request)
            if isinstance(outcome, Exception):
                raise outcome
            return outcome

        super().__init__(path, endpoint, methods=["POST"])

    def matches(self, scope: Scope) -> tuple[Match, Scope]:
        # Record the matched route in the scope, as FastAPI does. Handlers read its path.
        match, child_scope = super().matches(scope)
        if match is not Match.NONE:
            child_scope["route"] = self
        return match, child_scope


class DirectRoutes:
    """Run raw handlers inside the application's middleware but ahead of general routing.

    Only a complete buffered response is sent from here. Exceptions and streams
    continue to the route, so exception handlers apply to them as usual.
    """

    def __init__(self, app: ASGIApp, router: Router) -> None:
        self.app = app
        self.router = router
        # Routes match in order. Stop at the first that could take precedence.
        self.routes = {route.path: route for route in takewhile(lambda r: type(r) is RawRoute, router.routes)}

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        if scope["type"] == "http" and scope["method"] == "POST" and not scope.get("root_path"):
            route = self.routes.get(scope["path"])
            if route is not None:
                scope.update(router=self.router, route=route, endpoint=route.endpoint, path_params={})
                try:
                    outcome = await route.handler(Request(scope, receive, send))
                except Exception as exc:  # noqa: BLE001 - The route raises it again.
                    outcome = exc
                if type(outcome) in (JSONResponse, Response):
                    await outcome(scope, receive, send)
                    return
                scope[_OUTCOME] = outcome
                del outcome  # An exception's traceback refers to this frame.
        await self.app(scope, receive, send)


class StandaloneApp(FastAPI):
    def __init__(self, *, litellm_correlation: bool = False, **options) -> None:
        super().__init__(**options)
        self._litellm_correlation = litellm_correlation
        self.add_exception_handler(StarletteHTTPException, _refusal)

    def build_middleware_stack(self) -> ASGIApp:
        # Wrap the server error middleware too, so framework-generated 500s
        # get the same headers as normal responses.
        configured = self.user_middleware
        self.user_middleware = [*configured, Middleware(DirectRoutes, router=self.router)]
        try:
            stack = super().build_middleware_stack()
        finally:
            self.user_middleware = configured
        return _with_request_ids(
            stack, litellm_correlation=self._litellm_correlation,
            # An added middleware may need to see or change every body message.
            direct=all(getattr(m.cls, "passes_send_through", False) for m in configured),
        )
