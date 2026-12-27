"""Randomised check that no request is lost, repeated or crossed while connections change worker.

    PYTHONPATH=. python tests/workers_stress.py --seconds 20 --chaos kill --loop uvloop --http httptools

Clients send uniquely numbered POSTs through the launcher to a recording upstream. The application
forwards every request it sees exactly once, as the gateway does, so a repeated number at the upstream
is a repeated purchase. Chaos: none, roll (replace one worker at a time), term (SIGTERM at random), kill (SIGKILL workers), stop (SIGSTOP and
SIGCONT), mixed.
"""

import argparse
import asyncio
import contextlib
import hashlib
import os
import random
import re
import signal
import struct
import socket
import sys
import time
from collections import Counter
from pathlib import Path

sys.path[:0] = [str(Path(__file__).parent), str(Path(__file__).parent.parent)]


def make_app():
    port = int(os.environ["STRESS_UPSTREAM"])
    pool = []

    async def upstream(number, digest):
        # A new or idle connection. Never retried, like the gateway after dispatch.
        reader, writer = pool.pop() if pool else await asyncio.open_connection("127.0.0.1", port)
        writer.write(b"%s %s\n" % (number, digest))
        assert await reader.readline() == number + b"\n"
        pool.append((reader, writer))

    async def app(scope, receive, send):
        if scope["type"] == "lifespan":
            for kind in ("startup", "shutdown"):
                await receive()
                await send({"type": f"lifespan.{kind}.complete"})
            return
        headers = dict(scope["headers"])
        body, more = bytearray(), True
        while more:
            try:
                message = await receive()
            except asyncio.CancelledError:
                # macOS does not always report a reset connection, so the drain cancels the wait.
                return
            if message["type"] == "http.disconnect":
                return  # An unfinished upload is never forwarded.
            body += message.get("body", b"")
            more = message.get("more_body", False)
        number = headers[b"x-number"]
        digest = hashlib.sha256(bytes(body)).hexdigest().encode()
        await upstream(number, digest)
        end = time.perf_counter() + float(headers.get(b"x-spin", b"0"))
        while time.perf_counter() < end:
            pass
        host, port_ = scope["client"] or ("gone", 0)  # The client reset the connection.
        reply = b"%s %s %d %s:%d" % (number, digest, os.getpid(), host.encode(), port_)
        await send({"type": "http.response.start", "status": 200, "headers": [
            (b"content-length", str(len(reply)).encode())]})
        await send({"type": "http.response.body", "body": reply})

    return app


class Upstream:
    def __init__(self):
        self.seen, self.digests = Counter(), {}

    async def handle(self, reader, writer):
        try:
            while line := await reader.readline():
                number, digest = line.split()
                self.seen[number] += 1
                self.digests[number] = digest
                await asyncio.sleep(random.choice((0, 0, 0.001, 0.01)))
                writer.write(number + b"\n")
        except ConnectionError:
            pass
        finally:
            writer.close()


class Client:
    def __init__(self, stress, index):
        self.stress, self.index, self.rng = stress, index, random.Random(f"{stress.seed}-{index}")
        self.count, self.pid = 0, None

    def request(self):
        """Return (number, digest, parts of the wire form, whether it waits for 100-continue)."""
        rng = self.rng
        self.count += 1
        number = b"%d-%d" % (self.index, self.count)
        size = rng.choice((0, 1, 50, 2000, 30_000, 65_300, 65_536, 200_000) if rng.random() < 0.3 else (0, 20, 300))
        body = rng.randbytes(size)
        head = b"POST / HTTP/1.1\r\nhost: t\r\nx-number: %s\r\nx-spin: %.4f\r\n" % (
            number, rng.choice((0, 0.0005, 0.002)))
        expect = size and rng.random() < 0.08
        if expect:
            head += b"expect: 100-continue\r\n"
        if size and rng.random() < 0.2:
            head += b"transfer-encoding: chunked\r\n\r\n"
            cut = rng.randrange(size)
            chunks = [c for c in (body[:cut], body[cut:]) if c]
            payload = b"".join(b"%x\r\n%s\r\n" % (len(c), c) for c in chunks) + b"0\r\n\r\n"
        else:
            head += b"content-length: %d\r\n\r\n" % size
            payload = body
        return number, hashlib.sha256(body).hexdigest().encode(), head, payload, expect

    async def run(self, end):
        while time.monotonic() < end:
            try:
                reader, writer = await asyncio.open_connection("127.0.0.1", self.stress.port)
            except OSError:
                self.stress.results["connect refused"] += 1
                await asyncio.sleep(0.05)
                continue
            self.pid = None
            try:
                while time.monotonic() < end and await self.turn(reader, writer):
                    await asyncio.sleep(self.rng.choice((0, 0, 0.001, 0.02, 0.2)))
            finally:
                writer.close()

    async def turn(self, reader, writer):
        """Send one burst and check its replies. Return False when the connection is finished."""
        rng, results, stress = self.rng, self.stress.results, self.stress
        burst = [self.request() for _ in range(rng.choice((1, 1, 1, 1, 2, 3, 5)))]
        if any(r[4] for r in burst):
            burst = burst[:1]
        for r in burst:
            stress.sent[r[0]] = "unanswered"
        done = 0
        try:
            number, digest, head, payload, expect = burst[0]
            if len(burst) == 1 and rng.random() < 0.04:
                # Leave during the transfer. The gateway may or may not have the whole request.
                wire = head + payload
                writer.write(wire[: rng.randrange(1, len(wire) + 1)])
                await asyncio.sleep(rng.choice((0, 0.001)))
                stress.sent[number] = "abandoned"
                with contextlib.suppress(OSError):
                    writer.get_extra_info("socket").setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
                writer.transport.abort()
                return False
            if expect:
                writer.write(head)
                if not (await self.head(reader)).startswith(b"HTTP/1.1 100"):
                    stress.fail(f"{number}: no 100 Continue")
                writer.write(payload)
            else:
                wire = b"".join(r[2] + r[3] for r in burst)
                while wire:
                    cut = len(wire) if rng.random() < 0.7 else rng.randrange(1, len(wire) + 1)
                    writer.write(wire[:cut])
                    wire = wire[cut:]
                    if wire:
                        await asyncio.sleep(rng.choice((0, 0.001, 0.01)))
            for number, digest, *_ in burst:
                head = await self.head(reader)
                if not head.startswith(b"HTTP/1.1 200"):
                    if head.startswith(b"HTTP/1.1 503"):
                        stress.sent[number] = "refused"
                        return False
                    stress.fail(f"{number}: {head!r}")
                    return False
                body = await reader.readexactly(int(re.search(rb"content-length: (\d+)", head)[1]))
                got, seen, pid, address = body.split()
                want = b"%s:%d" % ((a := writer.get_extra_info("sockname"))[0].encode(), a[1])
                if (got, seen, address) != (number, digest, want):
                    stress.fail(f"sent {number} {digest} from {want}, got {body}")
                stress.sent[number] = "answered"
                stress.moves += self.pid not in (None, pid)
                self.pid = pid
                done += 1
                if b"connection: close" in head.lower():
                    return False
            return True
        except (asyncio.IncompleteReadError, ConnectionError):
            results[f"closed after {'some' if done else 'no'} replies"] += 1
            return False
        except TimeoutError:
            stress.fail(f"{burst[done][0]}: no reply in 20 s after {done} of {len(burst)}")
            return False

    async def head(self, reader):
        return await asyncio.wait_for(reader.readuntil(b"\r\n\r\n"), 20)


