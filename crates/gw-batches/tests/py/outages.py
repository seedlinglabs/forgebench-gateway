"""Batches that were abandoned, damaged or polled twice. usage: outages.py [NAME...]"""
import json
import random
import sys
import threading
import time

import common
from cases import Setup, rows
from common import Native
from provider import CHAT, EMBED, line


def abandon_during_the_post_never_returns_the_money():
    """The gateway is waiting for the answer to its POST. An operator says that it never arrived."""
    with Setup() as s:
        file = s.upload()
        other = Native(s.site, s.provider)
        arrived, go = threading.Event(), threading.Event()
        serve = s.provider.serve

        def slow(method, path, headers, body):
            answer = serve(method, path, headers, body)
            if (method, path) == ("POST", "/v1/batches") and not go.is_set():
                arrived.set()
                s.provider.lock.release()
                go.wait(20)
                s.provider.lock.acquire()
            return answer

        s.provider.serve = slow
        body = json.dumps(dict(input_file_id=file, endpoint=CHAT, completion_window="24h")).encode()
        s.side.start("http", **Native.message("POST", "/v1/batches", "ka", body, headers=[("content-type", "application/json")]))
        assert arrived.wait(10)
        ledger = dict(ledger_id=s.site.ledger_id)
        [record] = other.reconcile("inspect", **ledger)["ok"]["unresolved"]
        answer = other.reconcile("abandon", **ledger, attempt=record["attempt"], evidence="confirmed_non_submission")
        spent = s.spent()
        go.set()
        status = Native.reply(s.side.finish())[0]
        again = s.create(file)[0]
        other.close()
        print("    abandon", answer, "spent", spent, "client got", status, "second submission", again, "provider jobs", len(s.provider.jobs))
        assert len(s.provider.jobs) == 1 and spent[0][1] is None, "one batch is running that nobody pays for"


def an_old_claim_can_be_abandoned():
    with Setup() as s:
        from cases import create_with_fault
        file = s.upload()
        assert create_with_fault(s, file, "cut") == 503
        ledger = dict(ledger_id=s.site.ledger_id)
        [record] = s.side.reconcile("inspect", **ledger)["ok"]["unresolved"]
        for wrong in ("yes", "confirmed_non_spend", ""):
            assert "error" in s.side.reconcile("abandon", **ledger, attempt=record["attempt"], evidence=wrong)
        # Python's claims have no time: the wait begins with the first call.
        s.site.sql("UPDATE batch_jobs SET poll_after=0")
        for _ in range(2):
            early = s.side.reconcile("abandon", **ledger, attempt=record["attempt"], evidence="confirmed_non_submission")
            assert early == {"error": 409} and s.spent()[0][1] is None, early
        s.site.sql("UPDATE batch_jobs SET poll_after=poll_after-600")
        done = s.side.reconcile("abandon", **ledger, attempt=record["attempt"], evidence="confirmed_non_submission")
        assert done == {"ok": {"stage": "released"}}, done
        assert s.spent()[0][1] == "0"
        assert "error" in s.side.reconcile("abandon", **ledger, attempt=record["attempt"], evidence="confirmed_non_submission")


def abandon_refuses_a_job_with_an_id():
    with Setup() as s:
        s.create(s.upload())
        ledger = dict(ledger_id=s.site.ledger_id)
        [record] = s.side.reconcile("inspect", **ledger)["ok"]["unresolved"]
        for command, more in (("abandon", dict(evidence="confirmed_non_submission")), ("release", {})):
            assert "error" in s.side.reconcile(command, **ledger, attempt=record["attempt"], **more)
        assert s.spent()[0][1] is None


def one_damaged_deletion_does_not_stop_the_others():
    with Setup() as s:
        files = [s.upload() for _ in range(2)]
        for file in files:
            s.side.do("http_fault", kind="cut", after=0, **Native.message("DELETE", "/v1/files/" + file, "ka"))
        s.site.sql("UPDATE batch_files SET envelope=x'00' WHERE ordinal=1")
        done = s.side.reconcile("deletes", ledger_id=s.site.ledger_id)
        assert done == {"ok": dict(deleted=1, restored=0, unknown=1)}, done


