"""Kill the native gateway at every file and network operation, then recover and reconcile.

usage: kill.py [FROM TO] [torn]
Python and native take turns in recovering. Afterwards no money may be held, every charge must be
what the provider's files say, and no input may have been submitted twice.
"""
import json
import os
import random
import subprocess
import sys
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

from common import Native, Python, Site, create, upload
from provider import CHAT, EMBED, Provider, line
from routes import World, recompute

SHIM = f"/tmp/P27-kill-{os.getpid()}.so"


def rows(url, count):
    body = dict(model="chat", messages=[dict(role="user", content="hi")], max_tokens=9) if url == CHAT else dict(
        model="vec", input="hi", dimensions=2)
    return b"".join(line(dict(custom_id=f"row-{n}", method="POST", url=url, body=body)) for n in range(count))


def scenario(side, provider, done):
    """Two batches from upload to settlement. `done` collects every answer that arrived."""
    def ask(name, reply, wanted=200):
        assert reply[0] == wanted, (name, reply)
        done.append((name, json.loads(reply[2]) if reply[1]["content-type"] == "application/json" else reply[2]))
        return done[-1][1]

    first = ask("upload 1", upload(side, "ka", rows(CHAT, 3)))["id"]
    batch = ask("create 1", create(side, "ka", first, CHAT, {"a": "b"}))["id"]
    provider.advance("batch_R2", random.Random(5), "completed")
    done.append(("poll", side.poll()))
    assert done[-1][1] == {"ok": True}, done[-1]
    shown = ask("get 1", side.http("GET", "/v1/batches/" + batch, "ka"))
    assert shown["status"] == "completed", shown
    ask("content", side.http("GET", f"/v1/files/{shown['output_file_id']}/content", "ka"))
    second = ask("upload 2", upload(side, "ka", rows(EMBED, 2)))["id"]
    batch = ask("create 2", create(side, "ka", second, EMBED))["id"]
    ask("cancel 2", side.http("POST", f"/v1/batches/{batch}/cancel", "ka"))
    provider.advance(list(provider.jobs)[-1], random.Random(6), "cancelled")
    assert ask("get 2", side.http("GET", "/v1/batches/" + batch, "ka"))["status"] == "cancelled"
    ask("delete 1", side.http("DELETE", "/v1/files/" + first, "ka"))


def recover(site, provider, turn, seen, done):
    world = World.__new__(World)
    world.site, world.provider = site, provider
    side = (Python if turn % 2 else Native)(site, provider)
    native = side if side.name == "native" else Native(site, provider)
    recompute(world)
    ledger = dict(ledger_id=site.ledger_id)
    # What the client was told is there.
    told = dict(done)
    for name in ("1", "2"):
        if "create " + name in told:
            status, _, body = side.http("GET", "/v1/batches/" + told["create " + name]["id"], "ka")
            assert status == 200, (status, body)
    if "delete 1" in told:
        assert side.http("GET", "/v1/files/" + told["delete 1"]["id"], "ka")[0] == 404
    page = side.reconcile("inspect", **ledger)["ok"]
    for record in page["unresolved"]:
        seen["found " + record["stage"]] += 1
        of = dict(ledger, attempt=record["attempt"])
        if record["stage"] == "pending":
            assert side.reconcile("release", **of) == {"ok": {"stage": "released"}}
        elif record["stage"] == "dispatched":
            from cryptography.fernet import Fernet
            from common import STORAGE_KEY
            [(blob,)] = site.sql("SELECT envelope FROM batch_jobs WHERE attempt=?", record["attempt"])
            marker = json.loads(Fernet(STORAGE_KEY).decrypt(blob))[2]["marker"]
            match = [n for n, j in provider.jobs.items() if j["metadata"]["forgebench_batch_intent"] == marker]
            assert "error" in side.reconcile("release", **of)
            if match:
                wrong = [n for n in provider.jobs if n not in match]
                if wrong:
                    assert "error" in side.reconcile("bind", **of, provider_id=wrong[0])
                assert side.reconcile("bind", **of, provider_id=match[0])["ok"]["stage"] in ("live", "reporting", "done")
                seen["bound"] += 1
            else:
                assert "error" in native.reconcile("abandon", **of)
                early = native.reconcile("abandon", **of, evidence="confirmed_non_submission")
                assert early == {"error": 409}, early
                site.sql("UPDATE batch_jobs SET poll_after=poll_after-600 WHERE phase='dispatched'")
                answer = native.reconcile("abandon", **of, evidence="confirmed_non_submission")
                assert answer == {"ok": {"stage": "released"}}, answer
                seen["abandoned"] += 1
    for name in list(provider.jobs):
        provider.advance(name, random.Random(7), "completed" if provider.jobs[name]["status"] != "cancelling" else "cancelled")
    site.make_due()
    for _ in range(4):
        side.poll()
    assert native.reconcile("deletes", **ledger)["ok"]["unknown"] == 0
    assert side.reconcile("inspect", **ledger)["ok"]["unresolved"] == [], site.dump()
    assert site.sql("SELECT count(*) FROM budget_attempts WHERE actual IS NULL") == [(0,)]
    assert site.sql("SELECT count(*) FROM batch_files WHERE state='deleting'") == [(0,)]
    recompute(world)
    # What is listed can be read, and new work is possible.
    listed = json.loads(side.http("GET", "/v1/files", "ka")[2])["data"]
    for file in listed:
        assert side.http("GET", f"/v1/files/{file['id']}/content", "ka")[0] == 200, file
    assert len(listed) == sum(f["purpose"] == "batch" or True for f in provider.files.values()) - seen_orphans(site, provider)
    fresh = json.loads(upload(side, "ka", rows(CHAT, 1))[2])["id"]
    assert create(side, "ka", fresh, CHAT)[0] == 200
    side.close()
    if native is not side:
        native.close()


def seen_orphans(site, provider):
    """Uploads that arrived at the provider but whose answer was lost. They cost nothing."""
    dump = site.dump()
    return sum(f'"{name}"' not in dump for name in provider.files)


def main():
    numbers = [int(a) for a in sys.argv[1:] if a.isdigit()]
    first, last = numbers if numbers else (1, 1_000_000)
    torn = {"KILL_TORN": "1"} if "torn" in sys.argv else {}
    subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-o", SHIM, Path(__file__).with_name("kill.c"), "-ldl"], check=True)
    seen, at, survived = Counter(), first - 1, False
    while not survived and at < last:
        at += 1
        with TemporaryDirectory() as root:
            site, provider, done = Site(root), Provider(), []
            site.register("ka", "a")
            try:
                side = Native(site, provider, {"LD_PRELOAD": SHIM, "KILL_AT": str(at), **torn})
                scenario(side, provider, done)
                side.close()
                survived = True
            except (EOFError, BrokenPipeError):
                seen["kills"] += 1
                seen["after " + (done[-1][0] if done else "start")] += 1
            if not survived or first > 1:
                try:
                    recover(site, provider, at, seen, done)
                except BaseException:
                    print("kill at", at, "answers", [name for name, _ in done], "calls", provider.calls)
                    raise
            provider.close()
        if at % 100 == 0:
            print("at", at, flush=True)
    print("kill", first, at, "survived" if survived else "more", dict(seen))


if __name__ == "__main__":
    main()
