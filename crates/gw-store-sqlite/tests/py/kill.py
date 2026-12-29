"""Kill the native process at every file operation, then recover with either language.

usage: kill.py ledger|keys DELETE|WAL|PERSIST|TRUNCATE [torn]
FROM=1 TO=80 runs only those kill points, so that a long run fits in several commands.
DELETE starts without a file. The other modes start with one that readers have open.
"""

import json
import os
import subprocess
import sys
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory

from common import Python, Rust, sql

SHIM = f"/tmp/kill-{os.getpid()}.so"
CAPS = [{"scope": "client:a", "daily": "1000", "monthly": "5000"}, {"scope": "team:t", "daily": None, "monthly": "9000"}]
A, B, C, D = ("%032x" % n for n in range(1, 5))
LEDGER = [
    ("prepare", {}),
    ("reserve", {"attempt": A, "estimate": "10"}),
    ("reserve", {"attempt": B, "estimate": "20"}),
    ("settle", {"attempt": A, "estimate": "10", "actual": "7"}),
    ("note", {"attempt": B, "estimate": "20", "provider": "openai", "id": "req_" + "a" * 32}),
    ("reserve_operation", {"attempt": C, "estimate": "30", "works": True}),
    ("settle_operation", {"attempt": C, "estimate": "30", "actual": "31", "works": True}),
    ("reserve", {"attempt": D, "estimate": "40"}),
    ("settle", {"attempt": D, "estimate": "40", "actual": "0"}),
]
KEYS = [
    ("keys_open", {"create": True}),
    ("register", {"key": "one", "client": "a", "models": ["m"]}),
    ("register", {"key": "two", "client": "b", "models": ["m"]}),
    ("block_key", {"key": "one", "blocked": True}),
    ("block_key", {"key": "one", "blocked": False}),
    ("rotate", {"key": "one", "new": "three"}),
    ("revoke", {"key": "two"}),
]


def run(steps, path, kill_at, torn):
    """The answers received before the process died, and whether it survived."""
    env = {"LD_PRELOAD": SHIM, "KILL_AT": str(kill_at)} | ({"KILL_TORN": "1"} if torn else {})
    victim = Rust(env)
    answers = []
    try:
        for command, fields in steps:
            answers.append(victim.do(command, path, caps=CAPS, **fields))
            assert not (isinstance(answers[-1], dict) and "error" in answers[-1]), (command, answers)
    except (EOFError, BrokenPipeError):
        return answers, False
    finally:
        try:
            victim.close()
        except BrokenPipeError:
            pass
    return answers, True


def ledger_states(steps):
    """Attempt to (estimate, actual) after these steps."""
    state = {}
    for command, fields in steps:
        if command.startswith("reserve"):
            state[fields["attempt"]] = fields["estimate"], None
        elif command.startswith("settle"):
            state[fields["attempt"]] = fields["estimate"], fields["actual"]
    return state


def check_ledger(path, answers, helper, seen):
    hot = Path(f"{path}-journal").exists() or Path(f"{path}-wal").exists()
    # A read-only command can't roll back a journal. Both languages must say the same.
    looks = [side.do("pending", path, cursor="") for side in helper.values()] if path.exists() else [0, 0]
    assert looks[0] == looks[1], looks
    seen["journal left"] = seen.get("journal left", 0) + hot
    seen["read-only refused"] = seen.get("read-only refused", 0) + (looks[0] == {"error": "unavailable"})
    recover = helper["python" if seen["kills"] % 2 else "rust"]
    ledger_id = recover.do("prepare", path)
    assert isinstance(ledger_id, str), ledger_id
    if answers:
        assert ledger_id == answers[0]
    found = {}
    for attempt, scope, estimate, actual in sql(path, "SELECT attempt, scope, estimate, actual FROM budget_attempts"):
        found.setdefault(attempt, []).append((estimate, actual))
    assert all(len(rows) == 3 and len(set(rows)) == 1 for rows in found.values()), found
    found = {attempt: rows[0] for attempt, rows in found.items()}
    acked, maybe = ledger_states(LEDGER[:len(answers)]), ledger_states(LEDGER[:len(answers) + 1])
    assert found in (acked, maybe), (found, acked, maybe)
    seen["last step kept"] = seen.get("last step kept", 0) + (acked != maybe and found == maybe)
    if C in found:
        steps = [s for (s,) in sql(path, "SELECT step FROM test_operations ORDER BY rowid")]
        assert steps == ["create", "finish"][:1 + (found[C][1] is not None)], (steps, found)
    # Reconcile what is pending. The operation's hold belongs to its owner.
    page = recover.do("pending", path, cursor="")
    open_holds = {a for a, (_, actual) in found.items() if actual is None}
    assert {r["attempt"] for r in page["records"]} == open_holds - {C} and page["conflicts"] == 0, (page, found)
    for record in page["records"]:
        done = recover.do("apply", path, **record, actual="3", evidence="exact_spend")
        assert done == {"status": "settled", "scopes": 3, "pending": 0}, done
        found[record["attempt"]] = record["estimate"], "3"
        seen["reconciled"] = seen.get("reconciled", 0) + 1
    if C in open_holds:
        refused = recover.do("apply", path, attempt=C, estimate="30", actual="3", evidence="exact_spend")
        assert refused == {"error": "conflict"}
        done = recover.do("settle_operation", path, caps=CAPS, attempt=C, estimate="30", actual="0", works=True)
        assert done is True, done
        found[C] = "30", "0"
        seen["operations closed"] = seen.get("operations closed", 0) + 1
    used = sum(int(actual) for _, actual in found.values())
    for cap, balance in sql(path, "SELECT cap, balance FROM budget_scopes"):
        assert int(cap) - used == int(balance), (cap, balance, used)
    assert recover.do("reserve", path, caps=CAPS, attempt="f" * 32, estimate="1") is True
    assert sql(path, "PRAGMA integrity_check") == [("ok",)]


