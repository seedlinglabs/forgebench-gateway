"""Bounded HTTP/1.1 connection pools for provider requests.

Each origin, owner and event loop has a separate pool. Connections share
a TLS context but never store cookies or follow redirects. The number of
pinned origins is bounded. When all slots are busy, new origins wait within
the pool deadline.

The request deadline covers pool acquisition, connection, upload, headers
and the buffered body or first stream chunk. Subsequent reads use an idle
timeout. Close each loop's pools with ``aclose_clients`` at shutdown.

Before the first chunk, transport errors have no HTTP status. Provider
errors retain their status and masked headers even when the error body
cannot be decoded safely. After streaming starts, a read error propagates
to the caller so it can account for a partial response.
"""

from __future__ import annotations

import asyncio
import logging
import os
import re
import socket
import ssl
import sys
import weakref
import zlib
from asyncio import sleep
from collections import OrderedDict
from contextlib import asynccontextmanager, contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
from functools import cache, cached_property, lru_cache
from http.cookiejar import CookieJar, DefaultCookiePolicy
from ipaddress import ip_address
from typing import AsyncIterator, Awaitable, Callable, Iterable, Mapping, Optional, Protocol
from urllib.parse import urlsplit
from urllib.request import getproxies, proxy_bypass

import httpx
from anyio import CancelScope

from ..gateway_core import budget_evidence
from ..gateway_core.errors import GatewayError
from . import errors
from .streams import NativeUsageEvidence

CONNECT_TIMEOUT_S = 5.0  # as LiteLLM's provider clients; also the longest wait for a pooled connection
# Per origin and event loop. LiteLLM's provider pool allows 500 connections per host and keeps them 120 s.
MAX_CONNECTIONS = 500
MAX_KEEPALIVE_CONNECTIONS = 200
KEEPALIVE_EXPIRY_S = 120.0  # an idle connection is not reused after this; aiohttp may close it up to 120 s later
# Unlike the built-in providers, registered customer authorities are unbounded.
MAX_PINNED_ORIGINS = 64
MAX_PINNED_KEEPALIVE_CONNECTIONS = 8

# Bound both wire and decoded diagnostics before JSON parsing or credential masking.
MAX_ERROR_BODY_BYTES = 64 * 1024
_HTTPX_LOG = logging.getLogger("httpx")
_OMITTED_ERROR = b"Provider error body omitted"

_QUICKACK = getattr(socket, "TCP_QUICKACK", None) if sys.platform == "linux" else None
_STREAM_QUICKACK = "forgebench_stream_quickack"
# Response extension for a transport whose stream has read(idle). It skips HTTPX's nested iterators.
_DIRECT_STREAM = "forgebench_direct_stream"

_DIRECT_CONNECTIONS_REQUIRED = (
    "FORGEBENCH_GATEWAY_HTTP_TRANSPORT=aiohttp requires direct provider connections. "
    "Use httpx when an outbound HTTP, HTTPS, or ALL proxy is required."
)

_Pools = dict[tuple[str, str | None], httpx.AsyncClient]
_clients: weakref.WeakKeyDictionary[asyncio.AbstractEventLoop, _Pools] = weakref.WeakKeyDictionary()
MockProvider = Callable[[httpx.Request], httpx.Response | Awaitable[httpx.Response]]
_Binding = tuple[_Pools | httpx.AsyncClient | None, str | None]
_current_pools: ContextVar[_Binding] = ContextVar("provider_pools", default=(None, None))


class _ProviderCookies(httpx.Cookies):
    def extract_cookies(self, response: httpx.Response) -> None:
        """Ignore Set-Cookie before HTTPX builds the cookie-jar adapters."""


class _ProviderClient(httpx.AsyncClient):
    @cached_property
    def cookies(self) -> httpx.Cookies:
        # Preserve the deny-all jar even when a caller inspects the client directly.
        return _ProviderCookies(super().cookies.jar)


class ClientPools:
    """A standalone application's provider pools, independent of its siblings.

    ASGI lifespan and requests can run in separate tasks. Bind explicitly on
    each request so its sends, retries and stream tasks all see the same pools.
    """

    def __init__(self, *, mock_provider: MockProvider | None = None, transport_name: str | None = None) -> None:
        self._transport_name = _transport_name(transport_name)
        validate_configuration(self._transport_name)
        self._mock_provider = mock_provider
        self._loops: dict[asyncio.AbstractEventLoop, _Pools | httpx.AsyncClient] = {}

    @asynccontextmanager
    async def lifespan(self):
        loop = asyncio.get_running_loop()
        if loop in self._loops:
            raise RuntimeError("Provider pools already started on this loop")
        if self._mock_provider is not None:
            async with _ProviderClient(
                transport=httpx.MockTransport(self._mock_provider), trust_env=False,
                cookies=CookieJar(policy=DefaultCookiePolicy(allowed_domains=())),
            ) as mock:
                self._loops[loop] = mock
                try:
                    yield
                finally:
                    del self._loops[loop]
            return
        self._loops[loop] = {}
        try:
            yield
        finally:
            await _close_pools(self._loops.pop(loop))

    def bind(self) -> "_BoundPools":
        return _BoundPools(self)


