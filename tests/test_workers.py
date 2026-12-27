"""Run the multi-process launcher over real sockets: balance, crashes, drains and exhausted resources."""

import asyncio
import contextlib
import errno
import json
import os
import re
import shutil
import signal
import socket
import ssl
import subprocess
import sys
import tempfile
import time
import unittest
from collections import Counter
from pathlib import Path
from urllib.parse import parse_qs

ROOT = Path(__file__).resolve().parent.parent
LINUX = sys.platform == "linux"


def make_app():
    """The application under test. Every reply names the worker that sent it."""
    if os.environ.get("WORKER_TEST_FAIL"):
        raise RuntimeError("synthetic startup failure")
    notes = Path(os.environ["WORKER_TEST_NOTES"])

    def note(text):
        with notes.open("a") as file:
            file.write(text + "\n")

    async def app(scope, receive, send):
        if scope["type"] == "lifespan":
            await receive()
            await send({"type": "lifespan.startup.complete"})
            await receive()
            note("shutdown")
            return await send({"type": "lifespan.shutdown.complete"})
        query = {k: float(v[0]) for k, v in parse_qs(scope["query_string"].decode()).items()}
        path, body, more = scope["path"], b"", True
        while more:
            message = await receive()
            body, more = body + message.get("body", b""), message.get("more_body", False)
        if path == "/crash":
            os._exit(9)
        if path == "/block":
            time.sleep(query["s"])
        if path == "/spin":
            end = time.perf_counter() + query["s"]
            while time.perf_counter() < end:
                pass
        if path == "/slow":
            await asyncio.sleep(query["s"])
        if path == "/stream":
            await send({"type": "http.response.start", "status": 200, "headers": []})
            try:
                for i in range(int(query["n"])):
                    await send({"type": "http.response.body", "body": b"part%d " % i, "more_body": True})
                    await asyncio.sleep(query["s"])
                await send({"type": "http.response.body", "body": b"end"})
            finally:
                await asyncio.sleep(0.2)
                note("settled")
            return
        reply = json.dumps({
            "pid": os.getpid(), "client": scope["client"], "path": path, "body": body.decode(),
            "n": query.get("n"), "fds": len(os.listdir("/dev/fd")) if path == "/fds" else 0,
            "table": Path("/proc/self/status").read_text().split("FDSize:")[1].split()[0] if LINUX else None,
        }).encode()
        await send({"type": "http.response.start", "status": 200, "headers": [
            (b"content-length", str(len(reply)).encode()),
        ]})
        await send({"type": "http.response.body", "body": reply})

    return app


class Connection:
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.address = writer.get_extra_info("sockname")

    def write(self, *paths, body=b""):
        self.writer.write(b"".join(
            b"POST %s HTTP/1.1\r\nhost: t\r\ncontent-length: %d\r\n\r\n%s" % (p.encode(), len(body), body) for p in paths
        ))

    async def read(self):
        head = await self.reader.readuntil(b"\r\n\r\n")
        assert head.startswith(b"HTTP/1.1 200"), head
        return json.loads(await self.reader.readexactly(int(re.search(rb"content-length: (\d+)", head)[1])))

    async def get(self, path="/", body=b""):
        self.write(path, body=body)
        return await asyncio.wait_for(self.read(), 15)

    async def close(self):
        self.writer.close()
        with contextlib.suppress(OSError):
            await self.writer.wait_closed()


def free_port():
    with socket.create_server(("127.0.0.1", 0)) as s:
        return s.getsockname()[1]


