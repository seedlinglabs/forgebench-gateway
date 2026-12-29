"""Single cases that random runs rarely reach. Each name says what must hold."""
import json
import os
import random
import sqlite3
import sys
import time
from contextlib import closing
from tempfile import TemporaryDirectory

from common import CLIENTS, DAILY, STORAGE_KEY, Native, Python, Site, create, upload
from kill import rows
from provider import CHAT, EMBED, Provider, line


class Setup:
    def __init__(self, side=Native, **options):
        self.root = TemporaryDirectory()
        self.site, self.provider = Site(self.root.name, **options), Provider()
        self.site.register("ka", "a")
        self.site.register("ka2", "a")
        self.site.register("kb", "b")
        self.side = side(self.site, self.provider)

    def __enter__(self):
        return self

    def __exit__(self, *error):
        self.side.close()
        self.provider.close()
        self.root.cleanup()

    def get(self, path, key="ka", **options):
        status, headers, body = self.side.http("GET", path, key, **options)
        return status, json.loads(body) if headers.get("content-type") == "application/json" else body

    def upload(self, key="ka", data=None):
        status, _, body = upload(self.side, key, rows(CHAT, 3) if data is None else data)
        assert status == 200, body
        return json.loads(body)["id"]

    def create(self, file, key="ka", endpoint=CHAT):
        status, _, body = create(self.side, key, file, endpoint)
        return status, json.loads(body)

    def finish(self, seed=3, status="completed"):
        self.provider.advance(list(self.provider.jobs)[-1], random.Random(seed), status)

    def spent(self):
        return self.site.sql("SELECT DISTINCT estimate, actual FROM budget_attempts")


# Three lines of 91 bytes with 1,280 tokens for each, at 2 units, and 27 tokens of output at 7.
HELD = str(3 * (91 + 1280) * 2 + 27 * 7)


def another_key_sees_nothing():
    with Setup() as s:
        file = s.upload()
        _, batch = s.create(file)
        s.finish()
        shown = s.get("/v1/batches/" + batch["id"])[1]
        calls = len(s.provider.calls)
        for key in ("ka2", "kb"):  # The same client's other key, and another client in the same team.
            for path in ("/v1/files/" + file, f"/v1/files/{file}/content", "/v1/batches/" + batch["id"],
                         "/v1/files/" + shown["output_file_id"], f"/v1/files/{shown['output_file_id']}/content"):
                assert s.get(path, key)[0] == 404, path
            for path in ("/v1/files", "/v1/batches"):
                assert s.get(path, key)[1]["data"] == []
                assert s.get(path, key, query="after=" + (file if "files" in path else batch["id"]))[0] == 404
            assert s.create(file, key)[0] == 404
            assert s.side.http("DELETE", "/v1/files/" + file, key)[0] == 404
            assert s.side.http("POST", f"/v1/batches/{batch['id']}/cancel", key)[0] == 404
        assert len(s.provider.calls) == calls, "nothing was asked for them"
        for private in ("file-R1", "batch_R2", "file-R3"):  # The provider's own IDs are no handles.
            assert s.get("/v1/files/" + private)[0] == 404 and s.get("/v1/batches/" + private)[0] == 404


def answers_hold_nothing_private():
    with Setup() as s:
        file = s.upload()
        texts = [json.dumps(s.create(file)[1])]
        s.finish()
        page = s.get("/v1/batches")[1]
        batch = page["data"][0]["id"]
        for path in ("/v1/batches/" + batch, "/v1/batches", "/v1/files"):
            texts.append(json.dumps(s.get(path)[1]))
        for entry in s.get("/v1/files")[1]["data"]:
            texts.append(s.side.http("GET", f"/v1/files/{entry['id']}/content", "ka")[2].decode())
        job = json.loads(s.site.dump().split("batch_jobs", 1)[1].split("'[\"", 1)[1].rsplit("}]'", 1)[0].join(['["', "}]"]))[2]
        wire = [json.loads(r)["custom_id"] for r in s.provider.files["file-R1"]["data"].splitlines()]
        for secret in ("private", "batch_R", "file-R", "gpt-", job["marker"], job["attempt"], job["owner"], *wire):
            assert not any(secret in text for text in texts), secret