class _BoundPools:
    """A plain context manager, because every request enters it."""

    __slots__ = ("_owner", "_token")

    def __init__(self, owner: ClientPools) -> None:
        self._owner = owner

    def __enter__(self) -> None:
        # Embedders with no ASGI lifespan retain explicit aclose_clients().
        owner = self._owner
        pools = owner._loops.get(asyncio.get_running_loop())
        if pools is None and owner._mock_provider is not None:
            raise RuntimeError("The mock provider requires an active application lifespan")
        self._token = _current_pools.set((pools, owner._transport_name))

    def __exit__(self, *_) -> None:
        _current_pools.reset(self._token)


def _transport_name(name: str | None) -> str:
    return os.environ.get("FORGEBENCH_GATEWAY_HTTP_TRANSPORT", "httpx") if name is None else name


def _aiohttp_backend(name: str | None = None) -> type[httpx.AsyncBaseTransport] | None:
    name = _transport_name(name)
    if name == "httpx":
        return None
    if name != "aiohttp":
        raise ValueError("FORGEBENCH_GATEWAY_HTTP_TRANSPORT must be httpx or aiohttp")
    try:
        from .aiohttp_transport import AiohttpTransport
    except ImportError:
        raise RuntimeError(
            "FORGEBENCH_GATEWAY_HTTP_TRANSPORT=aiohttp requires the optional dependencies "
            "in requirements-transport.txt"
        ) from None
    return AiohttpTransport


def validate_configuration(name: str | None = None) -> None:
    """Check the transport at startup without opening a pool or loading TLS."""
    if _aiohttp_backend(name) is None:
        try:
            httpx.AsyncClient(verify=ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT))
        except (httpx.InvalidURL, ValueError, ImportError):
            raise ValueError(
                "Cannot use the proxy variables. Check HTTP_PROXY, HTTPS_PROXY, ALL_PROXY and NO_PROXY. "
                "NO_PROXY can't hold IPv6 ranges."
            ) from None
        return
    # Provider destinations need not be known at startup. A host-specific
    # exclusion cannot guarantee direct connections for the whole gateway.
    proxies = getproxies()
    if proxies.get("no") != "*" and any(proxies.get(scheme) for scheme in ("http", "https", "all")):
        raise ValueError(_DIRECT_CONNECTIONS_REQUIRED + " Set NO_PROXY=* to bypass all proxies.")


@cache
def _tls() -> ssl.SSLContext:
    """One TLS context for every pool: building one loads the CA bundle, which costs milliseconds."""
    return httpx.create_ssl_context()


class _PoolSlots:
    """Loop-local HTTP/1.1 capacity. Only saturated callers allocate a waiter or timer."""

    def __init__(self, maximum: int):
        self._available = maximum
        self._waiters: OrderedDict[asyncio.Future[None], None] = OrderedDict()
        self.closed = False

    async def acquire(self, timeout: float | None) -> None:
        if self.closed:
            raise httpx.PoolTimeout("Provider pool closed")
        if self._available:
            self._available -= 1
            return

        waiter = asyncio.get_running_loop().create_future()
        self._waiters[waiter] = None
        try:
            async with asyncio.timeout(timeout):
                await waiter
        except (asyncio.CancelledError, TimeoutError) as exc:
            # Cancellation or expiry can land after release handed us the slot.
            if not waiter.cancelled() and not self.closed:
                self.release()
            if isinstance(exc, TimeoutError):
                raise httpx.PoolTimeout("Provider pool timed out") from exc
            raise
        finally:
            self._waiters.pop(waiter, None)
        if self.closed:
            raise httpx.PoolTimeout("Provider pool closed")

    def release(self) -> None:
        while self._waiters:
            waiter, _ = self._waiters.popitem(last=False)
            if not waiter.done():
                waiter.set_result(None)
                return
        self._available += 1

    def close(self) -> None:
        self.closed = True
        for waiter in self._waiters:
            if not waiter.done():
                waiter.set_result(None)
        self._waiters.clear()


@dataclass
class _PinnedPool:
    transport: httpx.AsyncHTTPTransport
    slots: _PoolSlots
    users: int = 0


class _LeasedStream(httpx.AsyncByteStream):
    """Keep the origin busy until HTTPX closes the response, including on EOF."""

    def __init__(self, stream: httpx.AsyncByteStream, release: Callable[[], None]):
        self._stream = stream
        self._release: Callable[[], None] | None = release

    def __aiter__(self) -> AsyncIterator[bytes]:
        return self._stream.__aiter__()

    async def aclose(self) -> None:
        release, self._release = self._release, None
        if release is not None:
            try:
                await self._stream.aclose()
            finally:
                release()


class _DirectClient(_ProviderClient):
    """An aiohttp pool that can also send complete requests without HTTPX's client layers."""

    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        self.buffered_post = kwargs["transport"].request_type
        self.destination = kwargs["transport"].destination
        self.default_headers = tuple(self.headers.multi_items())

    async def send_buffered(self, request) -> httpx.Response:
        if self.is_closed:
            raise RuntimeError("Cannot send a request, as the client has been closed.")
        response = await self._transport.post(request)
        if response.has_redirect_location:
            # HTTPX rejects a redirect it cannot parse, even when it will not follow it.
            try:
                self._build_redirect_request(
                    httpx.Request("POST", request.url, headers=request.headers, content=request.content), response,
                )
            except BaseException:
                await response.aclose()
                raise
        return response


