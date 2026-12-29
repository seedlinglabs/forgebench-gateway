"""Kill the native process at every file operation of a session, then recover and reconcile.

usage: kill.py FROM TO [torn]      kill points; the run ends early when the session survives
Even kill points are recovered by Python, odd ones by the native gateway and its command line.
"""

import json
import os
import subprocess
import sys
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

from cryptography.fernet import Fernet
from forgebench_gateway.gateway_core import reconcile_stored

from common import LEDGER_KEY, Python, Rust, config, copy, dump, rows_of, template

SHIM = f"/tmp/kill-{os.getpid()}.so"
SOURCE = str(pathlib.Path(__file__).parents[3] / "gw-store-sqlite/tests/py/kill.c")
CLI = os.environ.get("CLI", "/target/debug/forgebench-gateway")
KEY = "client-key-one"


def answer(n, status="completed"):
    return json.dumps({
        "id": f"resp_up_{n}", "object": "response", "created_at": 1, "status": status, "model": "gpt-4.1-mini",
        "store": True, "output": [{"type": "message", "id": f"msg_{n}", "status": status, "role": "assistant",
                                   "content": [{"type": "output_text", "text": f"answer {n}", "annotations": []}]}],
        "usage": {"input_tokens": 10, "input_tokens_details": {"cached_tokens": 4}, "output_tokens": 5,
                  "output_tokens_details": {"reasoning_tokens": 0}, "total_tokens": 15}})


def create(n, parent=None, status=200, state="completed"):
    body = {"model": "mini", "input": f"question {n}", "store": True, "max_output_tokens": 50}
    if parent:
        body["previous_response_id"] = parent
    return {"method": "POST", "body": json.dumps(body), "headers": [], "query": None, "bearer": KEY,
            "reply": {"status": status, "headers": [["x-request-id", "req_" + f"{n:032x}"]], "body": answer(n, state)}}


def use(method, handle, n):
    body = answer(n) if method == "GET" else json.dumps({"id": f"resp_up_{n}", "object": "response.deleted", "deleted": True})
    return {"method": method, "body": "", "headers": [], "query": None, "bearer": KEY, "handle": handle,
            "reply": {"status": 200, "headers": [], "body": body}}


def session(victim, settings, log):
    """What the client was told before the process died, and whether it lived."""
    told = {}
    try:
        assert victim.do(do="open", log=str(log), **settings) is True

        def ask(name, call, status):
            told[name] = None       # Asked. Nobody knows the end yet.
            reply = victim.do(do="call", **call)
            assert reply["status"] == status, (name, reply)
            told[name] = reply
            return json.loads(reply["body"]).get("id")

        first = ask("create 1", create(1), 200)
        ask("read 1", use("GET", first, 1), 200)
        ask("create 2", create(2, parent=first), 200)
        ask("create 3", create(3, status=500), 502)               # Cost unknown.
        ask("create 4", create(4, state="incomplete"), 502)       # Paid, nothing to show.
        ask("delete 1", use("DELETE", first, 1), 200)
        ask("create 5", create(5), 200)
        return told, True
    except (EOFError, BrokenPipeError):
        return told, False
    finally:
        victim.process.kill()
        victim.process.wait()


def reconcile(tool, action, **data):
    if tool == "python":
        return reconcile_stored._reconcile(action, data)
    done = subprocess.run([CLI, "ledger", "stored", action], input=json.dumps(data), capture_output=True, text=True)
    if done.returncode:
        raise ValueError(done.stderr)
    return json.loads(done.stdout)