def the_database_holds_no_text():
    with Setup() as s:
        s.create(s.upload(data=rows(CHAT, 3).replace(b"row-", b"canary-")))
        s.finish()
        s.side.poll()
        raw = b"".join((s.site.root / name).read_bytes() for name in os.listdir(s.site.root) if name.startswith("spend.db"))
        for secret in (b"canary", b"file-R", b"batch_R", b"file-fb-", b"batch_fb_"):
            assert secret not in raw, secret


def nothing_was_sent_so_the_money_returns():
    with Setup() as s:
        file = s.upload()
        status = create_with_fault(s, file, "connect")
        assert status == 503, status
        assert s.spent() == [(HELD, "0")] and s.provider.jobs == {}
        assert s.create(file)[0] == 200, "the file can be used again"
        assert len(s.provider.jobs) == 1


def an_answer_was_lost_so_the_money_stays():
    with Setup() as s:
        file = s.upload()
        assert create_with_fault(s, file, "cut") == 503
        assert s.spent() == [(HELD, None)] and len(s.provider.jobs) == 1
        assert s.create(file)[0] == 409, "never a second submission"
        assert s.get("/v1/batches")[1]["data"] == []
        ledger = dict(ledger_id=s.site.ledger_id)
        [record] = s.side.reconcile("inspect", **ledger)["ok"]["unresolved"]
        assert record["stage"] == "dispatched"
        bound = s.side.reconcile("bind", **ledger, attempt=record["attempt"], provider_id="batch_R2")
        assert bound == {"ok": {"stage": "live"}}, bound
        s.finish()
        s.site.make_due()
        s.side.poll()
        assert s.get("/v1/batches")[1]["data"][0]["status"] == "completed"
        assert s.spent()[0][1] is not None


def create_with_fault(s, file, kind):
    """Fail the exchange after the input was read back."""
    return s.side.reply(s.side.do("http_fault", kind=kind, after=1, **Native.message(
        "POST", "/v1/batches", "ka", json.dumps(dict(input_file_id=file, endpoint=CHAT, completion_window="24h")).encode(),
        headers=[("content-type", "application/json")])))[0]


def a_cancel_that_was_not_sent_can_be_repeated():
    with Setup() as s:
        _, batch = s.create(s.upload())
        path = f"/v1/batches/{batch['id']}/cancel"
        for kind, status in (("connect", 503), ("cut", 503)):
            answer = s.side.do("http_fault", kind=kind, after=0, **Native.message("POST", path, "ka"))
            assert answer["status"] == status, answer
        assert s.side.http("POST", path, "ka")[0] == 409, "the second one may have arrived"
        assert s.provider.calls.count(("POST", "/v1/batches/batch_R2/cancel")) == 1


def a_lost_deletion_can_be_resolved():
    for gone in (True, False):
        with Setup() as s:
            file = s.upload()
            answer = s.side.do("http_fault", kind="cut", after=0, **Native.message("DELETE", "/v1/files/" + file, "ka"))
            assert answer["status"] == 503 and s.get("/v1/files/" + file)[0] == 404
            if not gone:
                s.provider.files["file-R1"] = dict(id="file-R1", object="file", purpose="batch", bytes=567, status="processed",
                                                  created_at=1_700_000_001, data=b"")
            done = s.side.reconcile("deletes", ledger_id=s.site.ledger_id)
            assert done == {"ok": dict(deleted=int(gone), restored=int(not gone), unknown=0)}, done
            assert (s.get("/v1/files")[1]["data"] == []) is gone


def a_key_that_ends_gets_nothing():
    with Setup() as s:
        file = s.upload()
        _, batch = s.create(file)
        s.finish()
        original, key_id = s.provider.route, dict(sql_keys(s.site))["ka"]

        def route(*args):
            s.site.keys.set_blocked(key_id, True)  # While the provider works on the answer.
            return original(*args)

        s.provider.route = route
        assert s.get("/v1/batches/" + batch["id"])[0] == 404
        s.provider.route = original
        assert s.get("/v1/batches")[0] == 401
        assert s.spent()[0][1] is not None, "but it was settled"
        s.site.keys.set_blocked(key_id, False)
        assert s.get("/v1/batches/" + batch["id"])[1]["status"] == "completed"