def deletions_after_the_first_hundred_are_reached():
    """100 deletions whose route is gone must not hide the next one."""
    with Setup() as s:
        for _ in range(101):
            file = s.upload()
            s.side.do("http_fault", kind="cut", after=0, **Native.message("DELETE", "/v1/files/" + file, "ka"))
        s.site.sql("UPDATE batch_files SET envelope=x'00' WHERE ordinal<=100")
        done = s.side.reconcile("deletes", ledger_id=s.site.ledger_id)
        assert done.get("ok", {}).get("deleted") == 1, done


def wide_lines_are_checked_in_linear_time():
    with Setup(max_bytes=4 << 20, max_lines=1000) as s:
        for name, make in {
            "messages": lambda n: dict(model="chat", max_tokens=9, messages=[dict(role="user", content="a")] * n),
            "members": lambda n: {"model": "chat", "max_tokens": 9, "messages": [dict(role="user", content="a")],
                                  **{f"k{i}": 1 for i in range(n)}},
            "message members": lambda n: dict(model="chat", max_tokens=9, messages=[
                {"role": "user", "content": "a", **{f"k{i}": 1 for i in range(n)}}]),
            "tools": lambda n: dict(model="chat", max_tokens=9, messages=[dict(role="user", content="a")], tools=[
                {"type": "function", "function": {"name": "f", "parameters": {"type": "object",
                 "properties": {f"p{i}": {"type": "string"} for i in range(n)}, "required": [f"p{i}" for i in range(n)]}}}]),
        }.items():
            took = []
            for n in (10_000, 40_000):
                start = time.time()
                status = common.upload(s.side, "ka", line(dict(custom_id="x", method="POST", url=CHAT, body=make(n))))[0]
                took.append(time.time() - start)
            print(f"    {name}: {status}, {took[0]:.2f} s, {took[1]:.2f} s")
            assert took[1] < took[0] * 8 + 0.5, name


def file_names_reach_nothing():
    with Setup() as s:
        for name in (b"../../etc/passwd", b'a\\"; purpose=\\"x', b"caf\xc3\xa9", b"%0d%0aX-Evil: 1"):
            body, header = common.multipart(rows(CHAT, 1), filename=name)
            status, headers, text = s.side.http("POST", "/v1/files", "ka", body, headers=[header])
            assert status in (200, 400) and name not in text and b"Evil" not in str(headers).encode()
        # The provider's fake asserts its exact headers and the constant name.
        for path in ("/v1/files/file-R1", "/v1/files/..%2Ffile-R1", "/v1/batches/batch_R1", "/v1/files/file-fb-" + "0" * 64):
            assert s.get(path) == s.get("/v1/files/file-fb-" + "1" * 64), path


def settled_once_by_two_pollers():
    with Setup() as s:
        others = [Native(s.site, s.provider) for _ in range(2)]
        for turn in range(12):
            url = CHAT if turn % 2 else EMBED
            s.create(s.upload(data=rows(url, 3)), endpoint=url)
            s.finish(turn, random.Random(turn).choice(["completed", "expired", "cancelled", "failed"]))
            for side in others + [s.side]:
                s.site.make_due()
                side.start("poll")
            for side in others + [s.side]:
                side.finish()
        for _ in range(12):
            s.site.make_due()
            s.side.poll()
        held = s.site.sql("SELECT count(*) FROM budget_attempts WHERE actual IS NULL")
        left = s.site.sql("SELECT phase, count(*) FROM batch_jobs GROUP BY phase")
        assert held == [(0,)] and left == [("done", 12)], (held, left)
        for scope, cap, balance in s.site.sql("SELECT scope, cap, balance FROM budget_scopes"):
            used = sum(int(a) for (a,) in s.site.sql("SELECT actual FROM budget_attempts WHERE scope=?", scope))
            assert int(cap) - used == int(balance), scope
        for side in others:
            side.close()


if __name__ == "__main__":
    failed = []
    for name, case in list(globals().items()):
        if callable(case) and getattr(case, "__module__", "") == "__main__" and (not sys.argv[1:] or name in sys.argv[1:]):
            print(name.replace("_", " "), flush=True)
            try:
                case()
            except Exception as error:
                failed.append(name)
                print("    FAILED", type(error).__name__, error, flush=True)
    print("failed", failed)
    sys.exit(bool(failed))
