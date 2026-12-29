"""The same random commands to both languages on twin files. Answers and rows must match.

usage: differential.py SEED ROUNDS
"""

import json
import os
import random
import shutil
import sqlite3
import sys
from datetime import datetime, timezone
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from time import time

from common import Python, Rust, dump, scopes, sql
from forgebench_gateway.gateway_core.budget import Hold
from forgebench_gateway.gateway_core.sqlite_budget import SQLiteBudgetGroup

counts = {}


def both(sides, paths, command, **fields):
    answers = [side.do(command, path, **fields) for side, path in zip(sides, paths)]
    counts[command] = counts.get(command, 0) + 1
    error = answers[0].get("error") if isinstance(answers[0], dict) else None
    counts[error or "ok"] = counts.get(error or "ok", 0) + 1
    return answers


def same(sides, paths, command, **fields):
    a, b = both(sides, paths, command, **fields)
    assert a == b, (command, fields, sides[0].name, a, sides[1].name, b)
    return a


BIG = 10**30


def ledger(rng, sides, root):
    paths = [root / f"{side.name}.db" for side in sides]
    how = rng.choice(["new", "provision", "legacy", "legacy-group", "wal"])
    if how == "provision":
        both(sides, paths, "provision")
        assert same(sides, paths, "provision") == {"error": "unavailable"}
    if how.startswith("legacy"):
        for path in paths:
            fd = os.open(path, os.O_CREAT | os.O_WRONLY, 0o600)
            os.close(fd)
            sql(path, "CREATE TABLE budget_scopes (scope TEXT PRIMARY KEY, cap TEXT NOT NULL, balance TEXT NOT NULL)",
                "CREATE TABLE budget_attempts (scope TEXT NOT NULL, attempt TEXT NOT NULL, "
                "estimate TEXT NOT NULL, actual TEXT, PRIMARY KEY (scope, attempt))",
                ("INSERT INTO budget_scopes VALUES ('old', '100', '90')",),
                ("INSERT INTO budget_attempts VALUES ('old', 'first', '10', NULL)",))
            if how == "legacy-group":
                sql(path, "CREATE TABLE budget_groups (attempt TEXT NOT NULL PRIMARY KEY, "
                    "estimate TEXT NOT NULL, scopes TEXT NOT NULL)")
        old = {"scope": "old", "cap": "100"}
        same(sides, paths, "inspect_scope", **old)
        same(sides, paths, "inspect_scope_attempt", **old, attempt="first", estimate="10")
        if rng.random() < 0.5:
            same(sides, paths, "apply_scope", **old, attempt="first", estimate="10", actual="7", evidence="exact_spend")
    ids = both(sides, paths, "prepare")
    for path, ledger_id in zip(paths, ids):
        assert Path(f"{path}.ledger-id").read_text() == ledger_id == sql(path, "SELECT id FROM budget_ledger")[0][0]
        assert [p.name for p in root.iterdir() if p.name.startswith("tmp")] == []
    if how == "wal":
        for path in paths:
            sql(path, "PRAGMA journal_mode=WAL")
    if how.startswith("legacy"):
        for actual in ("7", "8"):
            same(sides, paths, "apply_scope", scope="old", cap="100", attempt="first", estimate="10",
                 actual=actual, evidence="exact_spend")

    clients = ["a", "b\u00e9\U0001f600", 'q"\\\n', "c:d"]
    attempts = [f"{rng.getrandbits(128):032x}" for _ in range(12)]
    caps = {c: (rng.choice(["0", "50", "1000", str(BIG)]), rng.choice([None, "80", str(BIG)])) for c in clients}

    def fields(changed=False):
        client = rng.choice(clients)
        daily, monthly = caps[client]
        if changed and rng.random() < 0.05:
            daily = "51"
        wanted = [{"scope": "client:" + client, "daily": daily, "monthly": monthly}]
        if rng.random() < 0.5:
            wanted.append({"scope": "team:" + rng.choice("xy"), "daily": None, "monthly": "500"})
        return {"attempt": rng.choice(attempts), "caps": wanted,
                "estimate": rng.choice(["0", "1", "7", "40", "40", "40", str(BIG // 3)])}

    today = datetime.fromtimestamp(time(), timezone.utc).date().isoformat()
    remembered = {}
    for _ in range(rng.randrange(20, 90)):
        v = fields(changed=True)
        if v["attempt"] in remembered and rng.random() < 0.8:
            v = remembered[v["attempt"]]
        action = rng.choice(["reserve"] * 4 + ["settle"] * 4 + ["note", "balances", "pending", "inspect", "apply",
                            "reserve_operation", "settle_operation", "scope", "damage", "mode"])
        actual = rng.choice(["0", "3", v["estimate"], str(BIG)])
        if action in ("reserve", "reserve_operation"):
            extra = {"works": rng.random() < 0.8} if action == "reserve_operation" else {}
            if same(sides, paths, action, **v, **extra) is True:
                remembered[v["attempt"]] = v
        elif action == "settle":
            same(sides, paths, action, **v, actual=actual)
        elif action == "settle_operation":
            same(sides, paths, action, **v, actual=actual, works=rng.random() < 0.8)
        elif action == "note":
            provider, request = rng.choice([
                ("openai", f"req_{rng.getrandbits(8):032x}"), ("anthropic", "req_01" + "A" * 22), ("openai", "bad")])
            same(sides, paths, action, **v, provider=provider, id=request)
        elif action == "balances":
            same(sides, paths, action, **v)
        elif action == "pending":
            same(sides, paths, action, cursor=rng.choice(["", "", "8" * 32, "zz"]))
        elif action == "inspect":
            same(sides, paths, action, attempt=v["attempt"], estimate=v["estimate"])
        elif action == "apply":
            evidence = "confirmed_non_spend" if (actual == "0") != (rng.random() < 0.1) else "exact_spend"
            same(sides, paths, action, attempt=v["attempt"], estimate=v["estimate"], actual=actual, evidence=evidence)
        elif action == "scope":
            name = scopes(paths[0], v["caps"])[0][1]
            old = {"scope": name.scope, "cap": str(name.limit)}
            same(sides, paths, "inspect_scope", **old)
            same(sides, paths, "inspect_scope_attempt", **old, attempt=v["attempt"], estimate=v["estimate"])
            same(sides, paths, "apply_scope", **old, attempt=v["attempt"], estimate=v["estimate"], actual="1",
                 evidence="exact_spend")
        elif action == "mode" and rng.random() < 0.3:
            mode = rng.choice(["DELETE", "WAL", "TRUNCATE", "PERSIST"])
            for path in paths:
                # Refused as "locked" while another connection keeps a WAL open.
                try:
                    sql(path, f"PRAGMA journal_mode={mode}")
                except sqlite3.OperationalError:
                    counts["mode kept"] = counts.get("mode kept", 0) + 1
        elif action == "damage" and rng.random() < 0.15:
            a = v["attempt"]
            statement = rng.choice([
                ("DELETE FROM budget_groups WHERE attempt = ?", (a,)),
                ("UPDATE budget_attempts SET kind = NULL WHERE attempt = ?", (a,)),
                ("UPDATE budget_attempts SET kind = 'single' WHERE attempt = ?", (a,)),
                ("UPDATE budget_attempts SET kind = 'operation' WHERE attempt = ?", (a,)),
                ("UPDATE budget_attempts SET estimate = ' 4_0' WHERE attempt = ?", (a,)),
                ("UPDATE budget_attempts SET actual = '05' WHERE attempt = ?", (a,)),
                ("UPDATE budget_attempts SET estimate = 'x' WHERE attempt = ?", (a,)),
                ("UPDATE budget_groups SET estimate = '41' WHERE attempt = ?", (a,)),
                ("DELETE FROM budget_attempts WHERE attempt = ? AND scope LIKE '%month%'", (a,)),
                ("DELETE FROM budget_scopes WHERE rowid = 1", ()),
                ("UPDATE budget_scopes SET balance = '0' || balance WHERE rowid = 2", ()),
                ("UPDATE budget_scopes SET balance = '9' || balance WHERE rowid = 1", ()),
                ("UPDATE budget_scopes SET cap = CAST('1' AS BLOB) WHERE rowid = 1", ()),
            ])
            for path in paths:
                sql(path, statement)
    # A hold without its group blocks the call, and new scopes must not stay behind.
    old = {"scope": "team:old", "daily": None, "monthly": "500"}
    v = {"attempt": f"{rng.getrandbits(128):032x}", "estimate": "3", "caps": [old]}
    assert same(sides, paths, "reserve", **v) is True
    for path in paths:
        sql(path, ("DELETE FROM budget_groups WHERE attempt = ?", (v["attempt"],)))
    assert same(sides, paths, "reserve", **{**v, "caps": [old, {**old, "scope": "team:new"}]}) is False
    if datetime.fromtimestamp(time(), timezone.utc).date().isoformat() == today:
        first, second = map(dump, paths)
        assert first == second, [(k, first[1][k], second[1].get(k)) for k in first[1] if first[1][k] != second[1].get(k)] or (first[0], second[0])

    # Identity, pins and missing files under a running store, then at its next start.
    case = rng.choice(["pin", "bad-pin", "no-marker", "no-db", "mode", "marker-mode", "marker-text", "id", "swap", "empty", "link"])
    for path in paths:
        marker = Path(f"{path}.ledger-id")
        if case == "no-marker":
            marker.unlink()
        elif case == "no-db":
            path.unlink()
        elif case == "mode":
            path.chmod(0o640)
        elif case == "marker-mode":
            marker.chmod(0o604)
        elif case == "marker-text":
            marker.write_text("G" * 32)
        elif case == "id":
            sql(path, ("UPDATE budget_ledger SET id = ?", ("0" * 32,)))
        elif case == "swap":
            path.with_suffix(".new").touch(0o600)
            path.with_suffix(".new").replace(path)
        elif case == "empty":
            shutil.copyfile("/dev/null", path)
        elif case == "link":
            path.rename(path.with_suffix(".moved"))
            path.symlink_to(path.with_suffix(".moved"))
    v = fields()
    if not isinstance(same(sides, paths, "reserve", **{**v, "attempt": f"{rng.getrandbits(128):032x}"}), dict):
        counts["reserve after " + case] = counts.get("reserve after " + case, 0) + 1
    same(sides, paths, "balances", **v)
    same(sides, paths, "pending", cursor="")
    pins = ids if case != "bad-pin" else ["1" * 32] * 2
    pinned = rng.random() < 0.5 or case in ("pin", "bad-pin")
    again = [side.do("prepare", path, **({"pin": pin} if pinned else {})) for side, path, pin in zip(sides, paths, pins)]
    refused = isinstance(again[0], dict)
    assert refused == isinstance(again[1], dict), (case, pinned, again)
    assert refused or again == ids, (case, pinned, again)
    name = f"{case}{' pinned' if pinned else ''}: {'refused' if refused else 'opened'}"
    counts[name] = counts.get(name, 0) + 1


def earlier(rng, sides, root):
    """Python admits a call, days pass, and Rust settles it in the periods it began in."""
    python, rust = sides
    path = root / "earlier.db"
    ledger_id = python.do("prepare", path)
    assert rust.do("prepare", path) == ledger_id
    v = {"attempt": f"{rng.getrandbits(128):032x}", "estimate": "10", "caps": [
        {"scope": "client:a", "daily": "50", "monthly": rng.choice([None, "90"])},
        {"scope": "team:t", "daily": None, "monthly": "70"}]}
    began = time() - 86400 * rng.randrange(1, 400)
    chosen = [s for _, s in scopes(path, v["caps"], began)]
    group = SQLiteBudgetGroup(chosen, ledger_id=ledger_id)
    assert python.loop.run_until_complete(group.reserve(Hold(v["attempt"], 10)))
    rust.do("note", path, **v, provider="openai", id="req_" + "b" * 32)
    seen = same(sides, [path] * 2, "inspect", attempt=v["attempt"], estimate="10")
    assert seen["provider_request_id"] == "req_" + "b" * 32
    changed = [{**v["caps"][0], "daily": "51"}, v["caps"][1]]
    assert rust.do("settle", path, **{**v, "caps": changed}, actual="4") == {"error": "unavailable"}
    assert rust.do("settle", path, **{**v, "caps": v["caps"][:1]}, actual="4") == {"error": "conflict"}
    assert rust.do("settle", path, **v, actual="4") is None
    assert all(s.remaining == s.limit - 4 and s.held == 0 for s in python.loop.run_until_complete(group.snapshots()))
    assert len(sql(path, "SELECT * FROM budget_scopes")) == len(chosen)
    counts["earlier"] = counts.get("earlier", 0) + 1


def registry(rng, sides, root):
    paths = [root / f"{side.name}-keys.db" for side in sides]
    assert same(sides, paths, "keys_open", create=False)["error"] == "unavailable"
    assert same(sides, paths, "keys_open", create=True) is True
    mode = rng.choice(["DELETE", "WAL", "TRUNCATE", "PERSIST"])
    for path in paths:
        sql(path, f"PRAGMA journal_mode={mode}")
    names = [f"key-{n}" for n in range(8)] + ["", "sp ace", "\u00e9"]
    ids = ["unknown"]

    def grants():
        return {
            "client": rng.choice(["a", "b", "\u00e9\U0001f600", " ", "\x1c"] if rng.random() < 0.2 else ["a", "b"]),
            "models": rng.choice([[], ["chat"], ["z", "a", "\u00e9\n\"", "\uffff", "\U0001f600"], [""]]),
            "operations": rng.choice([None, [], ["/v1/chat/completions", "/v1/models"], ["/"], ["v1"]]),
            "expires": rng.choice([None, 1, int(time()) + 1000, -5]),
        }

    for _ in range(rng.randrange(20, 60)):
        action = rng.choice(["register"] * 3 + ["update", "rotate", "rotate_id", "revoke", "revoke_id", "block", "block",
                             "block_key", "describe", "keys", "lookup", "damage"])
        key, key_id = rng.choice(names), rng.choice(ids)
        if action == "register":
            made = both(sides, paths, action, key=key, **grants())
            if isinstance(made[0], str) and isinstance(made[1], str):
                key_id = f"{rng.getrandbits(128):032x}"
                for path, old in zip(paths, made):
                    sql(path, ("UPDATE client_keys SET key_id = ? WHERE key_id = ?", (key_id, old)))
                ids.append(key_id)
            else:
                assert made[0] == made[1], (key, made)
        elif action == "update":
            same(sides, paths, action, key_id=key_id, **grants())
        elif action in ("rotate", "rotate_id"):
            same(sides, paths, action, key=key, key_id=key_id, new=rng.choice(names))
        elif action in ("block", "block_key"):
            same(sides, paths, action, key=key, key_id=key_id, blocked=rng.random() < 0.6)
        elif action == "damage":
            if rng.random() < 0.3:
                statement = rng.choice([
                    "UPDATE client_keys SET models = '[1]' WHERE key_id = ?",
                    "UPDATE client_keys SET models = '[\"ok\", ' WHERE key_id = ?",
                    "UPDATE client_keys SET operations = '{}' WHERE key_id = ?",
                    "UPDATE client_keys SET expires = 'soon' WHERE key_id = ?",
                    "UPDATE client_keys SET expires = 1.5 WHERE key_id = ?",
                    "UPDATE client_keys SET models = ' [ \"a\\u00e9\" , \"b\"]\n' WHERE key_id = ?"])
                for path in paths:
                    sql(path, (statement, (key_id,)))
        elif action != "lookup":
            same(sides, paths, action, key=key, key_id=key_id)
        for name in rng.sample(names, 3):
            digest = sha256(name.encode()).hexdigest()
            same(sides, paths, "lookup", digest=digest)
            same(sides, paths, "lookup_active", digest=digest)
    first, second = map(dump, paths)
    assert first == second, (first, second)

    # The file under a running process: permissions, removal, replacement, restore in place.
    digests = [sha256(name.encode()).hexdigest() for name in names]
    look = lambda: [same(sides, paths, "lookup", digest=d) for d in digests]
    refused = [{"error": "unavailable"}] * len(names)
    if mode == "WAL":
        return
    before = look()
    for path in paths:
        shutil.copyfile(path, path.with_suffix(".backup"))
        path.with_suffix(".backup").chmod(0o600)
        path.chmod(0o644)
    assert look() == refused
    for path in paths:
        path.chmod(0o600)
    assert look() == before
    for path in paths:
        path.rename(path.with_suffix(".away"))
    assert look() == refused
    for path in paths:
        path.symlink_to(path.with_suffix(".away"))
    assert look() == refused
    for path in paths:
        path.unlink()
        path.with_suffix(".away").rename(path)
        sql(path, "UPDATE client_keys SET blocked = 1 - blocked")
    changed = look()
    for path in paths:  # Same inode. The next commit repeats a change counter seen before.
        shutil.copyfile(path.with_suffix(".backup"), path)
        sql(path, "INSERT INTO retired_keys VALUES (randomblob(32))")
    assert look() == before
    for path in paths:
        sql(path, "UPDATE client_keys SET blocked = 1")
    assert not any(a and "error" not in a for a in look())
    for path in paths:
        path.with_suffix(".backup").replace(path)
    assert look() == before
    counts["file cases"] = counts.get("file cases", 0) + 7
    counts["restores that mattered"] = counts.get("restores that mattered", 0) + (changed != before)
    root.chmod(0o755)
    assert same(sides, paths, "keys_open", create=False) == {"error": "invalid"}
    root.chmod(0o700)


def main():
    seed, rounds = int(sys.argv[1]), int(sys.argv[2])
    sides = Python(), Rust()
    for n in range(rounds):
        if n % 10 == 9:  # Every store keeps its file open.
            for side in sides:
                side.close()
            sides = Python(), Rust()
        for case in (ledger, registry, earlier):
            with TemporaryDirectory() as root:
                try:
                    case(random.Random(f"{seed}/{n}/{case.__name__}"), sides, Path(root))
                except BaseException:
                    print("failed", seed, n, case.__name__, file=sys.stderr)
                    raise
    rng = random.Random(seed)
    for _ in range(3000):
        moment = rng.randrange(-62_135_596_800, 253_402_300_800)
        day = datetime.fromtimestamp(moment, timezone.utc).date().isoformat()
        assert sides[1].do("labels", "", time=moment) == [day, day[:7]], moment
    for _ in range(3000):
        owner = "".join(chr(rng.choice([rng.randrange(1, 0x250), rng.randrange(0xe000, 0x110000)])) for _ in range(4))
        expected = json.dumps(["calendar-v1", "standalone-policy-client", owner, "day", "2026-12-28"], separators=(",", ":"))
        assert sides[1].do("scope", "", owner=owner, label="2026-12-28") == [expected, bool(owner.strip())], owner
    for side in sides:
        side.close()
    print(json.dumps(counts, sort_keys=True))


main()