class Launcher:
    def __init__(self, *args, workers=2, limit=None, env=None, app="test_workers:make_app"):
        self.port = free_port()
        self.dir = tempfile.TemporaryDirectory()
        self.notes, self.errors = Path(self.dir.name, "notes"), Path(self.dir.name, "stderr")
        self.notes.touch()
        command = [
            sys.executable, "-m", "forgebench_gateway.workers", "--app", app,
            "--workers", str(workers), "--port", str(self.port), *map(str, args),
        ]
        if limit:
            command = ["sh", "-c", f'ulimit -n {limit}; exec "$@"', "sh", *command]
        with self.errors.open("wb") as errors:
            self.process = subprocess.Popen(command, cwd=ROOT, stderr=errors, start_new_session=True, env={
                **os.environ, "PYTHONPATH": f"{ROOT}{os.pathsep}{ROOT / 'tests'}",
                "WORKER_TEST_NOTES": str(self.notes), **(env or {}),
            })
        self.pid = self.process.pid

    @property
    def log(self):
        return self.errors.read_text()

    def children(self):
        if LINUX:
            return [int(p) for p in Path(f"/proc/{self.pid}/task/{self.pid}/children").read_text().split()]
        out = subprocess.run(["pgrep", "-P", str(self.pid)], capture_output=True, text=True)
        return [int(p) for p in out.stdout.split()]

    async def __aenter__(self):
        for _ in range(200):
            if self.process.poll() is not None:
                raise AssertionError(self.log)
            if self.log.count("Uvicorn running") or "Serving on" in self.log:
                break
            await asyncio.sleep(0.05)
        return self

    async def all_ready(self, count):
        """Wait until every worker answers. Return their process IDs."""
        seen = set()
        for _ in range(400):
            c = await self.connect()
            seen.add((await c.get())["pid"])
            await c.close()
            if len(seen) >= count:
                return seen
            await asyncio.sleep(0.02)
        raise AssertionError(f"only {seen} answered\n{self.log}")

    async def connect(self, **kwargs):
        return Connection(*await asyncio.open_connection("127.0.0.1", self.port, **kwargs))

    async def stop(self, timeout=15):
        if self.process.poll() is None:
            self.process.send_signal(signal.SIGTERM)
        return await asyncio.to_thread(self.process.wait, timeout)

    async def __aexit__(self, *_):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(self.pid, signal.SIGKILL)
        self.process.wait()
        self.dir.cleanup()


VARIANTS = (("uvloop", "httptools"), ("asyncio", "h11"), ("uvloop", "h11"), ("asyncio", "httptools"))