def sql(path, text):
    with closing(sqlite3.connect(path)) as db:
        return db.execute(text).fetchall()


def sql_keys(site):
    from hashlib import sha256
    known = {sha256(k.encode()).digest(): k for k in ("ka", "ka2", "kb")}
    return [(known[bytes(d)], i) for d, i in sql(site.keys_path, "SELECT digest, key_id FROM client_keys")]


def the_storage_key_is_no_client_key():
    with Setup() as s:
        s.site.register(STORAGE_KEY, "a")
        assert s.get("/v1/files", STORAGE_KEY)[0] == 404


def the_poller_settles_after_the_key_ended():
    with Setup() as s:
        s.create(s.upload())
        s.finish()
        s.site.keys.set_blocked(dict(sql_keys(s.site))["ka"], True)
        assert s.side.poll() == {"ok": True} and s.side.poll() == {"ok": False}
        assert s.spent()[0][1] is not None


def the_budget_is_not_passed():
    for side in (Native, Python):
        with Setup(side, daily=9000) as s:
            one, two = s.upload(), s.upload()
            assert s.create(one)[0] == 200
            status, body = s.create(two)
            # Ours says that a running job has the money, see docs/differences.md.
            code = "budget_busy" if side is Native else "rate_limit_exceeded"
            assert (status, body["error"]["code"]) == (429, code), body
            assert s.spent() == [(HELD, None)] and len(s.provider.jobs) == 1
            assert s.create(two)[0] == 429, "the file is not used up"


def minutes_are_counted():
    with Setup() as s:
        s.side.close()
        settings = dict(s.site.settings(s.provider), rpm=3)
        s.site.settings = lambda provider: settings
        s.side = Native(s.site, s.provider)
        file = s.upload()
        assert s.get("/v1/files")[0] == 200 and s.create(file)[0] == 200
        status, headers, _ = s.side.http("GET", "/v1/files", "ka")
        assert (status, headers["retry-after"]) == (429, "7")


def a_repointed_alias_never_moves_a_job():
    with Setup() as s:
        file = s.upload()
        _, batch = s.create(file)
        s.finish()
        s.side.close()
        settings = s.site.settings(s.provider)
        routes = [dict(r, model="gpt-4o" if r["alias"] == "chat" else r["model"]) for r in settings["routes"]]
        s.site.settings = lambda provider: dict(settings, routes=routes)
        s.side = Native(s.site, s.provider)
        calls = len(s.provider.calls)
        assert s.get("/v1/batches/" + batch["id"])[0] == 404 and s.get("/v1/files/" + file)[0] == 404
        assert s.side.poll() == {"ok": True} and len(s.provider.calls) == calls
        assert s.spent()[0][1] is None


def an_older_database_is_upgraded_alike():
    """Files only, and jobs before the polling lease."""
    from forgebench_gateway.gateway_core.batch_store import BatchStore

    for version in ("files", "jobs"):
        schemas = []
        for side in (Native, Python):
            with Setup(Python) as s:
                file = s.upload()
                if version == "jobs":
                    s.create(file)
                    s.finish()
                s.side.close()
                with closing(sqlite3.connect(s.site.budget)) as db, db:
                    db.execute("DROP TABLE batch_result_claims")
                    db.execute("DROP INDEX batch_jobs_due")
                    if version == "jobs":
                        db.execute("ALTER TABLE batch_jobs DROP COLUMN poll_after")
                        db.execute("UPDATE batch_key SET jobs_version=1")
                    else:
                        db.execute("DROP TABLE batch_jobs")
                        db.execute("ALTER TABLE batch_key DROP COLUMN jobs_version")
                        db.execute("CREATE TABLE old AS SELECT ordinal,digest,owner,route,locator,state,envelope FROM batch_files")
                        db.execute("DROP TABLE batch_files")
                        db.execute("""CREATE TABLE batch_files (
                    ordinal INTEGER PRIMARY KEY AUTOINCREMENT, digest TEXT NOT NULL UNIQUE, owner TEXT NOT NULL,
                    route TEXT NOT NULL, locator TEXT NOT NULL UNIQUE,
                    state TEXT NOT NULL CHECK (state IN ('active', 'deleting', 'deleted')),
                    envelope BLOB, CHECK ((state='deleted') = (envelope IS NULL))
                )""")
                        db.execute("INSERT INTO batch_files SELECT * FROM old")
                        db.execute("DROP TABLE old")
                        db.execute("CREATE INDEX batch_files_visible ON batch_files(owner,ordinal) WHERE state='active'")
                s.side = side(s.site, s.provider)
                assert s.get("/v1/files/" + file)[0] == 200
                if version == "jobs":
                    assert s.side.poll() == {"ok": True}
                    assert s.get("/v1/batches")[1]["data"][0]["status"] == "completed"
                else:
                    assert s.create(file)[0] == 200
                schemas.append(s.site.schema())
        assert schemas[0] == schemas[1]
    assert BatchStore


