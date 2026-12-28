"""Optional direct HTTP/1.1 transport for the native gateway's buffered requests.

Keep HTTPX's public request, status, decoding and streaming contracts. The native
sender owns the total deadline. No session cookies, proxy discovery or redirects.
"""

from __future__ import annotations

import asyncio
import ssl
from functools import cached_property, lru_cache, partial

import aiohttp
import aiohttp.client_proto
import httpx
from yarl import URL

from .transport import _DIRECT_STREAM, _STREAM_QUICKACK, _PoolSlots, _ack_stream_headers


class _RequestTrace:
    def __init__(self, callback):
        self.callback = callback
        self.creating_connection = False
        self.acquired_connection = False

    async def connection_failed(self):
        if self.callback is not None and self.creating_connection and not self.acquired_connection:
            # aiohttp combines DNS, TCP and TLS in connection creation. Use the
            # existing HTTPcore proof pair for that whole pre-request phase.
            await self.callback("connection.connect_tcp.started", {})
            await self.callback("connection.connect_tcp.failed", {})


async def _connection_create_started(_session, context, _params):
    context.trace_request_ctx.creating_connection = True


async def _connection_acquired(_session, context, _params):
    # Keep this set even if aiohttp tries another connection for a GET.
    context.trace_request_ctx.acquired_connection = True


async def _request_headers_started(_session, context, _params):
    # aiohttp invokes this hook before its writer buffers the request headers.
    trace = context.trace_request_ctx
    trace.acquired_connection = True
    if (callback := trace.callback) is not None:
        await callback("http11.send_request_headers.started", {})


def _trace_config():
    config = aiohttp.TraceConfig()
    config.on_connection_create_start.append(_connection_create_started)
    config.on_connection_create_end.append(_connection_acquired)
    config.on_connection_reuseconn.append(_connection_acquired)
    config.on_request_headers_sent.append(_request_headers_started)
    return config


# The TLS layer keeps a buffer as large as the largest write for the life of its connection.
TLS_WRITE_BYTES = 128 * 1024


class _Body(aiohttp.BytesPayload):
    """Encrypt a large body in slices, so that an idle connection does not hold its size in memory."""

    async def write_with_length(self, writer, content_length):
        body, size = self._value, TLS_WRITE_BYTES
        if len(body) > size and (transport := writer.transport) is not None and transport.get_extra_info("ssl_object"):
            body = memoryview(body)[:content_length]
            while len(body) > size:
                await writer.write(body[:size], drain=False)
                body = body[size:]
        await writer.write(body[:content_length])


class _Payload(_Body):
    """Report a complete send only after the writer accepts the entire request."""

    def __init__(self, request: httpx.Request):
        super().__init__(request.content)
        self._trace = request.extensions.get("trace")
        self._timeout = request.extensions.get("timeout", {}).get("write")
        self.write_timed_out = False

    async def write_with_length(self, writer, content_length):
        try:
            async with asyncio.timeout(self._timeout):
                await super().write_with_length(writer, content_length)
        except TimeoutError:
            self.write_timed_out = True
            raise
        if self._trace is not None:
            await self._trace("http11.send_request_body.complete", {})