class _OriginClient(_ProviderClient):
    """Queue before HTTPcore, which can reassign pending requests even after aclose."""

    def __init__(self, **kwargs):
        super().__init__(**kwargs)
        self._slots = _PoolSlots(MAX_CONNECTIONS)

    async def _send_single_request(self, request: httpx.Request) -> httpx.Response:
        # Gate the actual dispatch, after request hooks. Leave HTTPX's environment
        # proxy mounts, no-proxy matching and transport selection intact.
        await self._slots.acquire(request.extensions["timeout"].get("pool"))
        try:
            response = await super()._send_single_request(request)
        except BaseException:
            self._slots.release()
            raise
        if response.is_closed:
            self._slots.release()
        else:
            response.stream = _LeasedStream(response.stream, self._slots.release)
        return response

    async def aclose(self) -> None:
        self._slots.close()
        await super().aclose()

    async def __aexit__(self, *args) -> None:
        self._slots.close()
        await super().__aexit__(*args)


class _PinnedTransport(httpx.AsyncBaseTransport):
    """One per loop. HTTPcore pools by dial IP and port, so isolate TLS names here."""

    def __init__(self, limits: httpx.Limits):
        self._limits = limits
        self._pools: dict[tuple[str, int], _PinnedPool] = {}
        self._changed = asyncio.Event()
        self._closing: dict[tuple[str, int], asyncio.Task[None]] = {}
        self._closed = False

    def _release(self, pool: _PinnedPool) -> None:
        pool.users -= 1
        if not pool.users:
            self._changed.set()

    def _retire(self, key: tuple[str, int], pool: _PinnedPool) -> asyncio.Task[None]:
        # Keep counting this slot until close finishes, even if the request
        # that triggered eviction is cancelled. Coalesce misses for one key.
        def finished(task):
            del self._closing[key]
            self._changed.set()
            if not task.cancelled():
                task.exception()  # The original waiter may have gone away.

        task = asyncio.create_task(pool.transport.aclose())
        self._closing[key] = task
        task.add_done_callback(finished)
        return task

    async def _acquire(self, key: tuple[str, int]) -> _PinnedPool:
        # All mutations up to the next await are atomic on this loop. Move
        # hits to the end so the first idle entry is the least recently used.
        while not self._closed:
            pool = self._pools.pop(key, None)
            if pool is None and len(self._pools) + len(self._closing) < MAX_PINNED_ORIGINS:
                pool = _PinnedPool(
                    httpx.AsyncHTTPTransport(verify=_tls(), limits=self._limits, trust_env=False),
                    _PoolSlots(MAX_CONNECTIONS),
                )
            if pool is not None:
                self._pools[key] = pool
                pool.users += 1
                return pool

            victim = next((k for k, p in self._pools.items() if not p.users), None)
            if victim is not None and key not in self._closing:
                await asyncio.shield(self._retire(key, self._pools.pop(victim)))
            else:
                self._changed.clear()
                await self._changed.wait()
        raise httpx.PoolTimeout("Pinned provider transport closed")

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        key = (request.extensions["sni_hostname"], request.url.port or 443)
        try:
            async with asyncio.timeout(request.extensions["timeout"]["pool"]):
                pool = await self._acquire(key)
                try:
                    await pool.slots.acquire(None)
                except BaseException:
                    self._release(pool)
                    raise
        except TimeoutError as exc:
            raise httpx.PoolTimeout("Pinned provider pools busy") from exc

        def release():
            pool.slots.release()
            self._release(pool)

        try:
            response = await pool.transport.handle_async_request(request)
        except BaseException:
            release()
            raise
        response.stream = _LeasedStream(response.stream, release)
        return response

    async def aclose(self) -> None:
        self._closed = True
        self._changed.set()
        pools, self._pools = self._pools, {}
        for pool in pools.values():
            pool.slots.close()
        await asyncio.gather(*self._closing.values(), *(p.transport.aclose() for p in pools.values()))


def client(origin: str, *, pinned: bool = False) -> httpx.AsyncClient:
    """This loop's pooled client for ``origin`` (``scheme://host[:port]``)."""
    clients, transport_name = _current_pools.get()
    if clients is None:
        clients = _clients.setdefault(asyncio.get_running_loop(), {})
    elif isinstance(clients, httpx.AsyncClient):
        # A mock handles all origins. Never replace a closed mock with a live pool.
        return clients
    # Pinned requests share only the HTTPX facade. Its transport leases
    # separate connection pools by original TLS authority.
    # Without an ASGI lifespan different apps can share the loop registry.
    pool_key = ("pinned", None) if pinned else (origin, transport_name)
    pool = clients.get(pool_key)
    if pool is None or pool.is_closed:
        # Only HTTPX honors the explicit sni_hostname request extension.
        backend = None if pinned else _aiohttp_backend(transport_name)
        # aiohttp finds an idle connection in constant time, so it can keep every one.
        # Otherwise each request above the idle limit pays for a new TLS handshake.
        # HTTPcore scans its whole pool for each request.
        limits = httpx.Limits(
            max_connections=MAX_CONNECTIONS,
            max_keepalive_connections=(MAX_PINNED_KEEPALIVE_CONNECTIONS if pinned
                                       else MAX_KEEPALIVE_CONNECTIONS if backend is None else MAX_CONNECTIONS),
            keepalive_expiry=KEEPALIVE_EXPIRY_S,
        )
        adapter: httpx.AsyncBaseTransport | None = _PinnedTransport(limits) if pinned else None
        if backend is not None:
            url = urlsplit(origin)
            proxies = getproxies()
            if (proxies.get(url.scheme) or proxies.get("all")) and not proxy_bypass(url.netloc):
                raise ValueError(_DIRECT_CONNECTIONS_REQUIRED)
            adapter = backend(verify=_tls(), limits=limits)
        client_type = _OriginClient if adapter is None else _ProviderClient if backend is None else _DirectClient
        pool = client_type(
            verify=_tls(),
            cookies=CookieJar(policy=DefaultCookiePolicy(allowed_domains=())),
            limits=limits,
            transport=adapter,
            trust_env=not pinned,
            follow_redirects=False,
        )
        clients[pool_key] = pool
    return pool