def check_keys(path, answers, helper, seen):
    def model(steps):
        live = {}
        for command, fields in steps:
            if command == "register":
                live[fields["key"]] = True
            elif command == "block_key":
                live[fields["key"]] = not fields["blocked"]
            elif command == "rotate":
                live[fields["new"]] = live.pop(fields["key"])
            elif command == "revoke":
                del live[fields["key"]]
        return {key for key, works in live.items() if works}

    def look(side):
        found = set()
        for key in ("one", "two", "three"):
            answer = side.do("lookup", path, digest=sha256(key.encode()).hexdigest())
            if answer and "error" in answer:
                return "unavailable"
            if answer:
                found.add(key)
        return found

    if str(path) in helper["python"].keys:
        # Readers that were running before the crash.
        looks = [look(side) for side in helper.values()]
        assert looks[0] == looks[1], looks
        seen["lookups refused"] = seen.get("lookups refused", 0) + (looks[0] == "unavailable")
    recover = helper["python" if seen["kills"] % 2 else "rust"]
    assert recover.do("keys_open", path, create=True) is True
    for side in helper.values():
        assert side.do("keys_open", path, create=False) is True
        assert look(side) in (model(KEYS[:len(answers)]), model(KEYS[:len(answers) + 1])), (look(side), len(answers))
    if len(answers) >= 6:
        assert recover.do("register", path, key="one", client="a", models=[]) == {"error": "invalid"}


def main():
    what, mode, torn = sys.argv[1], sys.argv[2], "torn" in sys.argv
    source = Path(__file__).with_name("kill.c")
    subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-o", SHIM, source, "-ldl"], check=True)
    steps, check = (LEDGER, check_ledger) if what == "ledger" else (KEYS, check_keys)
    first, last = int(os.environ.get("FROM", "1")), int(os.environ.get("TO", "100000"))
    seen, kill_at, survived = {"kills": first - 1, "steps": {}}, first - 1, False
    helper = {"python": Python(), "rust": Rust()}
    while not survived and kill_at < last:
        kill_at += 1
        with TemporaryDirectory() as root:
            path = Path(root) / "state.db"
            if mode != "DELETE":  # Start from an existing file in this mode.
                assert helper["rust"].do(steps[0][0], path, create=True)
                assert sql(path, f"PRAGMA journal_mode={mode}")[0][0] == mode.lower()
            if what == "keys" and mode != "DELETE":
                assert helper["python"].do("keys_open", path, create=False) is True
            answers, survived = run(steps, path, kill_at, torn)
            if not survived:
                seen["kills"] += 1
                name = steps[len(answers)][0]
                seen["steps"][name] = seen["steps"].get(name, 0) + 1
            check(path, answers, helper, seen)
        if kill_at % 40 == 0:
            for side in helper.values():
                side.close()
            helper = {"python": Python(), "rust": Rust()}
    if first == 1 and survived:
        assert seen["kills"] > 60, seen
    print("range", first, kill_at, "survived" if survived else "more", what, mode, "torn" if torn else "clean", json.dumps(seen))


main()