class Stress:
    def __init__(self, seed):
        self.seed, self.sent, self.results, self.moves, self.failures = seed, {}, Counter(), 0, []

    def fail(self, text):
        self.failures.append(text)

    async def chaos(self, gateway, kind, end):
        rng = random.Random(self.seed)
        while time.monotonic() < end - 1:
            await asyncio.sleep(rng.uniform(0.1, 0.8))
            pids = gateway.children()
            if not pids:
                continue
            if kind == "roll":
                os.kill(pids[0], signal.SIGTERM)
                self.results["roll"] += 1
                while time.monotonic() < end and (pids[0] in (now := gateway.children()) or len(now) < len(pids)):
                    await asyncio.sleep(0.05)
                await asyncio.sleep(1.5)  # Let the new worker start.
                continue
            pid, what = rng.choice(pids), rng.choice(("term", "kill", "stop")) if kind == "mixed" else kind
            try:
                if what == "stop":
                    os.kill(pid, signal.SIGSTOP)
                    await asyncio.sleep(rng.uniform(0.05, 2.5))
                    os.kill(pid, signal.SIGCONT)
                else:
                    os.kill(pid, {"term": signal.SIGTERM, "kill": signal.SIGKILL}[what])
                self.results[what] += 1
            except ProcessLookupError:
                pass

    async def run(self, seconds, chaos="none", clients=60, workers=4, args=()):
        from test_workers import Launcher

        upstream = Upstream()
        server = await asyncio.start_server(upstream.handle, "127.0.0.1", 0)
        env = {"STRESS_UPSTREAM": str(server.sockets[0].getsockname()[1])}
        async with Launcher(*args, workers=workers, app="workers_stress:make_app", env=env) as gateway:
            self.port, end = gateway.port, time.monotonic() + seconds
            jobs = [Client(self, i).run(end) for i in range(clients)]
            if chaos != "none":
                jobs.append(self.chaos(gateway, chaos, end))
            await asyncio.gather(*jobs)
            code = await gateway.stop(40)
            if code and chaos in ("none", "roll", "term"):
                self.fail(f"exit code {code}\n{gateway.log[-2000:]}")
            if "Traceback" in gateway.log:
                self.fail(gateway.log[gateway.log.index("Traceback") - 500:][:4000])
        server.close()
        for number, state in self.sent.items():
            seen = upstream.seen[number]
            self.results[f"{state}, forwarded {seen}x"] += 1
            if seen > 1 or state == "answered" and seen != 1 or state == "refused" and seen:
                self.fail(f"{number} {state} but forwarded {seen} times")
            if state == "unanswered" and chaos in ("none", "roll"):
                self.fail(f"{number} was not answered")
        if unknown := set(upstream.seen) - set(self.sent):
            self.fail(f"never sent: {unknown}")
        return self


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--seconds", type=float, default=10)
    parser.add_argument("--chaos", choices=("none", "roll", "term", "kill", "stop", "mixed"), default="none")
    parser.add_argument("--clients", type=int, default=60)
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--seed", type=int, default=random.randrange(1 << 30))
    options, rest = parser.parse_known_args()
    result = asyncio.run(Stress(options.seed).run(
        options.seconds, options.chaos, options.clients, options.workers, rest))
    print(f"seed {options.seed} chaos {options.chaos} {' '.join(rest)}: {len(result.sent)} requests, "
          f"{result.moves} changes of worker")
    for name, count in sorted(result.results.items()):
        print(f"  {name}: {count}")
    for text in result.failures[:10]:
        print("FAIL", text)
    sys.exit(bool(result.failures))


if __name__ == "__main__":
    main()
