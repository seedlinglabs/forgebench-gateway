"""Optional, per-application Prometheus metrics for standalone inference."""

from __future__ import annotations

from contextlib import suppress
from hashlib import sha256
from secrets import compare_digest
from time import monotonic

from fastapi import FastAPI, HTTPException, Request, Response
from starlette._utils import get_route_path
from starlette.concurrency import run_in_threadpool
from starlette.middleware import Middleware
from starlette.requests import ClientDisconnect
from starlette.types import ASGIApp, Message, Receive, Scope, Send


# Only canonical inference routes. Never derive a label from a request value.
_OPERATIONS = {
    "/v1/chat/completions": "chat_completions",
    "/v1/embeddings": "embeddings",
    "/v1/moderations": "moderations",
    "/v1/rerank": "rerank",
    "/v1/ocr": "ocr",
    "/v1/audio/speech": "audio_speech",
    "/v1/audio/transcriptions": "audio_transcriptions",
    "/v1/audio/translations": "audio_translations",
    "/v1/images/generations": "images_generations",
    "/v1/images/edits": "images_edits",
    "/v1/messages": "messages",
    "/v1/messages/count_tokens": "messages_count_tokens",
    "/v1/responses": "responses",
    "/v1/responses/input_tokens": "responses_input_tokens",
    "/v1/responses/compact": "responses_compact",
    "/v1beta/interactions": "interactions",
}
_GEMINI = {
    "generateContent": "gemini_generate",
    "streamGenerateContent": "gemini_stream",
    "countTokens": "gemini_count_tokens",
}
_PREFIX = "forgebench_gateway_"
_BUCKETS = (.005, .01, .025, .05, .1, .25, .5, 1, 2.5, 5, 10, 30, 60, 120, 300)


def _now() -> float | None:
    try:
        return monotonic()
    except Exception:
        return None


def _operation(scope: Scope) -> str | None:
    if scope["type"] != "http" or scope["method"] != "POST":
        return None
    path = get_route_path(scope)
    if path.startswith("/v1beta/models/"):
        model, sep, method = path.removeprefix("/v1beta/models/").rpartition(":")
        if model and sep:
            return _GEMINI.get(method)
    return _OPERATIONS.get(path)


class GatewayMetrics:
    def __init__(self) -> None:
        import prometheus_client as prom

        self.registry = prom.CollectorRegistry()
        labels = ("operation", "outcome")
        self._requests = prom.Counter(
            _PREFIX + "requests_total", "Inference requests by final outcome.",
            labels, registry=self.registry,
        )
        self._active = prom.Gauge(
            _PREFIX + "active_requests", "Inference requests currently in progress.",
            ("operation",), registry=self.registry,
        )
        self._first_body = prom.Histogram(
            _PREFIX + "time_to_first_body_seconds",
            "Seconds until the first non-empty response body send completes.",
            labels, buckets=_BUCKETS, registry=self.registry,
        )
        self._duration = prom.Histogram(
            _PREFIX + "request_duration_seconds", "Seconds through completion of the ASGI request.",
            labels, buckets=_BUCKETS, registry=self.registry,
        )

    def render(self) -> tuple[bytes, str]:
        import prometheus_client as prom

        return prom.generate_latest(self.registry), prom.CONTENT_TYPE_LATEST

    def install(self, app: FastAPI) -> None:
        # Innermost user middleware sees the canonical path only if the app
        # enabled alias rewriting. add_middleware would prepend us instead.
        if app.middleware_stack is not None:
            raise RuntimeError("Cannot install metrics after the application has started")
        app.user_middleware.append(Middleware(_InferenceMetrics, metrics=self))


def install_operator_metrics(
    app: FastAPI, token: str, gateway_token: bytes,
    reserved: set[bytes], batch_key: str | None,
) -> bytes:
    """Reserve a separate operator credential and install a private scrape endpoint."""
    if not token or not token.isascii() or not token.isprintable() or " " in token:
        raise ValueError("FORGEBENCH_GATEWAY_METRICS_TOKEN must contain only visible ASCII characters")
    digest = sha256(token.encode()).digest()
    if digest in reserved or token.encode() == gateway_token or token == batch_key:
        raise ValueError("Use a dedicated FORGEBENCH_GATEWAY_METRICS_TOKEN")
    try:
        collector = GatewayMetrics()
    except ImportError as exc:
        raise ValueError("Install requirements-metrics.txt to enable gateway metrics") from exc

    collector.install(app)
    private = {"Cache-Control": "no-store"}

    @app.get("/metrics", include_in_schema=False)
    async def scrape(request: Request) -> Response:
        auth = request.headers.getlist("authorization")
        if (
            len(auth) != 1 or "x-api-key" in request.headers
            or auth[0][:7].lower() != "bearer "
            or not compare_digest(sha256(auth[0][7:].encode()).digest(), digest)
        ):
            raise HTTPException(401, "Invalid metrics token", headers={**private, "WWW-Authenticate": "Bearer"})
        if request.scope.get("query_string"):
            raise HTTPException(400, "Metrics do not accept parameters", headers=private)
        async for chunk in request.stream():
            if chunk:
                raise HTTPException(400, "Metrics do not accept a body", headers=private)
        payload, content_type = await run_in_threadpool(collector.render)
        return Response(payload, headers={**private, "Content-Type": content_type})

    return digest


class _InferenceMetrics:
    def __init__(self, app: ASGIApp, metrics: GatewayMetrics) -> None:
        self.app = app
        self.metrics = metrics

    async def __call__(self, scope: Scope, receive: Receive, send: Send) -> None:
        operation = _operation(scope)
        if operation is None:
            await self.app(scope, receive, send)
            return

        metrics = self.metrics
        started = _now()
        active = None
        with suppress(Exception):
            gauge = metrics._active.labels(operation)
            gauge.inc()
            active = gauge

        status = None
        first_body = None
        waiting_for_body = started is not None
        complete = False

        async def observe_send(message: Message) -> None:
            nonlocal status, first_body, waiting_for_body, complete
            if message["type"] == "http.response.start":
                status = message["status"]
            await send(message)
            if message["type"] == "http.response.body":
                if waiting_for_body and message.get("body"):
                    waiting_for_body = False
                    first_body = _now()
                if not message.get("more_body", False):
                    complete = True

        # A 200 start alone says nothing about whether a stream finished.
        outcome = "interrupted"
        try:
            await self.app(scope, receive, observe_send)
            if complete and status is not None:
                if 200 <= status < 300:
                    outcome = "success"
                elif 400 <= status < 500:
                    outcome = "denied"
                else:
                    outcome = "error"
        except ClientDisconnect:
            raise
        except Exception:
            if status is None:
                outcome = "error"
            raise
        finally:
            # Keep cleanup independent of each observation, including when
            # the application or the downstream send is already raising.
            finished = _now()
            if active is not None:
                with suppress(Exception):
                    active.dec()
            with suppress(Exception):
                metrics._requests.labels(operation, outcome).inc()
            if started is not None and finished is not None:
                with suppress(Exception):
                    metrics._duration.labels(operation, outcome).observe(finished - started)
            if started is not None and first_body is not None:
                with suppress(Exception):
                    metrics._first_body.labels(operation, outcome).observe(first_body - started)