def a_wrong_key_or_ledger_is_refused():
    with Setup() as s:
        s.upload()
        s.side.close()
        settings = s.site.settings(s.provider)
        for wrong in (dict(key=STORAGE_KEY[::-1][1:] + "="), dict(ledger_id="0" * 32), dict(key="short")):
            s.site.settings = lambda provider: dict(settings, **wrong)
            try:
                Native(s.site, s.provider)
            except (EOFError, BrokenPipeError):
                pass
            else:
                raise AssertionError("opened with " + str(wrong))
        s.site.settings = lambda provider: settings
        s.side = Native(s.site, s.provider)
        assert len(s.get("/v1/files")[1]["data"]) == 1


def a_changed_index_is_noticed():
    changes = [("batch_jobs", "owner"), ("batch_jobs", "route"), ("batch_jobs", "attempt"), ("batch_jobs", "revision"),
               ("batch_jobs", "file_digest"), ("batch_files", "kind"), ("batch_files", "locator")]
    for table, column in changes:
        with Setup() as s:
            file = s.upload()
            _, batch = s.create(file)
            value = {"revision": 9, "kind": "output"}.get(column, "0" * 64)
            s.site.sql(f"UPDATE {table} SET {column}=?", value)
            path = "/v1/files/" + file if table == "batch_files" else "/v1/batches/" + batch["id"]
            assert s.get(path)[0] == 404, (table, column)


def one_damaged_job_does_not_stop_the_others():
    with Setup() as s:
        for _ in range(3):
            s.create(s.upload())
            s.finish()
        s.site.sql("UPDATE batch_jobs SET envelope=x'00' WHERE ordinal=1")
        assert "error" in s.side.poll()
        assert [s.side.poll() for _ in range(3)] == [{"ok": True}, {"ok": True}, {"ok": False}]
        assert s.site.sql("SELECT count(*) FROM batch_jobs WHERE phase='done'") == [(2,)]


def results_that_prove_nothing_keep_the_hold():
    """A row in both files, too few rows, someone else's rows, or a second name for one file."""
    def both(job, files):
        rows = files[job["output_file_id"]]["data"].splitlines(keepends=True)
        failed = json.loads(rows[0])
        failed.update(response=None, error=dict(code="batch_expired"))
        error = files[job["error_file_id"]]
        change(error, line(failed) + b"".join(error["data"].splitlines(keepends=True)[1:]))

    def fewer(job, files):
        change(files[job["output_file_id"]], b"".join(files[job["output_file_id"]]["data"].splitlines(keepends=True)[1:]))

    def foreign(job, files):
        change(files[job["output_file_id"]], files[job["output_file_id"]]["data"].replace(b"fb_", b"fc_"))

    def twice(job, files):
        job["error_file_id"] = job["output_file_id"]

    def dearer(job, files):
        change(files[job["output_file_id"]], files[job["output_file_id"]]["data"].replace(b'"completion_tokens": ', b'"completion_tokens": 9'))

    def change(file, data):
        file.update(data=data, bytes=len(data))

    for spoil in (both, fewer, foreign, twice, dearer):
        with Setup() as s:
            _, batch = s.create(s.upload(data=rows(CHAT, 6)))
            s.finish(seed=2)
            job = s.provider.jobs["batch_R2"]
            assert job["request_counts"]["completed"] > 1 and job["request_counts"]["failed"], job
            good = {k: dict(v) for k, v in s.provider.files.items()}, dict(job)
            spoil(job, s.provider.files)
            for _ in range(2):
                assert s.get("/v1/batches/" + batch["id"])[0] == 502, spoil.__name__
            assert s.spent()[0][1] is None
            shown = s.get("/v1/batches")[1]["data"][0]
            assert shown["output_file_id"] is None and "completed_at" not in shown and shown["status"] != "completed"
            s.provider.files.update(good[0])
            job.update(good[1])
            if spoil is not twice:
                assert shown["status"] == "finalizing"
            assert s.get("/v1/batches/" + batch["id"])[1]["status"] == "completed", "the same job can still settle"


