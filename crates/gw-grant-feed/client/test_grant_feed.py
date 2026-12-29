"""`python -m unittest test_grant_feed` in this directory. The gateways here are fakes that misbehave
on purpose. tests/py/end_to_end.py runs the client against real ones."""

from __future__ import annotations

import json
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from typing import Any

from grant_feed import Change, FeedError, Gateway, Grant, Publisher, Snapshot, digest_of

TOKEN = "synthetic-feed-token-0123456789abcdef"
LEASE = 1


class Fake:
    """The rules of the feed in a few lines, plus faults."""

    def __init__(self) -> None:
        self.revision: int | None = None
        self.keys: set[str] = set()
        self.step = 0
        self.last: tuple[str, bytes] | None = None
        self.seen: list[tuple[str, int]] = []
        self.lease = LEASE
        self.lose_answers = 0
        self.slow_status = 0.0
        self.issued: list[int] = []
        self.refuse: list[str] = []
        self.hang = threading.Event()
        self.hang.set()
        fake = self

        class Handler(BaseHTTPRequestHandler):
            def answer(self) -> None:
                fake.hang.wait(20)
                body = self.rfile.read(int(self.headers.get("content-length", 0)))
                if self.headers["authorization"] != f"Bearer {TOKEN}":
                    return self.reply(401, {"error": "token"})
                error = fake.apply(self.command, (self.headers["if-match"] or "").strip('"'), body)
                if self.command != "GET" and fake.lose_answers:
                    fake.lose_answers -= 1
                    self.close_connection = True
                    return
                self.reply(409 if error else 200, {**fake.status(), **({"error": error, "message": "no", "snapshot_needed": error not in ("future", "busy")} if error else {})})

            def reply(self, status: int, answer: dict[str, Any]) -> None:
                data = json.dumps(answer).encode()
                self.send_response(status)
                self.send_header("content-length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            do_GET = do_PUT = do_PATCH = answer

            def log_message(self, *_: object) -> None: ...

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.server.handle_error = lambda *_: None  # type: ignore[method-assign]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.gateway = Gateway(f"http://127.0.0.1:{self.server.server_port}", token=TOKEN, timeout=0.5, plain_loopback=True)

    def status(self) -> dict[str, Any]:
        return {"state": f"x.{self.step}", "revision": self.revision, "fresh": True, "count": len(self.keys), "age_seconds": 0.0, "lease_seconds": self.lease}

    def restart(self) -> None:
        self.revision, self.keys, self.step, self.last = None, set(), self.step + 1000, None

    def apply(self, method: str, state: str, raw: bytes) -> str | None:
        if method == "GET":
            time.sleep(self.slow_status)
            return None
        body = json.loads(raw)
        self.issued.append(body["issued_at"])
        self.seen.append((method, body["revision"]))
        if self.refuse:
            return self.refuse.pop()
        if state != f"x.{self.step}":
            return None if self.last == (state, raw) else "state"
        if method == "PATCH":
            if body["base"] != self.revision:
                return "gap"
            self.keys = (self.keys | {g["digest"] for g in body.get("add", [])}) - set(body.get("revoke", []))
            self.last = (state, raw)
        else:
            if self.revision is not None and body["revision"] <= self.revision:
                return "revision"
            self.keys, self.last = {g["digest"] for g in body["grants"]}, None
        self.revision = body["revision"]
        self.step += 1
        return None


def grant(key: str) -> Grant:
    return Grant(digest_of(key), "client", ["m"], ["/v1/chat/completions"])


class Database:
    def __init__(self) -> None:
        self.revision, self.keys, self.reads = 1, {"a", "b"}, 0

    def read(self) -> Snapshot:
        self.reads += 1
        return Snapshot(self.revision, [grant(key) for key in sorted(self.keys)])

    def revoke(self, key: str) -> Change:
        self.keys.discard(key)
        self.revision += 1
        return Change(self.revision - 1, self.revision, revoke=[digest_of(key)])

    def renew(self) -> Change:
        self.revision += 1
        return Change(self.revision - 1, self.revision)


class PublisherTest(unittest.TestCase):
    def setUp(self) -> None:
        self.fakes = [Fake(), Fake()]
        self.db = Database()
        self.publisher = self.make()

    def make(self, patience: float = 2.0) -> Publisher:
        publisher = Publisher([f.gateway for f in self.fakes], self.db.read, lease_seconds=LEASE, margin=0.3, patience=patience)
        self.addCleanup(publisher.close)
        return publisher

    def test_snapshot_then_changes(self) -> None:
        self.assertEqual(len(self.publisher.sync().confirmed), 2)
        self.assertLessEqual(self.db.reads, 2)
        report = self.publisher.send(self.db.revoke("a"))
        self.assertTrue(report.done and len(report.confirmed) == 2, report)
        for fake in self.fakes:
            self.assertEqual(fake.keys, {digest_of("b")})
            self.assertEqual(fake.seen, [("PUT", 1), ("PATCH", 2)])

    def test_a_lost_answer(self) -> None:
        self.publisher.sync()
        self.fakes[0].lose_answers = 1
        report = self.publisher.send(self.db.revoke("a"))
        self.assertEqual(len(report.confirmed), 2)
        self.assertEqual(self.fakes[0].seen, [("PUT", 1), ("PATCH", 2), ("PATCH", 2)])
        # Of a snapshot too.
        self.fakes[1].restart()
        self.fakes[1].lose_answers = 1
        self.assertEqual(self.publisher.sync().waiting, {})

    def test_restarts_gaps_and_refusals_end_in_a_snapshot(self) -> None:
        self.publisher.sync()
        self.fakes[0].restart()
        self.fakes[1].refuse = ["future", "mismatch"]
        report = self.publisher.send(self.db.revoke("a"))
        self.assertEqual(len(report.confirmed), 2, report)
        for fake in self.fakes:
            self.assertEqual((fake.keys, fake.revision), ({digest_of("b")}, 2))

    def test_a_hanging_gateway_holds_up_nobody(self) -> None:
        publisher = self.make(patience=0.2)
        publisher.sync()
        self.fakes[0].hang.clear()
        begun = time.monotonic()
        report = publisher.send(self.db.revoke("a"))
        for _ in range(3):
            publisher.send(self.db.renew())
        self.assertLess(time.monotonic() - begun, 1.0)
        self.assertEqual(self.fakes[1].revision, self.db.revision)
        self.assertEqual(list(report.waiting), [self.fakes[0].gateway.address])
        self.assertFalse(report.done)
        # It counts as done only when its last possible lease is over.
        report = publisher.wait(2, timeout=5)
        self.assertTrue(report.done and report.lapsed, report)
        self.assertGreater(time.monotonic() - begun, LEASE + 0.2)
        # Alive again, it gets what it missed.
        self.fakes[0].hang.set()
        report = publisher.wait(publisher.send(self.db.renew()).revision, timeout=5)
        time.sleep(0.6)
        publisher.sync()
        self.assertNotIn(digest_of("a"), self.fakes[0].keys)

    def test_unreachable_from_the_start(self) -> None:
        """An earlier publisher could have given it a lease a moment ago."""
        self.fakes[0].server.shutdown()
        self.fakes[0].server.server_close()
        publisher = self.make()
        report = publisher.send(self.db.revoke("a"))
        self.assertIn("unreachable", report.waiting[self.fakes[0].gateway.address])
        self.assertFalse(publisher.wait(2, timeout=0.3).done)
        self.assertTrue(publisher.wait(2, timeout=5).done)

    def test_an_old_read_is_never_sent(self) -> None:
        self.publisher.sync()
        self.db.revoke("a")
        old = Snapshot(1, [grant("a"), grant("b")])
        self.db.read = lambda: old  # type: ignore[method-assign]
        publisher = self.make()
        report = publisher.wait(2, timeout=0.3)
        self.assertFalse(report.done)
        self.assertIn("stale_read", str(report.waiting))
        self.assertEqual(self.fakes[0].seen, [("PUT", 1)])

    def test_nothing_older_leaves_after_a_report(self) -> None:
        self.publisher.sync()
        old = self.db.renew()
        new = self.db.revoke("a")
        self.publisher.send(new)
        self.publisher.send(old)
        for fake in self.fakes:
            self.assertEqual((fake.revision, fake.keys), (3, {digest_of("b")}))
            self.assertNotIn(("PATCH", 2), fake.seen)

    def test_a_broken_database(self) -> None:
        def read() -> Snapshot:
            raise RuntimeError("password=hunter2")

        self.db.read = read  # type: ignore[method-assign]
        report = self.make().wait(1, timeout=0.2)
        self.assertEqual(set(report.waiting.values()), {"read failed: RuntimeError"})

    def test_a_longer_lease_than_agreed(self) -> None:
        self.fakes[0].lease = LEASE + 5
        report = self.publisher.wait(1, timeout=0.2)
        self.assertIn("lease of 6 seconds", report.waiting[self.fakes[0].gateway.address])

    def test_a_longer_lease_is_waited_for(self) -> None:
        """The control plane came back with a shorter lease. The gateway still has the long one."""
        self.fakes[0].lease = LEASE + 2
        begun = time.monotonic()
        report = self.publisher.wait(1, timeout=LEASE + 1)
        self.assertEqual(list(report.waiting), [self.fakes[0].gateway.address])
        report = self.publisher.wait(1, timeout=5)
        self.assertEqual(report.lapsed, (self.fakes[0].gateway.address,))
        self.assertGreater(time.monotonic() - begun, LEASE + 2)

    def test_every_message_starts_a_lease(self) -> None:
        """Also one that went out long after the start of this publisher."""
        publisher = self.make(patience=0.2)
        publisher.sync()
        time.sleep(LEASE + 0.5)
        publisher.send(self.db.renew())
        self.fakes[0].hang.clear()
        report = publisher.send(self.db.revoke("a"))
        self.assertEqual(list(report.waiting), [self.fakes[0].gateway.address], report)
        self.fakes[0].hang.set()

    def test_the_margin_counts(self) -> None:
        self.fakes[0].server.shutdown()
        self.fakes[0].server.server_close()
        publisher = Publisher([self.fakes[0].gateway], self.db.read, lease_seconds=LEASE, margin=1.0, patience=0.2)
        self.addCleanup(publisher.close)
        self.assertFalse(publisher.wait(1, timeout=LEASE + 0.6).done)
        self.assertTrue(publisher.wait(1, timeout=3).done)

    def test_nothing_older_than_a_known_revision_leaves(self) -> None:
        self.publisher.sync()
        old = self.db.renew()
        self.db.revoke("a")
        self.publisher.wait(3, timeout=0)
        self.publisher.send(old)
        for fake in self.fakes:
            self.assertEqual((fake.seen, fake.keys), ([("PUT", 1), ("PUT", 3)], {digest_of("b")}))

    def test_a_read_begins_after_the_state_is_known(self) -> None:
        self.fakes[1].slow_status = 0.3
        self.publisher.sync()
        self.assertEqual(self.db.reads, 2, "the first read began before the second gateway had answered")

    def test_a_snapshot_is_as_old_as_the_start_of_its_read(self) -> None:
        begun, read = [], self.db.read

        def slow() -> Snapshot:
            begun.append(time.time())
            time.sleep(1.1)
            return read()

        publisher = Publisher([self.fakes[0].gateway], slow, lease_seconds=LEASE + 4, patience=4)
        self.addCleanup(publisher.close)
        publisher.sync()
        self.assertLessEqual(self.fakes[0].issued[0], begun[0])

    def test_wrong_arguments(self) -> None:
        for address, token in [("http://10.0.0.1:1", TOKEN), ("http://127.0.0.1:1", None), ("127.0.0.1:1", TOKEN), ("unix:feed", None)]:
            with self.assertRaises(ValueError):
                Gateway(address, token=token, plain_loopback=True)
        with self.assertRaisesRegex(ValueError, "plain_loopback"):
            Gateway("http://127.0.0.1:1", token=TOKEN)
        for key in ("", "a b", "é"):
            with self.assertRaises(ValueError):
                digest_of(key)
        with self.assertRaises(ValueError):
            Grant("0" * 64, "c", "gpt", ["/v1/models"]).as_json()
        with self.assertRaises(FeedError) as caught:
            Gateway(self.fakes[0].gateway.address, token="x" * 40, plain_loopback=True).status()
        self.assertEqual(caught.exception.code, "token")


if __name__ == "__main__":
    unittest.main()