class _Stream(httpx.AsyncByteStream):
    def __init__(self, request, response, slots, pooled_slot, read_timeout):
        self._request = request
        self._response = response
        self._slots = slots
        self._pooled_slot = pooled_slot
        self._read_timeout = read_timeout
        self._timer = None
        self._reader = None
        self._expired = False

    def _check_read(self, scheduled):
        self._timer = None
        if self._reader is None:
            return  # Downstream owns the chunk. The next read will arm a new timer.
        loop = asyncio.get_running_loop()
        if scheduled != self._deadline and loop.time() < self._deadline:
            # Progress moved the deadline. Only replace the timer when it fires.
            self._timer = loop.call_at(self._deadline, self._check_read, self._deadline)
        else:
            self._expired = True
            self._reader.cancel()

    async def _read(self, timeout):
        content = self._response.content
        if content.exception() is not None and content._buffer:
            return content._read_nowait(-1)  # What arrived before the connection broke still counts.
        read = content.readany
        if timeout is None or timeout <= 0:
            async with asyncio.timeout(timeout):
                return await read()

        loop = asyncio.get_running_loop()
        self._deadline = loop.time() + timeout
        if self._timer is not None and self._timer.when() > self._deadline:
            self._timer.cancel()  # This read has a shorter limit than the last one.
            self._timer = None
        if self._timer is None:
            self._timer = loop.call_at(self._deadline, self._check_read, self._deadline)
        # The opener and subsequent consumers can be different tasks.
        task = self._reader = asyncio.current_task(loop)
        cancelling = task.cancelling()
        try:
            return await read()
        except asyncio.CancelledError as exc:
            # As with asyncio.timeout, an additional cancellation takes priority.
            if self._expired and task.cancelling() <= cancelling + 1:
                raise TimeoutError from exc
            raise
        finally:
            self._reader = None
            if self._expired:
                self._expired = False
                task.uncancel()

    async def read(self, idle=None):
        """Return the next bytes, or none at the end. The caller closes the stream.

        A shorter idle limit replaces the read timeout for this call.
        """
        timeout = self._read_timeout
        idling = idle is not None and (timeout is None or idle <= timeout)
        try:
            return await self._read(idle if idling else timeout)
        except TimeoutError as exc:
            if idling:
                raise httpx.ReadTimeout("Provider stream idle timeout") from exc
            raise httpx.ReadTimeout("Provider read timed out", request=self._request) from exc
        except aiohttp.ClientPayloadError as exc:
            raise httpx.RemoteProtocolError("Incomplete provider response", request=self._request) from exc
        except (aiohttp.ClientError, OSError) as exc:
            raise httpx.ReadError("Provider read failed", request=self._request) from exc

    async def __aiter__(self):
        try:
            while data := await self.read():
                yield data
        finally:
            await self.aclose()

    async def read_all(self) -> bytes:
        """Read the body under the caller's deadline instead of a timer for each read."""
        try:
            return await self._response.content.read()
        except TimeoutError as exc:
            raise httpx.ReadTimeout("Provider read timed out") from exc
        except aiohttp.ClientPayloadError as exc:
            raise httpx.RemoteProtocolError("Incomplete provider response") from exc
        except (aiohttp.ClientError, OSError) as exc:
            raise httpx.ReadError("Provider read failed") from exc
        finally:
            await self.aclose()

    async def aclose(self):
        if self._timer is not None:
            self._timer.cancel()
            self._timer = None
        if self._slots is not None:
            self._response.release()
            if self._pooled_slot is not None:
                self._pooled_slot.release()
            self._slots.release()
            self._slots = None


@lru_cache(maxsize=256)
def _target(url: str) -> URL:
    return URL(url, encoded=True)


@lru_cache(maxsize=256)
def _destination(url: str) -> tuple[httpx.URL, URL] | None:
    """Parse an endpoint once. None leaves credentials, relative URLs and re-encoded paths to HTTPX."""
    parsed = httpx.URL(url)
    if parsed.userinfo or not parsed.host:
        return None
    target = _target(str(parsed))
    if target.raw_path_qs.encode("ascii") != parsed.raw_path:
        return None
    return parsed, target


@lru_cache(maxsize=256)
def _client_timeout(connect: float | None) -> aiohttp.ClientTimeout:
    return aiohttp.ClientTimeout(total=None, connect=connect, sock_connect=connect, ceil_threshold=float("inf"))


class _Protocol(aiohttp.client_proto.ResponseHandler):
    """Tell the reader of a body when its connection breaks.

    aiohttp only tells the protocol about bytes that break the chunked framing, so the
    reader waits for its timeout. And it takes a reset for the normal end of a body that
    has neither a length nor chunks.
    """

    __slots__ = ()

    def data_received(self, data):
        # aiohttp drops the head of a reply if the same read also breaks the framing.
        if (
            self._payload is None and (end := data.find(b"\r\n\r\n") + 4) > 3 and end < len(data)
            and b"chunked" in data[:end].lower()
        ):
            super().data_received(data[:end])
            data = data[end:]
        super().data_received(data)

    def _break(self, cause):
        body = self._payload
        if body is not None and not body.is_eof() and body.exception() is None:
            body.set_exception(aiohttp.ClientPayloadError("Response payload is not completed"), cause)

    def set_exception(self, exc, *cause):
        self._break(exc)
        super().set_exception(exc, *cause)

    def connection_lost(self, exc):
        if exc is not None:
            self._break(exc)
        super().connection_lost(exc)