def a_result_that_changed_after_settlement_is_withheld():
    with Setup() as s:
        _, batch = s.create(s.upload())
        s.finish()
        output = s.get("/v1/batches/" + batch["id"])[1]["output_file_id"]
        file = s.provider.files[s.provider.jobs["batch_R2"]["output_file_id"]]
        assert s.get(f"/v1/files/{output}/content")[0] == 200
        file["data"] = file["data"].replace(b"private", b"private"[::-1])
        assert s.get(f"/v1/files/{output}/content")[0] == 502


def limits_of_a_full_batch():
    """4 MiB and 1,000 lines in, and as large a result as fits. The memory must stay bounded."""
    with Setup(max_bytes=4 << 20, max_lines=1000, daily=2_000_000_000) as s:
        body = dict(model="vec2", input="hi")
        data = b"".join(line(dict(custom_id=f"row-{n}", method="POST", url=EMBED, body=body)) for n in range(1000))
        file = s.upload(data=data)
        base = memory(s.side.process.pid)
        assert s.create(file, endpoint=EMBED)[0] == 200
        original = s.provider.success

        def success(row, rng, tokens):
            made = original(row, rng, tokens)
            made["response"]["body"]["data"][0]["embedding"] = [rng.random() for _ in range(2400)]
            return made

        s.provider.success = success
        job = list(s.provider.jobs)[0]
        s.provider.jobs[job]["request_counts"]["total"] = 1000
        rng = random.Random(1)
        rng.random = lambda real=rng.random: 0.5 + real() / 2  # Every row succeeds.
        s.provider.advance(job, rng, "completed")
        size = len(s.provider.files[s.provider.jobs[job]["output_file_id"]]["data"])
        start = time.time()
        assert s.side.poll() == {"ok": True}
        took, settled = time.time() - start, memory(s.side.process.pid)
        [batch] = s.get("/v1/batches")[1]["data"]
        assert batch["status"] == "completed" and batch["request_counts"]["completed"] == 1000, batch
        start = time.time()
        for _ in range(3):
            status, content = s.get(f"/v1/files/{batch['output_file_id']}/content")
            assert status == 200 and content.count(b"\n") == 1000
        peak = memory(s.side.process.pid)
        print(f"    result {size >> 20} MiB, settled in {took:.1f} s, download {(time.time() - start) / 3:.1f} s, "
              f"peak memory {base} -> {settled} -> {peak} MiB")
        # The driver itself holds each reply twice more, as Base64 and as a line.
        assert settled < base + 2 * (size >> 20) + 40 and size > 40 << 20


def memory(pid):
    with open(f"/proc/{pid}/status") as status:
        return next(int(text.split()[1]) >> 10 for text in status if text.startswith("VmHWM"))


CASES = [case for case in list(globals().values()) if callable(case) and getattr(case, "__module__", "") == "__main__"
         and case.__name__ not in ("Setup", "create_with_fault", "sql", "sql_keys", "memory")]

if __name__ == "__main__":
    wanted = sys.argv[1:]
    done = 0
    for case in CASES:
        if not wanted or case.__name__ in wanted:
            print(case.__name__.replace("_", " "), flush=True)
            case()
            done += 1
    print("cases", done, "of", len(CASES))
    assert DAILY and CLIENTS