async def aclose_clients() -> None:
    """Close this loop's provider pools (app shutdown)."""
    try:
        loop = asyncio.get_running_loop()
    except RuntimeError:
        return
    await _close_pools(_clients.pop(loop, {}))


async def _close_pools(clients: _Pools) -> None:
    closing = [pool.aclose() for pool in clients.values() if not pool.is_closed]
    if not closing:
        return
    # Removed registries cannot be revisited. Drain every origin, even when
    # one close fails or the lifespan task is cancelled during shutdown.
    results = await _drain_close(asyncio.gather(*closing, return_exceptions=True))
    for result in results:
        if isinstance(result, BaseException):
            raise result


async def _drain_close(closing: asyncio.Future):
    cancelled = None
    # ASGI disconnects can cancel every checkpoint until the enclosing
    # cancel scope exits. Avoid spinning while socket shutdown finishes.
    with CancelScope(shield=True):
        while not closing.done():
            try:
                await asyncio.shield(closing)
            except asyncio.CancelledError as exc:
                cancelled = exc
            except Exception:
                break
    if cancelled is not None:
        if not closing.cancelled():
            closing.exception()
        try:
            raise cancelled
        finally:
            # The traceback includes this frame and its caller's stream.
            del cancelled
    return closing.result()


@lru_cache(maxsize=256)
def _origin(url: str) -> str:
    parts = urlsplit(url)
    return f"{parts.scheme}://{parts.netloc}"


@lru_cache(maxsize=256)
def _url(url: str) -> httpx.URL:
    """Parse each provider endpoint once. httpx.URL is immutable."""
    return httpx.URL(url)


@lru_cache(maxsize=256)
def _header_template(authority: bytes, names: tuple[str, ...], defaults: tuple) -> list | None:
    """Return (wire name, caller's name or fixed value) in the order HTTPX sends them.

    HTTPX puts Host first, then the client's defaults, then the caller's headers
    and Content-Length. None leaves an unusual combination to HTTPX.
    """
    lowered = [name.lower() for name in names]
    if (
        not authority or len(set(lowered)) != len(lowered)
        or not {"host", "content-length", "transfer-encoding", "cookie"}.isdisjoint(lowered)
        or not all(name.isascii() for name in names)
    ):
        return None
    fixed = [("host", authority.decode("ascii"))]
    fixed += [(name, value) for name, value in defaults if name not in lowered]
    return [(name, None, value) for name, value in fixed] + [
        (lower, name, None) for lower, name in zip(lowered, names)
    ]


def _buffered_post(pool: httpx.AsyncClient, url: str, headers: Mapping[str, str], content: bytes, connect: float):
    """Build the request HTTPX would send through the aiohttp transport, without its generic layers.

    Return None if any of those layers could change the request or report on it.
    """
    direct = getattr(pool, "buffered_post", None)
    if direct is None or not content or type(content) is not bytes or _HTTPX_LOG.isEnabledFor(logging.INFO):
        return None
    destination = pool.destination(url)
    if destination is None:
        return None
    template = _header_template(destination[0].netloc, tuple(headers), pool.default_headers)
    if template is None:
        return None
    wire = []
    for name, source, value in template:
        if source is not None:
            value = headers[source]
            if type(value) is not str or not value.isascii():
                return None
        wire.append((name, value))
    wire.append(("content-length", str(len(content))))
    return direct(destination, wire, content, connect)


def _request(
    url: str, headers: Mapping[str, str], content: bytes, timeout: float, *, pin: str | None = None,
) -> tuple[httpx.AsyncClient, httpx.Request]:
    limit = min(CONNECT_TIMEOUT_S, timeout)
    deadlines = httpx.Timeout(timeout, connect=limit, pool=limit)
    if pin is None:
        pool = client(_origin(url))
        return pool, pool.build_request("POST", _url(url), headers=headers, content=content, timeout=deadlines)

    # Authorization is the caller's responsibility. Dial exactly its validated
    # literal with no lookup, redirects or environment proxy. Keep the original
    # authority for HTTP Host, SNI and certificate validation.
    original = httpx.URL(url)
    if (original.scheme != "https" or not original.host or original.userinfo or
            not isinstance(pin, str) or "%" in pin or original.fragment):
        raise ValueError("Pinned requests require a valid HTTPS authority and literal IP")
    address = str(ip_address(pin))
    authority = original.netloc.decode("ascii")
    pool = client(f"https://{authority}", pinned=True)
    request = pool.build_request(
        "POST", original.copy_with(host=address), headers=headers, content=content, timeout=deadlines,
        extensions={"sni_hostname": original.raw_host.decode("ascii")},
    )
    request.headers["host"] = authority
    return pool, request