class _Connector(aiohttp.TCPConnector):
    def __init__(self, **options):
        super().__init__(**options)
        self._factory = partial(_Protocol, loop=self._loop)

    """Reuse the newest idle connection, and mark failures to obtain one for sessions without trace hooks."""

    async def connect(self, req, traces, timeout):
        try:
            return await super().connect(req, traces, timeout)
        except (TimeoutError, aiohttp.ClientConnectorError) as exc:
            exc.forgebench_unacquired = True
            raise

    def _release(self, key, protocol, *, should_close=False):
        # aiohttp takes idle connections from the left and returns them on the
        # right. The oldest is the likeliest to be closed by the provider just as
        # a request is written to it, and a POST that may have been sent is not
        # repeated. The newest also keeps more of its TCP congestion window.
        super()._release(key, protocol, should_close=should_close)
        idle = self._conns.get(key)
        if idle and idle[-1][0] is protocol:
            idle.appendleft(idle.pop())


def _unacquired(exc: BaseException) -> bool:
    # aiohttp wraps a connector timeout in its own exception.
    return any(getattr(e, "forgebench_unacquired", False) for e in (exc, exc.__cause__))


class BufferedPost:
    """A complete POST whose caller bounds the entire exchange with one deadline.

    It carries what the transport reads from an httpx.Request. Sending never
    modifies it, so a retry before transmission can reuse it.
    """

    __slots__ = ("url", "target", "headers", "content", "connect", "extensions")

    def __init__(
        self, destination: tuple[httpx.URL, URL], headers: list[tuple[str, str]], content: bytes, connect: float,
    ):
        self.url, self.target = destination
        self.headers = headers
        self.content = content
        self.connect = connect
        self.extensions: dict = {}


class _BufferedResponse(httpx.Response):
    """A 2xx response with an unencoded body. Parse its headers only when they are read."""

    def __init__(self, status_code: int, raw_headers, stream: _Stream):
        self.status_code = status_code
        self.raw_headers = raw_headers
        self.stream = stream
        self._request = self.next_request = None
        self.extensions = {}
        self.history = []
        self.is_closed = self.is_stream_consumed = False
        self.default_encoding = "utf-8"
        self._num_bytes_downloaded = 0

    @cached_property
    def headers(self) -> httpx.Headers:
        return httpx.Headers(self.raw_headers)

    async def aread(self) -> bytes:
        if not hasattr(self, "_content"):
            if self.is_stream_consumed:
                raise httpx.StreamConsumed()
            if self.is_closed:
                raise httpx.StreamClosed()
            self.is_stream_consumed = True
            content = await self.stream.read_all()
            self._num_bytes_downloaded = len(content)
            self.is_closed = True
            self._content = content
        return self._content