def check(settings, log, told, engine, tool, seen):
    path = settings["path"]
    assert engine.do(do="open", **settings) is True         # Also rolls an unfinished write back.
    sends = [json.loads(line) for line in log.read_text().splitlines() if line.endswith("]")] if log.exists() else []
    paid = [json.loads(line[3])["input"] for line in sends if line[0] == "POST"]
    questions = [q if isinstance(q, str) else q[-1]["content"] for q in paid]
    # No question was ever sent twice.
    assert len(set(questions)) == len(questions), questions
    names = [name for name in told if name.startswith("create")]
    holds = rows_of(path, "SELECT attempt, actual FROM budget_attempts JOIN budget_groups USING (attempt) "
                       "WHERE scope LIKE '%day%' ORDER BY budget_groups.rowid")
    objects = {a: state for a, state in rows_of(path, "SELECT attempt, state FROM response_objects")}
    # Holds appear in the order of the questions, and every send has one.
    assert len(names) - 1 <= len(holds) <= len(names), (names, holds)
    assert set(questions) <= {f"question {n[-1]}" for n in names[:len(holds)]}, (questions, holds)
    for name, (attempt, actual) in zip(names, holds):
        sent, state = f"question {name[-1]}" in questions, objects.get(attempt)
        if actual is None:
            # Every open hold has a record, and only a claimed one can have been sent.
            assert state == "dispatched" or (state == "pending" and not sent), (name, state, sent)
        else:
            assert sent and actual == str(6 * 3 + 4 * 1 + 5 * 11), (name, actual)
            assert state in (None, "active"), (name, state)
        seen[f"{'sent' if sent else 'not sent'}, {'open' if actual is None else 'charged'}, row {state}"] += 1
    # What the client was told is true.
    for name in ("create 1", "create 2", "create 5"):
        reply = told.get(name)
        if reply:
            gone = name == "create 1" and "delete 1" in told
            if gone and told["delete 1"] is None:
                continue
            handle = json.loads(reply["body"])["id"]
            found = engine.do(do="call", **use("GET", handle, int(name[-1])))
            assert found["status"] == (404 if gone else 200), (name, found)
            if not gone:
                assert json.loads(found["body"])["output"] == json.loads(reply["body"])["output"]
    # Reconcile what is open.
    common = {"path": path, "ledger_id": settings["ledger_id"]}
    page = reconcile(tool, "inspect", **common)
    opened = [attempt for attempt, actual in holds if actual is None]
    assert sorted(item["attempt"] for item in page["unresolved"]) == sorted(opened) and not page["has_more"], page
    for item in page["unresolved"]:
        cost = 7 if item["stage"] == "dispatched" else 0
        apply = dict(**common, **item, actual=cost, reference="invoice",
                     evidence="exact_spend" if cost else "confirmed_non_spend")
        assert reconcile(tool, "apply", **apply)["status"] == "settled"
        try:
            reconcile(tool, "apply", **apply)
        except Exception:  # noqa: BLE001 - Any refusal will do.
            seen["reconciled once"] += 1
        else:
            raise AssertionError("settled twice")
    for scope, cap, balance in rows_of(path, "SELECT scope, cap, balance FROM budget_scopes"):
        spent = sum(int(a) for (a,) in rows_of(path, f"SELECT actual FROM budget_attempts WHERE scope='{scope}'"))
        assert int(cap) - spent == int(balance)
    assert engine.do(do="call", **create(9))["status"] == 200
    dump(path, Fernet(LEDGER_KEY))


def main(first, last, torn=False):
    subprocess.run(["gcc", "-shared", "-fPIC", "-o", SHIM, SOURCE, "-ldl"], check=True)
    seen = Counter()
    python = Python()
    with TemporaryDirectory(dir="/dev/shm") as folder:
        folder = Path(folder)
        ledger_id, _ = template(folder / "template")
        for at in range(first, last + 1):
            copy(folder / "template", folder / "run")
            settings, log = config(folder / "run", ledger_id), folder / "sends"
            log.unlink(missing_ok=True)
            victim = Rust({"LD_PRELOAD": SHIM, "KILL_AT": str(at)} | ({"KILL_TORN": "1"} if torn else {}))
            told, lived = session(victim, settings, log)
            engine = python if at % 2 == 0 else Rust()
            try:
                check(settings, log, told, engine, "python" if at % 2 == 0 else "native", seen)
            except AssertionError as error:
                raise AssertionError(f"kill point {at}", told, *error.args) from None
            if engine is not python:
                engine.close()
            seen["kill points"] += 1
            if lived:
                seen["survived at"] = at
                break
    print(json.dumps(dict(sorted(seen.items()))))


if __name__ == "__main__":
    main(int(sys.argv[1]), int(sys.argv[2]), sys.argv[3:] == ["torn"])