_stream_idle = ContextVar[float | None]("native_stream_idle", default=None)
_attempts = ContextVar[int | None]("native_max_attempts", default=None)
_response_retries = ContextVar[bool]("allow_response_retries", default=True)


class DispatchTracker:
    """Conservatively mark a request once the HTTP client may transmit it."""

    started = False


_REQUEST_ID_NAMES = ("x-request-id", "request-id", "x-amzn-requestid", "apim-request-id")
_REQUEST_ID = re.compile(r"[A-Za-z0-9._:-]{1,128}")


class ProviderAnswer:
    """The last answer that a provider gave to one client request."""

    __slots__ = ("_response", "_secrets", "billable")

    def __init__(self) -> None:
        self._response: httpx.Response | None = None
        self._secrets: tuple[str, ...] | None = ()
        self.billable = False  # It was a 2xx, so repeating the request could be billed twice.

    def note(self, response: httpx.Response, secrets: Iterable[str]) -> None:
        self._response = response
        self._secrets = secrets if type(secrets) in (tuple, list) else None  # Never use up an iterator.
        self.billable = response.is_success

    def clear(self) -> None:
        self._response = None

    @property
    def refuses_retry(self) -> bool:
        response = self._response
        return response is not None and not response.is_success and response.headers.get("x-should-retry") == "false"

    @property
    def request_id(self) -> str | None:
        """The provider's own ID for the request, if it is safe to pass on."""
        if self._response is None or self._secrets is None:
            return None
        for name in _REQUEST_ID_NAMES:
            if (value := self._response.headers.get(name)) is not None:
                safe = _REQUEST_ID.fullmatch(value) and errors.mask(value, self._secrets) == value
                return value if safe else None
        return None


# The outermost wrapper of each request puts one here.
provider_answer: ContextVar[ProviderAnswer | None] = ContextVar("provider_answer", default=None)


def note_answer(response: httpx.Response, secrets: Iterable[str]) -> None:
    if (answer := provider_answer.get()) is not None:
        answer.note(response, secrets)

_tracker = ContextVar[DispatchTracker | None]("native_dispatch_tracker", default=None)


@contextmanager
def track_dispatch():
    tracker = DispatchTracker()
    token = _tracker.set(tracker)
    try:
        yield tracker
    finally:
        _tracker.reset(token)


@contextmanager
def track_retry():
    """Track another send apart. A request counts as sent if any of its sends does."""
    earlier = _tracker.get()
    with track_dispatch() as tracker:
        try:
            yield tracker
        finally:
            if earlier is not None and tracker.started:
                earlier.started = True


def in_native_dispatch() -> bool:
    return _attempts.get() is not None


def response_retries_allowed() -> bool:
    """Tell provider adapters whether they may retry an upstream rejection."""
    return _response_retries.get()


class native_attempts:
    """Set retry and stream limits for the duration of one dispatch."""

    __slots__ = ("_values", "_tokens")

    def __init__(self, limit: int, *, stream_idle: float | None = None, allow_response_retries: bool = True):
        if type(limit) is not int or not 1 <= limit <= 3:
            raise ValueError("Expected 1 to 3 native attempts")
        self._values = limit, stream_idle, allow_response_retries

    def __enter__(self) -> None:
        limit, stream_idle, allow_response_retries = self._values
        self._tokens = (
            _attempts.set(limit), _stream_idle.set(stream_idle),
            None if allow_response_retries else _response_retries.set(False),
        )

    def __exit__(self, *_) -> None:
        attempts, idle, response = self._tokens
        if response is not None:
            _response_retries.reset(response)
        _stream_idle.reset(idle)
        _attempts.reset(attempts)


class _ConnectionProof:
    """Fail closed if HTTPcore does not report a direct TCP/TLS failure."""

    def __init__(self):
        self.events = []

    async def __call__(self, event, info):
        self.events.append(event)

    def failed_before_send(self):
        return self.events in (
            ["connection.connect_tcp.started", "connection.connect_tcp.failed"],
            ["connection.connect_tcp.started", "connection.connect_tcp.complete",
             "connection.start_tls.started", "connection.start_tls.failed"],
        )


