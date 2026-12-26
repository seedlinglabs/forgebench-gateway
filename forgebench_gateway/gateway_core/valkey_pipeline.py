"""Send Lua scripts over one shared connection per event loop.

Requests issued in one loop iteration leave in one write, and replies return in
order. redis-py opens the connection, including TLS, credentials and database
selection. A script is resent only after NOSCRIPT, which proves it did not run.
Any other lost reply is ambiguous: every request in flight fails, and the next
request opens a new connection.
"""

import asyncio
from collections import deque
from hashlib import sha1

import hiredis


def _encode(*parts) -> bytes:
    out = [b"*%d\r\n" % len(parts)]
    for part in parts:
        if type(part) is not bytes:
            part = str(part).encode()
        out.append(b"$%d\r\n%b\r\n" % (len(part), part))
    return b"".join(out)


class _Link:
    """One open connection. It fails as a whole and never recovers."""

    def __init__(self, connection, timeout: float):
        self.connection = connection
        self.loop = asyncio.get_running_loop()
        self.timeout = timeout
        self.error: Exception | None = None
        self.waiting: deque[tuple[float, asyncio.Future]] = deque()
        self.buffer: list[bytes] = []
        self.timer = None
        self.reading = self.loop.create_task(self._read())

    def send(self, payload: bytes) -> asyncio.Future:
        if self.error is not None:
            raise ConnectionError("Valkey connection closed") from self.error
        result = self.loop.create_future()
        self.waiting.append((self.loop.time() + self.timeout, result))
        if not self.buffer:
            self.loop.call_soon(self._flush)
        self.buffer.append(payload)
        if self.timer is None:
            self.timer = self.loop.call_later(self.timeout, self._expire)
        return result

    def _flush(self) -> None:
        payload, self.buffer = b"".join(self.buffer), []
        if self.error is None:
            self.connection._writer.write(payload)

    def _expire(self) -> None:
        self.timer = None
        if self.waiting:
            deadline = self.waiting[0][0]
            if self.loop.time() >= deadline:
                self.fail(TimeoutError("Valkey reply timed out"))
            else:
                self.timer = self.loop.call_at(deadline, self._expire)

    async def _read(self) -> None:
        parser = hiredis.Reader()
        try:
            while data := await self.connection._reader.read(65536):
                parser.feed(data)
                while (reply := parser.gets()) is not False:
                    # A cancelled caller still owns its place in the reply order.
                    _, result = self.waiting.popleft()
                    if not result.done():
                        result.set_result(reply)
            self.fail(ConnectionError("Valkey closed the connection"))
        except Exception as exc:  # noqa: BLE001 - any read or protocol error poisons the link
            self.fail(exc)

    def fail(self, error: Exception) -> None:
        if self.error is not None:
            return
        self.error = error
        if self.timer is not None:
            self.timer.cancel()
        waiting, self.waiting = self.waiting, deque()
        for _, result in waiting:
            if not result.done():
                result.set_exception(ConnectionError("Valkey reply lost"))
        self.connection._writer.close()

    async def aclose(self) -> None:
        self.fail(ConnectionError("Valkey client closed"))
        self.reading.cancel()
        await asyncio.gather(self.reading, return_exceptions=True)
        await self.connection.disconnect(nowait=True)


class PipelinedScripts:
    """Bind to a redis-py client. Only register_script and aclose are used in serving."""

    def __init__(self, client, *, timeout: float = 2):
        self._client = client
        self._timeout = timeout
        self._link: _Link | None = None
        self._opening = asyncio.Lock()

    async def __aenter__(self):
        return self

    async def __aexit__(self, *_exc):
        await self.aclose()

    def register_script(self, script: str):
        source = script.encode()
        digest = sha1(source, usedforsecurity=False).hexdigest()

        async def run(*, keys=(), args=()):
            reply = await self._send(_encode("EVALSHA", digest, len(keys), *keys, *args))
            if isinstance(reply, hiredis.ReplyError) and str(reply).startswith("NOSCRIPT"):
                reply = await self._send(_encode("EVAL", source, len(keys), *keys, *args))
            if isinstance(reply, Exception):
                raise reply
            return reply

        return run

    async def _send(self, payload: bytes):
        link = self._link
        if link is None or link.error is not None or link.loop is not asyncio.get_running_loop():
            link = await self._open()
        return await link.send(payload)

    async def _open(self) -> _Link:
        async with self._opening:
            link = self._link
            if link is not None and link.error is None and link.loop is asyncio.get_running_loop():
                return link
            connection = self._client.connection_pool.make_connection()
            await connection.connect()
            self._link = _Link(connection, self._timeout)
            return self._link

    async def aclose(self) -> None:
        if self._link is not None:
            await self._link.aclose()
        await self._client.aclose()