class WorkersTest(unittest.IsolatedAsyncioTestCase):
    def variants(self, all_=True):
        for loop, http in VARIANTS if all_ else VARIANTS[:2]:
            try:
                __import__(loop), __import__(http)
            except ImportError:
                continue
            with self.subTest(loop=loop, http=http):
                yield "--loop", loop, "--http", http

    async def test_moves_keep_order_bytes_and_client_address(self):
        """Bursts of whole, pipelined and split requests on connections that change worker."""
        for args in self.variants():
            async with Launcher(*args, "--keep-alive", 30, workers=3) as gateway:
                pids = await gateway.all_ready(3)
                connections = [await gateway.connect() for _ in range(48)]
                changes, last = 0, {i: (await c.get())["pid"] for i, c in enumerate(connections)}
                for turn in range(16):
                    # Load the worker with most connections, so that it has reason to move some.
                    crowded = Counter(last.values()).most_common(1)[0][0]
                    active = [(i, c) for i, c in enumerate(connections) if last[i] == crowded or i % 5 == 0]
                    for i, c in active:
                        c.write(f"/spin?s=0.002&n={turn}", body=b"x" * (i * 40))
                        if i % 3 == 1:
                            c.write(f"/a?n={turn}", f"/b?n={turn}", body=b"piped")
                        elif i % 3 == 2:
                            c.writer.write(b"P")
                    await asyncio.sleep(0.005)
                    for i, c in active:
                        if i % 3 == 2:
                            c.writer.write(b"OST /split?n=%d HTTP/1.1\r\nhost: t\r\ncontent-length: 2\r\n\r\nok" % turn)
                        expect = [("/spin", "x" * (i * 40))]
                        expect += {0: [], 1: [("/a", "piped"), ("/b", "piped")], 2: [("/split", "ok")]}[i % 3]
                        for path, body in expect:
                            reply = await asyncio.wait_for(c.read(), 10)
                            self.assertEqual((reply["path"], reply["body"], reply["n"]), (path, body, turn))
                            self.assertEqual(tuple(reply["client"]), c.address)
                            self.assertIn(reply["pid"], pids)
                            changes += last[i] != reply["pid"]
                            last[i] = reply["pid"]
                self.assertGreater(changes, 20)
                for c in connections:
                    await c.close()
                self.assertEqual(await gateway.stop(), 0, gateway.log)

    async def test_busy_connections_spread_over_every_worker(self):
        for args in self.variants(False):
            async with Launcher(*args, "--keep-alive", 30, workers=4) as gateway:
                await gateway.all_ready(4)
                connections = [await gateway.connect() for _ in range(40)]
                homes = [(await c.get())["pid"] for c in connections]
                self.assertLessEqual(max(Counter(homes).values()), 16)
                # Only the connections of one worker are active, one request at a time each.
                busy = [c for c, pid in zip(connections, homes) if pid == homes[0]][:8]
                served, end = Counter(), time.monotonic() + 2.5

                async def drive(c):
                    while (now := time.monotonic()) < end:
                        reply = await c.get("/spin?s=0.002")
                        if now > end - 1.2:
                            served[reply["pid"]] += 1
                        await asyncio.sleep(0.004)

                await asyncio.gather(*map(drive, busy))
                self.assertEqual(len(served), 4, served)
                self.assertLess(max(served.values()), 0.6 * sum(served.values()), served)

    async def test_no_descriptor_leaks_and_no_idle_spin(self):
        for args in self.variants(False):
            async with Launcher(*args, "--keep-alive", 30, workers=2) as gateway:
                pids = await gateway.all_ready(2)

                async def counts():
                    found = {}
                    while len(found) < 2:
                        c = await gateway.connect()
                        reply = await c.get("/fds")
                        found[reply["pid"]] = reply["fds"]
                        await c.close()
                    return found

                await asyncio.sleep(0.3)
                before = await counts()
                parent = len(os.listdir(f"/proc/{gateway.pid}/fd")) if LINUX else 0
                for _ in range(4):
                    group = [await gateway.connect() for _ in range(60)]
                    for _ in range(4):
                        await asyncio.gather(*(c.get("/spin?s=0.001") for c in group))
                    for c in group:
                        await c.close()
                kept = [await gateway.connect() for _ in range(20)]
                await asyncio.gather(*(c.get("/spin?s=0.002") for c in kept))
                await asyncio.sleep(0.5)
                if LINUX:
                    # A moved descriptor left in the old epoll set would keep the loop awake.
                    used = lambda: sum(sum(map(int, Path(f"/proc/{p}/stat").read_text().rsplit(")", 1)[1].split()[11:13])) for p in (gateway.pid, *pids))
                    start = used()
                    await asyncio.sleep(1)
                    self.assertLess(used() - start, 15)
                for c in kept:
                    await c.close()
                await asyncio.sleep(0.3)
                after = await counts()
                self.assertEqual(before.keys(), after.keys())
                for pid in before:
                    self.assertLessEqual(after[pid], before[pid] + 2)
                if LINUX:
                    self.assertLessEqual(len(os.listdir(f"/proc/{gateway.pid}/fd")), parent + 1)

    @unittest.skipUnless(LINUX, "only Linux stops a process while its descriptor table grows")
    async def test_descriptor_table_is_grown_before_serving(self):
        async with Launcher(limit=5000) as gateway:
            connection = await gateway.connect()
            self.assertGreaterEqual(int((await connection.get())["table"]), 5000)
            await connection.close()
        async with Launcher(limit=200) as gateway:
            connection = await gateway.connect()
            self.assertGreaterEqual(int((await connection.get())["table"]), 200)
            await connection.close()

    async def test_crashed_worker_is_replaced(self):
        async with Launcher(workers=2) as gateway:
            pids = await gateway.all_ready(2)
            c = await gateway.connect()
            with self.assertRaises((asyncio.IncompleteReadError, ConnectionError)):
                await c.get("/crash")
            fresh = set()
            for _ in range(100):
                fresh |= await gateway.all_ready(1)
                if fresh - pids:
                    break
                await asyncio.sleep(0.05)
            self.assertTrue(fresh - pids)
            self.assertIn("exit code 9", gateway.log)
            self.assertEqual(await gateway.stop(), 0, gateway.log)

    async def test_connections_queued_for_a_stopped_worker_are_answered(self):
        async with Launcher("--stuck-timeout", 3, workers=2) as gateway:
            victim, _ = await gateway.all_ready(2)
            os.kill(victim, signal.SIGSTOP)
            connections = [await gateway.connect() for _ in range(60)]
            replies = await asyncio.gather(*(c.get() for c in connections))
            self.assertNotIn(victim, {r["pid"] for r in replies})
            # With every worker stopped, connections wait in the kernel and the parent stays alive.
            for pid in gateway.children():
                os.kill(pid, signal.SIGSTOP)
            waiting = [await gateway.connect() for _ in range(800 if LINUX else 100)]
            for c in waiting:
                c.write("/")
            await asyncio.sleep(1.5)
            for pid in gateway.children():
                if pid != victim:
                    os.kill(pid, signal.SIGCONT)
            await asyncio.wait_for(asyncio.gather(*(c.read() for c in waiting)), 10)
            for _ in range(60):
                if "is stuck" in gateway.log:
                    break
                await asyncio.sleep(0.1)
            self.assertIn("is stuck", gateway.log)
            await gateway.all_ready(2)
            for c in connections + waiting:
                await c.close()

    async def test_connections_queued_for_a_killed_worker_are_answered(self):
        async with Launcher(workers=2) as gateway:
            victim, _ = await gateway.all_ready(2)
            os.kill(victim, signal.SIGSTOP)
            connections = [await gateway.connect() for _ in range(20)]
            for c in connections:
                c.write("/")
            await asyncio.sleep(0.2)
            os.kill(victim, signal.SIGKILL)
            replies = await asyncio.wait_for(asyncio.gather(*(c.read() for c in connections)), 5)
            self.assertNotIn(victim, {r["pid"] for r in replies})

    async def test_stop_finishes_open_requests_and_streams(self):
        for args in self.variants(False):
            async with Launcher(*args, workers=2) as gateway:
                await gateway.all_ready(2)
                idle, slow, stream = [await gateway.connect() for _ in range(3)]
                await idle.get()
                stream.write("/stream?n=10&s=0.1")
                slow.write("/slow?s=0.8")
                await stream.reader.readuntil(b"part0 ")
                stopping = asyncio.create_task(gateway.stop())
                rest, reply = await asyncio.gather(stream.reader.read(), slow.read())
                self.assertIn(b"part9 ", rest)
                self.assertTrue(rest.endswith(b"end\r\n0\r\n\r\n"), rest)
                self.assertEqual(reply["path"], "/slow")
                self.assertEqual(await idle.reader.read(), b"")
                self.assertEqual(await stopping, 0, gateway.log)
                self.assertEqual(sorted(gateway.notes.read_text().split()), ["settled", "shutdown", "shutdown"])
                with self.assertRaises(OSError):
                    await gateway.connect()

    async def test_stop_timeout_cancels_streams_and_lets_them_settle(self):
        async with Launcher("--graceful-timeout", 0.5, workers=2) as gateway:
            await gateway.all_ready(2)
            c = await gateway.connect()
            c.write("/stream?n=1000&s=0.1")
            await c.reader.readuntil(b"part0 ")
            start = time.monotonic()
            self.assertEqual(await gateway.stop(), 0, gateway.log)
            self.assertLess(time.monotonic() - start, 3)
            with contextlib.suppress(ConnectionError):
                self.assertNotIn(b"end", await c.reader.read())
            notes = gateway.notes.read_text().split()
            self.assertEqual(sorted(notes), ["settled", "shutdown", "shutdown"])

    async def test_blocked_worker_cannot_hold_up_the_stop(self):
        async with Launcher("--graceful-timeout", 0.2, "--settle-timeout", 0.2, workers=2) as gateway:
            victim, _ = await gateway.all_ready(2)
            os.kill(victim, signal.SIGSTOP)
            self.assertEqual(await gateway.stop(), 1)
            self.assertIn("did not stop in time", gateway.log)

    async def test_one_worker_can_be_replaced_without_failures(self):
        async with Launcher("--keep-alive", 30, workers=2) as gateway:
            pids = await gateway.all_ready(2)
            connections = [await gateway.connect() for _ in range(20)]
            for c in connections:
                await c.get()
            victim = next(iter(pids))
            os.kill(victim, signal.SIGTERM)
            await asyncio.sleep(0.5)
            for c in connections:
                self.assertNotEqual((await c.get())["pid"], victim)
            fresh = set()
            for _ in range(100):
                fresh |= await gateway.all_ready(1)
                if fresh - pids:
                    break
                await asyncio.sleep(0.05)
            self.assertTrue(fresh - pids, gateway.log)

    async def test_startup_failure_of_every_worker_is_fatal(self):
        gateway = Launcher(workers=3, env={"WORKER_TEST_FAIL": "1"})
        try:
            self.assertEqual(await asyncio.to_thread(gateway.process.wait, 20), 1)
            self.assertIn("No worker could start", gateway.log)
            self.assertIn("synthetic startup failure", gateway.log)
        finally:
            await gateway.__aexit__()

    async def test_configuration_error_is_reported_without_a_traceback(self):
        gateway = Launcher(app="forgebench_gateway.standalone:from_environment", env={"FORGEBENCH_GATEWAY_TOKEN": "short-secret"})
        try:
            self.assertEqual(await asyncio.to_thread(gateway.process.wait, 20), 1)
            self.assertIn("not started:", gateway.log)
            self.assertNotIn("Traceback", gateway.log)
            self.assertNotIn("short-secret", gateway.log)
        finally:
            await gateway.__aexit__()

    async def test_port_in_use_is_fatal(self):
        async with Launcher(workers=1) as gateway:
            run = await asyncio.to_thread(subprocess.run, [
                sys.executable, "-m", "forgebench_gateway.workers", "--port", str(gateway.port),
            ], cwd=ROOT, capture_output=True, text=True, timeout=20)
            self.assertEqual(run.returncode, 1)
            self.assertIn("Could not listen", run.stderr)

    async def test_workers_stop_when_the_parent_is_killed(self):
        async with Launcher(workers=2) as gateway:
            pids = await gateway.all_ready(2)
            os.kill(gateway.pid, signal.SIGKILL)
            gateway.process.wait()
            for _ in range(100):
                if len(gateway.notes.read_text().split()) == len(pids):
                    break
                await asyncio.sleep(0.05)
            self.assertEqual(gateway.notes.read_text().split(), ["shutdown"] * 2)

    async def test_exhausted_descriptors_delay_connections_without_losing_them(self):
        async with Launcher("--keep-alive", 30, workers=2, limit=64) as gateway:
            await gateway.all_ready(2)
            # macOS keeps at most 128 connections waiting in the kernel.
            count = 300 if LINUX else 170
            connections = [await gateway.connect() for _ in range(count)]
            for c in connections:
                c.write("/")
            answered, used = 0, None
            pending = {asyncio.create_task(c.read()): c for c in connections}
            await asyncio.wait(pending, timeout=1)
            if LINUX:
                stat = lambda: sum(map(int, Path(f"/proc/{gateway.pid}/stat").read_text().rsplit(")", 1)[1].split()[11:13]))
                used = stat()
                await asyncio.sleep(1)
                self.assertLess(stat() - used, 15)
            self.assertLess(sum(t.done() for t in pending), count)
            # Each answered connection that closes makes room for a waiting one.
            while pending:
                done, _ = await asyncio.wait(pending, timeout=10, return_when=asyncio.FIRST_COMPLETED)
                self.assertTrue(done, f"{len(pending)} connections were never answered\n{gateway.log}")
                for task in done:
                    self.assertEqual(task.result()["path"], "/")
                    answered += 1
                    await pending.pop(task).close()
            self.assertEqual(answered, count)
            self.assertEqual(await gateway.stop(), 0, gateway.log)

    @unittest.skipUnless(shutil.which("openssl"), "needs openssl")
    async def test_tls_connections_stay_with_their_worker(self):
        with tempfile.TemporaryDirectory() as root:
            cert, key = f"{root}/cert.pem", f"{root}/key.pem"
            subprocess.run([
                "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=localhost",
                "-keyout", key, "-out", cert,
            ], check=True, capture_output=True)
            context = ssl.create_default_context(cafile=cert)
            context.check_hostname = False
            async with Launcher("--ssl-certfile", cert, "--ssl-keyfile", key, "--keep-alive", 30, workers=2) as gateway:
                connections = [await gateway.connect(ssl=context) for _ in range(24)]
                homes = [r["pid"] for r in await asyncio.gather(*(c.get() for c in connections))]
                for _ in range(10):
                    replies = await asyncio.gather(*(c.get("/spin?s=0.002") for c in connections))
                    self.assertEqual([r["pid"] for r in replies], homes)