async def _open_response(pool, request: httpx.Request, *, alternates) -> httpx.Response:
    tracker = _tracker.get()
    limit = _attempts.get() or 1
    if alternates:
        limit = min(limit, 1 + len(alternates))
    buffered = not isinstance(request, httpx.Request)
    if limit == 1 and tracker is None:
        return await (pool.send_buffered(request) if buffered else pool.send(request, stream=True))

    previously_sent = tracker is not None and tracker.started
    # Only retry failures before transmission. Keep all attempts inside the
    # caller's single deadline and never include body reads in this catch.
    for attempt in range(1, limit + 1):
        if alternates:
            proof = _ConnectionProof()
            request.extensions["trace"] = proof
        if tracker is not None:
            tracker.started = True
        try:
            response = await (pool.send_buffered(request) if buffered else pool.send(request, stream=True))
            break
        except (httpx.ConnectError, httpx.ConnectTimeout, httpx.PoolTimeout) as exc:
            if alternates and (
                previously_sent or isinstance(exc, httpx.PoolTimeout)
                or not proof.failed_before_send()
            ):
                raise
            if tracker is not None:
                # Preserve any earlier send, e.g. an Anthropic history retry.
                tracker.started = previously_sent
            if attempt == limit or pool.is_closed:
                raise
            await sleep(0.05 * attempt)
            if pool.is_closed:
                raise
            if alternates:
                url, headers = alternates[attempt - 1]
                parts = urlsplit(url)
                pool = client(f"{parts.scheme}://{parts.netloc}")
                extensions = {"timeout": request.extensions["timeout"].copy()}
                if request.extensions.get(_STREAM_QUICKACK):
                    extensions[_STREAM_QUICKACK] = True
                request = pool.build_request(
                    "POST", url, headers=headers, content=request.content,
                    extensions=extensions,
                )
                continue
            if buffered:
                continue
            request = httpx.Request(
                request.method, request.url, headers=request.headers,
                content=request.content, extensions=request.extensions,
            )
    return response


def _decode_error(body: bytearray, encoding: str) -> bytes:
    # HTTPX decodes an entire network chunk before yielding any bytes. Limit
    # decompression itself so even a tiny compressed error cannot expand freely.
    if encoding == "identity":
        return bytes(body)
    if encoding not in ("gzip", "deflate"):
        return _OMITTED_ERROR
    # Some providers send raw DEFLATE without its zlib wrapper.
    formats = (16 + zlib.MAX_WBITS,) if encoding == "gzip" else (zlib.MAX_WBITS, -zlib.MAX_WBITS)
    for window in formats:
        decoder = zlib.decompressobj(window)
        try:
            decoded = decoder.decompress(body, MAX_ERROR_BODY_BYTES + 1)
        except zlib.error:
            continue
        if decoder.eof and not decoder.unused_data and len(decoded) <= MAX_ERROR_BODY_BYTES:
            return decoded
        break
    return _OMITTED_ERROR


def header_dict(response: httpx.Response) -> dict[str, str]:
    """Return dict(response.headers) in one pass. Mapping lookups rescan every header."""
    raw = getattr(response, "raw_headers", None)
    if raw is not None:
        result: dict[str, str] = {}
        try:
            for name, value in raw:
                key, text = name.decode("ascii").lower(), value.decode("ascii")
                result[key] = f"{result[key]}, {text}" if key in result else text
            return result
        except UnicodeDecodeError:
            pass  # HTTPX picks one encoding for all headers.
    return dict(response.headers.items())


async def _error_body(response: httpx.Response) -> bytes:
    """Only expose complete diagnostics. A prefix could end halfway through a credential."""
    if response.is_stream_consumed:  # Already decoded by a response hook or mock.
        body = response.content
        return body if len(body) <= MAX_ERROR_BODY_BYTES else _OMITTED_ERROR

    declared = response.headers.get("content-length")
    if declared is not None:
        try:
            if int(declared) > MAX_ERROR_BODY_BYTES:
                return _OMITTED_ERROR
        except ValueError:
            return _OMITTED_ERROR

    raw = bytearray()
    async for chunk in response.aiter_raw():
        if len(raw) + len(chunk) > MAX_ERROR_BODY_BYTES:
            return _OMITTED_ERROR
        raw.extend(chunk)
    return _decode_error(raw, response.headers.get("content-encoding", "identity").strip().lower())


def _ack_stream_headers(network_stream) -> None:
    """Avoid a delayed ACK holding up the provider's first small SSE write.

    Linux makes this a one-shot hint. Apply it after headers, since receiving
    the preceding response can change ACK mode on a reused connection.
    """
    if _QUICKACK is None or network_stream is None:
        return
    try:
        sock = network_stream.get_extra_info("socket")
        if (sock is not None and sock.family in (socket.AF_INET, socket.AF_INET6)
                and sock.type == socket.SOCK_STREAM and sock.proto in (0, socket.IPPROTO_TCP)):
            sock.setsockopt(socket.IPPROTO_TCP, _QUICKACK, 1)
    except (AttributeError, OSError, NotImplementedError, ValueError):
        # Optional socket access varies by transport and event loop.
        pass


async def _close_response(response: httpx.Response) -> None:
    try:
        if not response.is_closed:
            # A downstream disconnect must not cancel upstream socket cleanup.
            with CancelScope(shield=True):
                await response.aclose()
    finally:
        # HTTPX's bound stream points back to the response, keeping the
        # request body alive until cyclic collection even after a full read.
        response.stream = httpx.ByteStream(b"")
        response.extensions.pop(_DIRECT_STREAM, None)


