"""Optional direct HTTP/1.1 transport for the native gateway's buffered requests.

Keep HTTPX's public request, status, decoding and streaming contracts. The native
sender owns the total deadline. No session cookies, proxy discovery or redirects.
"""

from __future__ import annotations

import asyncio
import ssl
from functools import lru_cache

import aiohttp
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


class _Payload(aiohttp.BytesPayload):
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
        read = self._response.content.readany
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


class AiohttpTransport(httpx.AsyncBaseTransport):
    """One event loop and one direct origin. Only native GET and byte POST are supported."""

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
        self._verify = verify
        self._limits = limits

    def _session(self, pooled):
        if pooled not in self._sessions:
            connector = aiohttp.TCPConnector(
                ssl=self._verify,
                limit=self._pooled_limit if pooled else self._limits.max_connections,
                force_close=not pooled,
                keepalive_timeout=self._limits.keepalive_expiry if pooled else None,
            )
            self._sessions[pooled] = aiohttp.ClientSession(
                connector=connector,
                cookie_jar=aiohttp.DummyCookieJar(),
                auto_decompress=False,
                trust_env=False,
                trace_configs=[_trace_config()],
                skip_auto_headers={"Content-Type", "Accept", "Accept-Encoding", "User-Agent"},
            )
        return self._sessions[pooled]

    async def handle_async_request(self, request: httpx.Request) -> httpx.Response:
        if request.method not in ("GET", "POST") or "transfer-encoding" in request.headers:
            raise httpx.UnsupportedProtocol("Expected a buffered gateway request")
        target = _target(str(request.url))
        if target.raw_path_qs.encode("ascii") != request.url.raw_path:
            raise httpx.LocalProtocolError("Provider request target changed")
        data = _Payload(request) if request.method == "POST" else None
        trace = _RequestTrace(request.extensions.get("trace"))
        limits = request.extensions.get("timeout", {})
        await self._slots.acquire(limits.get("pool"))
        response = None
        pooled_slot = None
        handed_off = False
        try:
            if not self._kept.locked():
                await self._kept.acquire()
                pooled_slot = self._kept
            session = self._session(pooled_slot is not None)
            connect = limits.get("connect")
            read = limits.get("read")
            # Every caller also bounds pool acquisition through first byte with
            # one total deadline. Keep socket timers off during downstream yield.
            async with asyncio.timeout(read):
                response = await session.request(
                    request.method,
                    target,
                    data=data,
                    headers=request.headers.multi_items(),
                    allow_redirects=False,
                    trace_request_ctx=trace,
                    timeout=aiohttp.ClientTimeout(
                        total=None, connect=connect, sock_connect=connect, ceil_threshold=float("inf")
                    ),
                )
            if (request.extensions.get(_STREAM_QUICKACK) and 200 <= response.status < 300
                    and response.version in (aiohttp.HttpVersion10, aiohttp.HttpVersion11)
                    and not response.closed):
                # aiohttp can release the connection at EOF before request()
                # returns. Only touch the transport while this response owns it.
                connection = response.connection
                if connection is not None:
                    _ack_stream_headers(connection.transport)
            stream = _Stream(request, response, self._slots, pooled_slot, read)
            result = httpx.Response(
                response.status,
                headers=response.raw_headers,
                stream=stream,
                extensions={_DIRECT_STREAM: stream},
            )
            handed_off = True
            return result
        except (aiohttp.ConnectionTimeoutError, aiohttp.ClientConnectorError) as exc:
            if trace.acquired_connection:
                # A connection-shaped error after acquisition is ambiguous. Keep
                # it out of the native sender's retryable connection errors.
                raise httpx.RemoteProtocolError("Provider connection failed after acquisition") from exc
            await trace.connection_failed()
            if isinstance(exc, aiohttp.ConnectionTimeoutError):
                raise httpx.ConnectTimeout("Provider connection timed out") from exc
            raise httpx.ConnectError("Provider connection failed") from exc
        except TimeoutError as exc:
            if data is not None and data.write_timed_out:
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