class ParentTest(unittest.TestCase):
    def test_parent_does_not_import_the_application(self):
        code = (
            "import sys, forgebench_gateway.workers\n"
            "print([m for m in ('uvicorn', 'fastapi', 'forgebench_gateway.standalone') if m in sys.modules])"
        )
        self.assertEqual(subprocess.check_output([sys.executable, "-c", code], cwd=ROOT, text=True).strip(), "[]")

    def test_accept_errors_pause_or_continue(self):
        from forgebench_gateway.workers import Options, Supervisor

        parent = Supervisor(Options(workers=1, port=0))
        real = parent.listener

        class Listener:
            script = []
            fileno = real.fileno

            def accept(self):
                raise self.script.pop(0)

        try:
            parent.listener = Listener()
            Listener.script = [OSError(errno.ECONNABORTED, "aborted"), OSError(errno.EMFILE, "Too many open files")]
            with self.assertLogs("forgebench_gateway.workers", "WARNING"):
                parent.accept(100.0)
            self.assertFalse(Listener.script)
            self.assertGreater(parent.accept_at, 100.0)
            Listener.script = [OSError(errno.ECONNABORTED, "aborted"), BlockingIOError()]
            parent.accept_at = 0
            parent.accept(200.0)
            self.assertEqual(parent.accept_at, 0)
        finally:
            real.close()
            parent.selector.close()
            for worker in parent.workers:
                worker.inbox.close()
                worker.outbox.close()


if __name__ == "__main__":
    unittest.main()