async def _connect(
    pool, request: httpx.Request, *, stream: bool, alternates=(), secrets: Iterable[str] = (),
    observe_error: Callable[[httpx.Response, bytes], None] | None = None,
    on_accept: Callable[[], None] | None = None,
) -> httpx.Response:
    # Count sends even if no response arrives. A second possible transmission
    # makes a single provider receipt ambiguous for manual spend reconciliation.
    tracker = _tracker.get()
    previously_sent = tracker is not None and tracker.started
    capturing = budget_evidence.current() is not None
    if capturing:
        budget_evidence.sent()
    quickack = stream and _QUICKACK is not None
    if quickack:
        request.extensions[_STREAM_QUICKACK] = True
    response = await _open_response(pool, request, alternates=alternates)
    if capturing:
        budget_evidence.observe(request.url, response.headers, secrets=secrets)
    note_answer(response, secrets)
    if on_accept is not None and response.is_success:
        on_accept()
    if stream and response.is_success:
        if quickack and response.extensions.get("http_version", b"HTTP/1.1") in (b"HTTP/1.0", b"HTTP/1.1"):
            _ack_stream_headers(response.extensions.get("network_stream"))
        return response  # The stream now owns the connection.
    try:
        if not response.is_success:
            try:
                body = await _error_body(response)
            except httpx.HTTPError:
                if not stream:
                    raise
                body = b""  # Stream diagnostics are best effort once the status arrives.
            if observe_error is not None:
                # Only the bounded, fully decoded diagnostic. Never attach raw bodies to exceptions.
                observe_error(response, body)
            error = errors.http_error(response, body, secrets=secrets, openai=request.url.host == "api.openai.com")
            if error.turned_away and tracker is not None:
                tracker.started = previously_sent  # A client may repeat this request under the same key.
            raise error
        await response.aread()
        return response
    except (httpx.HTTPError, TimeoutError, asyncio.CancelledError):
        if observe_error is not None:
            # A header can still identify the attempt. Never parse a partial body.
            observe_error(response, b"")
        raise
    finally:
        await _close_response(response)


async def send(
    url: str, *, headers: Mapping[str, str], content: bytes, timeout: float, secrets: Iterable[str] = (),
    alternates=(), pin: str | None = None,
    observe_error: Callable[[httpx.Response, bytes], None] | None = None,
) -> httpx.Response:
    """POST ``content`` and read the whole 2xx answer within ``timeout``. ``secrets`` are masked in any error."""
    if pin is not None and alternates:
        raise ValueError("A pinned request cannot change destination")
    request = None
    if pin is None and not alternates:
        pool = client(_origin(url))
        request = _buffered_post(pool, url, headers, content, min(CONNECT_TIMEOUT_S, timeout))
    if request is None:
        pool, request = _request(url, headers, content, timeout, pin=pin)
    accepted = False

    def on_accept() -> None:
        nonlocal accepted
        accepted = True

    try:
        async with asyncio.timeout(timeout):
            return await _connect(pool, request, stream=False, alternates=alternates, secrets=secrets,
                                  observe_error=observe_error, on_accept=on_accept)
    except (httpx.HTTPError, TimeoutError) as exc:
        raise errors.transport_error(exc, secrets=secrets, accepted=accepted) from exc


class Translator(Protocol):
    """Turns a provider's stream into the one the leaf returns. ``feed`` takes each network chunk and returns the
    bytes to relay (``b""`` for none yet); ``finish`` returns the last bytes once the body has ended. Either may
    raise ``GatewayError``. Its ``delivered`` is the output of earlier events in the same read, if any. ``streams``
    has the readers to build one on."""

    def feed(self, chunk: bytes) -> bytes: ...

    def finish(self) -> bytes: ...


class ProviderStream:
    """An open 2xx stream: the provider's ``response`` (status, headers) and the relayed bytes, as an async
    iterator to hand to the leaf's result as its ``chunks``. :meth:`aclose` closes the connection whether or not
    the stream was read, and is safe to repeat. A connection closed before its body ended is not reused, so the
    provider sees the client go away at once."""

    def __init__(
        self, response: httpx.Response, first: Optional[bytes], rest: AsyncIterator[bytes],
        *, translator: Optional[Translator] = None,
    ) -> None:
        self.response = response
        self._first = first
        self._rest = rest
        self._close_task: asyncio.Task[None] | None = None
        self._translator = translator if isinstance(translator, NativeUsageEvidence) else None
        self.usage_final = False
        self.private_usage = None

    def __aiter__(self) -> "ProviderStream":
        return self

    def end_errors_with(self, event: Callable[[httpx.HTTPError], bytes]) -> bool:
        """Finish a broken stream with ``event(exc)`` instead of raising. False if this stream cannot."""
        if not isinstance(self._rest, _DirectRelay):
            return False
        self._rest.on_error = event
        return True

    def __anext__(self) -> Awaitable[bytes]:
        if self._first is None and self._translator is None:
            return self._rest.__anext__()
        return self._next()

    async def _next(self) -> bytes:
        if self._first is not None:
            first, self._first = self._first, None
            return first
        try:
            return await self._rest.__anext__()
        except StopAsyncIteration:
            # A translated terminal can be prefetched. Only natural exhaustion
            # establishes that the consumer received the complete response.
            if self._translator is not None:
                self.usage_final = self._translator.usage_final is True
                if self.usage_final:
                    self.private_usage = self._translator.private_usage
                self._translator = None
            raise

    async def aclose(self) -> None:
        self._first = None
        self._translator = None
        if self._close_task is None:
            if self.response.is_closed:
                await self._rest.aclose()
                return
            self._close_task = asyncio.create_task(self._close())

        # Response.aclose marks the response closed before HTTPcore closes
        # the socket. Keep the close running if the caller is cancelled.
        await _drain_close(self._close_task)

    async def _close(self) -> None:
        try:
            await self._rest.aclose()
        finally:
            await self.response.aclose()