class AiohttpTransport(httpx.AsyncBaseTransport):
    """One event loop and one direct origin. Only native GET and byte POST are supported."""

    request_type = BufferedPost
    destination = staticmethod(_destination)

    def __init__(self, *, verify: ssl.SSLContext, limits: httpx.Limits):
        maximum = limits.max_connections
        if maximum is None or maximum < 1:
            raise ValueError("Expected a bounded provider connection pool")
        # Keep the idle pool bounded even when all available streams finish together.
        # Overflow traffic can still use the full active limit.
        kept = limits.max_keepalive_connections
        self._pooled_limit = maximum if kept is None else min(maximum, kept)
        self._slots = _PoolSlots(maximum)
        self._kept = asyncio.BoundedSemaphore(self._pooled_limit)
        self._sessions = {}
        self._connectors = {}
        self._verify = verify
        self._limits = limits

    def _session(self, pooled, traced):
        session = self._sessions.get((pooled, traced))
        if session is None:
            connector = self._connectors.get(pooled)
            if connector is None:
                connector = self._connectors[pooled] = _Connector(
                    ssl=self._verify,
                    limit=self._pooled_limit if pooled else self._limits.max_connections,
                    force_close=not pooled,
                    keepalive_timeout=self._limits.keepalive_expiry if pooled else None,
                )
            session = self._sessions[pooled, traced] = aiohttp.ClientSession(
                connector=connector,
                connector_owner=False,
                cookie_jar=aiohttp.DummyCookieJar(),
                auto_decompress=False,
                trust_env=False,
                trace_configs=[_trace_config()] if traced else None,
                skip_auto_headers={"Content-Type", "Accept", "Accept-Encoding", "User-Agent"},
            )
        return session

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        if request.method not in ("GET", "POST") or "transfer-encoding" in request.headers:
            raise httpx.UnsupportedProtocol("Expected a buffered gateway request")
        target = _target(str(request.url))
        if target.raw_path_qs.encode("ascii") != request.url.raw_path:
            raise httpx.LocalProtocolError("Provider request target changed")
        data = _Payload(request) if request.method == "POST" else None
        limits = request.extensions.get("timeout", {})
        response, stream = await self._exchange(
            request.method, target, request.headers.multi_items(), data,
            pool=limits.get("pool"), connect=limits.get("connect"), read=limits.get("read"),
            trace=_RequestTrace(request.extensions.get("trace")),
            quickack=request.extensions.get(_STREAM_QUICKACK), request=request,
        )
        return httpx.Response(
            response.status, headers=response.raw_headers, stream=stream, extensions={_DIRECT_STREAM: stream},
        )

    async def post(self, request: BufferedPost) -> httpx.Response:
        """Send a request whose caller owns the deadline, so only connecting needs timers."""
        response, stream = await self._exchange(
            "POST", request.target, request.headers, _Body(request.content),
            pool=request.connect, connect=request.connect,
        )
        if 200 <= response.status < 300 and "Content-Encoding" not in response.headers:
            return _BufferedResponse(response.status, response.raw_headers, stream)
        return httpx.Response(response.status, headers=response.raw_headers, stream=stream)

    async def _exchange(
        self, method, target, headers, data, *, pool, connect, read=None, trace=None, quickack=False,
        request=None,
    ) -> tuple[aiohttp.ClientResponse, _Stream]:
        """Send and read the response headers. Without a trace the caller bounds the whole exchange."""
        await self._slots.acquire(pool)
        response = None
        pooled_slot = None
        handed_off = False
        try:
            if not self._kept.locked():
                await self._kept.acquire()
                pooled_slot = self._kept
            session = self._session(pooled_slot is not None, trace is not None)
            sending = session.request(
                method,
                target,
                data=data,
                headers=headers,
                allow_redirects=False,
                trace_request_ctx=trace,
                timeout=_client_timeout(connect),
            )
            if trace is None:
                response = await sending
            else:
                # Every caller also bounds pool acquisition through first byte with
                # one total deadline. Keep socket timers off during downstream yield.
                async with asyncio.timeout(read):
                    response = await sending
            if (quickack and 200 <= response.status < 300
                    and response.version in (aiohttp.HttpVersion10, aiohttp.HttpVersion11)
                    and not response.closed):
                # aiohttp can release the connection at EOF before request()
                # returns. Only touch the transport while this response owns it.
                connection = response.connection
                if connection is not None:
                    _ack_stream_headers(connection.transport)
            stream = _Stream(request, response, self._slots, pooled_slot, read)
            handed_off = True
            return response, stream
        except (aiohttp.ConnectionTimeoutError, aiohttp.ClientConnectorError) as exc:
            if not _unacquired(exc) if trace is None else trace.acquired_connection:
                # A connection-shaped error after acquisition is ambiguous. Keep
                # it out of the native sender's retryable connection errors.
                raise httpx.RemoteProtocolError("Provider connection failed after acquisition") from exc
            if trace is not None:
                await trace.connection_failed()
            if isinstance(exc, aiohttp.ConnectionTimeoutError):
                raise httpx.ConnectTimeout("Provider connection timed out") from exc
            raise httpx.ConnectError("Provider connection failed") from exc
        except TimeoutError as exc:
            if trace is not None and data is not None and data.write_timed_out:
                raise httpx.WriteTimeout("Provider write timed out") from exc
            raise httpx.ReadTimeout("Provider headers timed out") from exc
        except (aiohttp.ClientError, OSError) as exc:
            raise httpx.RemoteProtocolError("Invalid provider response") from exc
        finally:
            if not handed_off:
                if response is not None:
                    response.close()
                if pooled_slot is not None:
                    pooled_slot.release()
                self._slots.release()

    async def aclose(self):
        self._slots.close()
        for session in self._sessions.values():
            await session.close()
        for connector in self._connectors.values():
            await connector.close()