class _DirectRelay:
    """``_relay`` for a transport's own stream, with one coroutine per read and no nested generators."""

    __slots__ = ("_closed", "_failure", "_idle", "_response", "_started", "_stream", "_translate", "on_error")

    def __init__(self, response: httpx.Response, stream, translate: Optional[Translator]) -> None:
        self._response = response
        self._stream = stream
        self._translate = translate
        self._idle = _stream_idle.get()  # Capture while dispatch is scoped.
        self._started = False
        self._closed = False
        self._failure: Exception | None = None
        self.on_error: Callable[[httpx.HTTPError], bytes] | None = None

    def __aiter__(self) -> "_DirectRelay":
        return self

    async def __anext__(self) -> bytes:
        if self._closed:
            raise StopAsyncIteration
        translate = self._translate
        try:
            if self._failure is not None:
                failure, self._failure = self._failure, None
                raise failure
            # The idle limit never covers downstream backpressure or the wait
            # for the first translated output.
            while chunk := await self._stream.read(self._idle if self._started else None):
                try:
                    out = chunk if translate is None else translate.feed(chunk)
                except GatewayError as exc:
                    if not (out := getattr(exc, "delivered", None)):
                        raise
                    self._failure = exc  # Raised by the next read.
                if out:
                    self._started = True
                    return out
        except httpx.HTTPError as exc:
            await self.aclose()
            if self.on_error is None:
                raise
            return self.on_error(exc)
        except BaseException:
            await self.aclose()
            raise
        await self.aclose()
        if translate is not None and (tail := translate.finish()):
            return tail
        raise StopAsyncIteration

    async def aclose(self) -> None:
        if not self._closed:
            self._closed = True
            self._stream = None
            await _close_response(self._response)


async def _relay(response: httpx.Response, translate: Optional[Translator]) -> AsyncIterator[bytes]:
    # Capture while dispatch is scoped. Never run an idle timer across yield
    # (downstream backpressure) or while waiting for the first translated output.
    idle = _stream_idle.get()
    # HTTPX aiter_raw already tracks downloads and closes the response.
    # Skip the identity decoder and extra chunker only on live, unencoded streams.
    if not response.is_stream_consumed and "content-encoding" not in response.headers:
        chunks = response.aiter_raw()
    else:
        chunks = response.aiter_bytes()
    started = False
    failure = None
    try:
        while True:
            if started and idle is not None:
                try:
                    async with asyncio.timeout(idle):
                        chunk = await anext(chunks, None)
                except TimeoutError as exc:
                    raise httpx.ReadTimeout("Provider stream idle timeout") from exc
            else:
                chunk = await anext(chunks, None)
            if chunk is None:
                break
            try:
                out = chunk if translate is None else translate.feed(chunk)
            except GatewayError as exc:
                if not (out := getattr(exc, "delivered", None)):
                    raise
                failure = exc
            if out:
                started = True
                yield out
            if failure is not None:
                raise failure
        if translate is not None and (tail := translate.finish()):
            yield tail
    finally:
        await _close_response(response)


async def open_stream(
    url: str,
    *,
    headers: Mapping[str, str],
    content: bytes,
    timeout: float,
    translate: Optional[Translator] = None,
    secrets: Iterable[str] = (),
    alternates=(), pin: str | None = None,
) -> ProviderStream:
    """POST ``content`` and return the stream once it has produced its first chunk, within ``timeout``.

    Without ``translate`` the provider's chunks are relayed as they arrive, untouched and unsplit: no per-event
    work. ``secrets`` are masked in any error."""
    if pin is not None and alternates:
        raise ValueError("A pinned request cannot change destination")
    pool, request = _request(url, headers, content, timeout, pin=pin)
    idle = _stream_idle.get()
    if idle is not None:
        # A longer idle allowance must also survive HTTPX's socket read limit.
        # The outer deadline still bounds headers and the first chunk.
        request.extensions["timeout"]["read"] = max(timeout, idle)
    response: Optional[httpx.Response] = None
    rest: Optional[AsyncIterator[bytes]] = None
    try:
        async with asyncio.timeout(timeout):
            response = await _connect(pool, request, stream=True, alternates=alternates, secrets=secrets)
            direct = response.extensions.get(_DIRECT_STREAM)
            if direct is None or response.is_stream_consumed or "content-encoding" in response.headers:
                rest = _relay(response, translate)
            else:
                rest = _DirectRelay(response, direct, translate)
            first = await anext(rest, None)
    except BaseException as exc:
        if rest is not None:
            await rest.aclose()
        if response is not None:
            await response.aclose()
        if isinstance(exc, (httpx.HTTPError, TimeoutError)):
            # _connect only returns a 2xx. It raises any other status itself.
            raise errors.transport_error(exc, secrets=secrets, accepted=response is not None) from exc
        raise
    return ProviderStream(response, first, rest, translator=translate)
