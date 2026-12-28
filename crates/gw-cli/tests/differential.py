"""Run the same command lines on twin states with the Python modules and with this crate.

    python3 differential.py BINARY SECTION CASES SEED

One twin only ever sees Python. On the other most commands run in Rust and some in Python, so
each language also works on what the other wrote. After every command the exit code, the output
and the whole state must be equal, except for random IDs and keys, which must be consistent.
Each command on a state counts as one case.
"""

import asyncio
import contextlib
import hashlib
import io
import json
import os
import pty
import random
import re
import shutil
import socket
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
from datetime import date, datetime, timedelta, timezone
from importlib import import_module
from pathlib import Path

BINARY, SECTION, CASES, SEED = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
CORE = "forgebench_gateway.gateway_core."
MODULES = {
    ("keys",): "manage_keys", ("ledger", "provision"): "provision_budget", ("ledger", "month"): "valkey_policy",
    ("ledger", "sqlite"): "reconcile_policy", ("ledger", "scope"): "reconcile_budget",
    ("ledger", "stored"): "reconcile_stored", ("ledger", "replay"): "reconcile_idempotency",
    ("ledger", "valkey"): "reconcile_valkey_policy", ("ledger", "slots"): "reconcile_valkey_slots",
}
rng = random.Random(SEED)
HEX32 = re.compile(r"(?<![0-9a-f])[0-9a-f]{32}(?![0-9a-f])")


# Running one command


class Terminal(io.StringIO):
    def isatty(self):
        return True


def without_holds(text):
    """Leave out what a start says about budget holds. Only newer versions say it, and at different moments."""
    starts = ("Budget holds: ", "Output limits of requests are lowered: ", "Budgets can be passed: ")
    return "".join(line for line in text.splitlines(True) if not line.startswith(starts))


def run_python(argv, stdin, env):
    """`stdin` is bytes, or None for a terminal."""
    if argv[:2] == ["ledger", "report"]:
        call, args = report, argv[2:]
    elif argv[:1] == ["check"]:
        call, args = import_module("forgebench_gateway.standalone").main, ["--check", *argv[1:]]
    else:
        prefix = next(p for p in MODULES if tuple(argv[:len(p)]) == p)
        call, args = import_module(CORE + MODULES[prefix]).main, argv[len(prefix):]
    out, err = io.StringIO(), io.StringIO()
    saved = sys.argv, sys.stdin, dict(os.environ)
    sys.argv = ["tool", *args]
    sys.stdin = Terminal() if stdin is None else io.TextIOWrapper(io.BytesIO(stdin), encoding="utf-8")
    os.environ.clear()
    os.environ.update(env)
    try:
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            try:
                code = call() or 0
            except SystemExit as stop:
                code = stop.code or 0
            except Exception as error:  # An uncaught exception ends a process with 1.
                code = 1
                err.write(f"Traceback {type(error).__name__}")
    finally:
        sys.argv, sys.stdin = saved[:2]
        os.environ.clear()
        os.environ.update(saved[2])
    return code, out.getvalue(), without_holds(err.getvalue())


def run_rust(argv, stdin, env):
    args = [BINARY, *(os.fsencode(arg) for arg in argv)]
    options = dict(stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env, timeout=60)
    if stdin is None:
        parent, child = pty.openpty()
        try:
            done = subprocess.run(args, stdin=child, **options)
        finally:
            os.close(parent)
            os.close(child)
    else:
        done = subprocess.run(args, input=stdin, **options)
    return done.returncode, done.stdout.decode(), without_holds(done.stderr.decode())


def report(argv=None):
    """The command that Python doesn't have, on top of the function that it does."""
    import argparse

    from forgebench_gateway.gateway_core.valkey_policy import primary, validate_namespace
    from forgebench_gateway.gateway_core.valkey_report import read_calendar_report

    parser = argparse.ArgumentParser(allow_abbrev=False)
    parser.add_argument("--namespace", required=True)
    parser.add_argument("--day", required=True)
    parser.add_argument("--daily", action="append", default=[])
    parser.add_argument("--monthly", action="append", default=[])
    args = parser.parse_args(argv)

    async def read():
        validate_namespace(args.namespace)
        day = date.fromisoformat(args.day)
        if day.isoformat() != args.day:
            raise ValueError
        async with primary() as client:
            return await read_calendar_report(client, args.namespace, day, daily=args.daily, monthly=args.monthly)

    try:
        found = asyncio.run(read())
    except Exception:
        print("Cannot read budget month. Check the primary, namespace, day and scopes.", file=sys.stderr)
        return 1
    scopes = lambda balances: {
        k: v and {n: getattr(v, n) for n in ("limit", "committed", "held", "remaining")} for k, v in balances.items()
    }
    print(json.dumps({
        "namespace": found.namespace, "day": found.day.isoformat(), "observed_at": found.observed_at.isoformat(),
        "sealed": found.sealed, "pending_attempts": found.pending_attempts,
        "daily": scopes(found.daily), "monthly": scopes(found.monthly),
    }))
    return 0


# Comparing states


def dump_database(path, files):
    with contextlib.closing(sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True)) as db:
        lines = [repr(db.execute("PRAGMA user_version").fetchone())]
        tables = db.execute("SELECT type, name, sql FROM sqlite_master ORDER BY rowid").fetchall()
        for kind, name, sql in tables:
            lines.append(f"{kind} {name} {sql}")
            if kind == "table":
                for row in db.execute(f'SELECT rowid, * FROM "{name}" ORDER BY rowid'):
                    lines.append(repr([
                        f"<key in {files[value]}>" if isinstance(value, bytes) and value in files else value for value in row
                    ]))
        return "\n".join(lines)


def snapshot(root):
    """Every file with its mode, and every row. New keys become the name of the file that holds them."""
    # Look at unreadable files too, without leaving a trace.
    mode = stat.S_IMODE(root.stat().st_mode)
    os.chmod(root, 0o700)
    try:
        return {".": (oct(mode), "directory")} | contents(root)
    finally:
        os.chmod(root, mode)


def contents(root):
    paths = sorted(root.rglob("*"))
    files = {}
    for path in paths:
        if path.is_file() and not path.is_symlink() and path.stat().st_size == 43 and path.stat().st_mode & 0o400:
            files[hashlib.sha256(path.read_bytes()).digest()] = path.name
    result = {}
    for path in paths:
        if path.name in ("keys.db-wal", "keys.db-shm"):
            continue  # Which process closed last decides whether they stay. The rows count.
        info = path.lstat()
        if stat.S_ISLNK(info.st_mode):
            content = os.readlink(path).replace(str(root), "{D}")
        elif stat.S_ISDIR(info.st_mode):
            content = "directory"
        elif info.st_size == 43 and info.st_mode & 0o400:
            content = "key" if re.fullmatch(rb"[A-Za-z0-9_-]{43}", path.read_bytes()) else path.read_bytes()
        else:
            content = path.read_bytes() if info.st_mode & 0o400 else b"unreadable"
            if content.startswith(b"SQLite format 3"):
                try:
                    content = dump_database(path, files)
                except sqlite3.Error:
                    pass
            if isinstance(content, bytes) and len(content) < 100 and content.isascii():
                content = content.decode()
        result[str(path.relative_to(root)).replace(os.fsdecode(b"\xff"), "?")] = oct(info.st_mode), content
    return result


class Names:
    """Replace each ID that a twin didn't start with by its number."""

    def __init__(self, known):
        self.known, self.numbers = known, {}

    def __call__(self, text):
        def name(match):
            if match[0] in self.known:
                return match[0]
            return f"<new {self.numbers.setdefault(match[0], len(self.numbers))}>"

        return HEX32.sub(name, text)


class Failure(Exception):
    pass


class Stats:
    cases = rust = swapped = 0
    codes = {}
    declared = {}


class Twins:
    """`build(root)` makes the first state. The second is a copy."""

    def __init__(self, base, build=None, env=None):
        self.roots = [base / "p", base / "r"]
        shutil.rmtree(base, ignore_errors=True)
        self.roots[0].mkdir(parents=True, mode=0o700)
        os.chmod(self.roots[0], 0o700)
        if build:
            build(self.roots[0])
        # Open everything up while copying, then give both the same modes.
        items = [self.roots[0], *(p for p in self.roots[0].rglob("*") if not p.is_symlink())]
        modes = {p.relative_to(self.roots[0]): stat.S_IMODE(p.stat().st_mode) for p in items}
        for path in items:
            os.chmod(path, 0o700)
        shutil.copytree(self.roots[0], self.roots[1], symlinks=True)
        for root in self.roots:
            for path, mode in reversed(modes.items()):
                os.chmod(root / path, mode)
        for path in self.roots[1].rglob("*"):
            if path.is_symlink() and os.readlink(path).startswith(str(self.roots[0])):
                target = os.readlink(path).replace(str(self.roots[0]), str(self.roots[1]))
                path.unlink()
                path.symlink_to(target)
        known = set(HEX32.findall(repr(snapshot(self.roots[0]))))
        self.names = [Names(known), Names(known)]
        self.env = env or (lambda twin: {})
        self.ids = [[], []]
        self.log = []
        self.extra = None  # Another state to compare: a function of the twin.

    def fill(self, twin, text):
        text = text.replace("{D}", str(self.roots[twin]))
        for i, key in enumerate(self.ids[twin]):
            text = text.replace(f"{{K{i}}}", key)
        return text

    def step(self, argv, stdin=b"", keep=False, judge=None):
        results = []
        swap = self.swap = rng.random() < .15
        for twin, runner in enumerate((run_python, run_python if swap else run_rust)):
            args = [self.fill(twin, arg) for arg in argv]
            data = stdin
            if stdin is not None:
                data = self.fill(twin, stdin.decode("latin-1")).encode("latin-1")
            env = {"PATH": os.environ["PATH"], **{k: self.fill(twin, v) for k, v in self.env(twin).items()}}
            code, out, err = runner(args, data, env)
            if keep and code == 0:
                self.ids[twin].append(out.strip())
            results.append((code, out, err))
        self.log.append((argv, stdin, "python" if swap else "rust", results))
        Stats.cases += 1
        Stats.rust += not swap
        Stats.swapped += swap
        tool = " ".join(argv[:2]) if argv[0] == "ledger" else argv[0]
        (code, out, err), (code2, out2, err2) = results
        if argv[0] == "ledger" and len(argv) == 3 and code != 2:
            tool += " " + argv[2]
        elif argv[0] == "keys":
            tool += " " + next((arg for arg in argv if arg in ("create", "list", "info", "block", "unblock", "rotate", "update", "revoke")), "")
        Stats.codes[tool, code] = Stats.codes.get((tool, code), 0) + 1
        for secret in re.findall(r"(?<![\w-])[\w-]{43}(?![\w-])", out2 + err2):
            raise Failure(self.explain(f"printed a key {secret}"))
        if judge and judge(results[0], results[1]):
            return results
        if code != code2:
            raise Failure(self.explain("exit code"))
        clean = lambda twin, text: re.sub(
            r'"observed_at": "[^"]*"', "<time>", self.names[twin](text.replace(str(self.roots[twin]), "{D}")))
        if argv[0] == "keys" and out.startswith("[{") and out2.startswith("[{"):
            # Keys of one client are listed by their random IDs.
            order = lambda names: lambda key: (json.dumps({**key, "key_id": ""}), names(key["key_id"]))
            out, out2 = (
                json.dumps(sorted(json.loads(text), key=order(names))) for text, names in zip((out, out2), self.names)
            )
        help_shown = code == 0 and out.startswith("usage:")
        if help_shown != (code2 == 0 and out2.startswith("usage:")):
            raise Failure(self.explain("help"))
        if not help_shown and clean(0, out) != clean(1, out2):
            raise Failure(self.explain("stdout"))
        # Usage errors name the program, and Python's own ones repeat the arguments.
        if code == 1 and "Traceback" not in err and clean(0, err) != clean(1, err2):
            raise Failure(self.explain("stderr"))
        states = [
            {k: (mode, self.names[i](text) if isinstance(text, str) else text) for k, (mode, text) in snapshot(root).items()}
            for i, root in enumerate(self.roots)
        ]
        if states[0] != states[1]:
            changed = [k for k in states[0].keys() | states[1].keys() if states[0].get(k) != states[1].get(k)]
            raise Failure(self.explain("state", *((k, states[0].get(k), states[1].get(k)) for k in changed)))
        if self.extra and self.extra(0) != self.extra(1):
            raise Failure(self.explain("Valkey", self.extra(0), self.extra(1)))
        return results

    def explain(self, what, *more):
        lines = [f"DIFFERENT {what} (seed {SEED}, section {SECTION})"]
        for argv, stdin, who, results in self.log[-6:]:
            lines += [f"  {argv} < {stdin}", f"    python {results[0]}", f"    {who} {results[1]}"]
        return "\n".join([*lines, *(f"  {item!r}" for item in more)])


# keys

MODELS = ["summary", "chat", "a b", "é", "", "gpt/4", "\"q\"", "-x", "\U0001f600"]
PATHS = ["/v1/chat/completions", "/v1/models", "/v1/responses/compact", "/", "v1", "", "/é"]
CLIENTS = ["reports", "client-a", "Ünï", " ", "", "a b", "-c", "-5", "x" * 300, "\x1c", "\udcff"]
EXPIRY = ["1800000000", "0", "-5", "+7", " 9 ", "1_000", "1__0", "x", "", "1.5", str(2**63 - 1), str(2**63), "9" * 4301, "0x10", "-5\n"]


def grants():
    args = []
    for one in (
        lambda: sum((["--model", rng.choice(MODELS[:4] if rng.random() < .9 else MODELS)] for _ in range(rng.randint(1, 3))), []), lambda: ["--no-models"],
    ), (
        lambda: sum((["--operation", rng.choice(PATHS[:3] if rng.random() < .93 else PATHS)] for _ in range(rng.randint(1, 3))), []),
        lambda: ["--no-operations"], lambda: ["--all-operations"],
    ), (
        lambda: ["--expires-at", EXPIRY[0] if rng.random() < .8 else rng.choice(EXPIRY)], lambda: ["--no-expiry"],
    ):
        args += rng.choice(one)()
    return args


def mutate(args, spare):
    """Damage a command line."""
    args = list(args)
    for _ in range(rng.choice([1, 1, 2, 3])):
        at = rng.randrange(len(args) + 1)
        kind = rng.randrange(7)
        if kind == 0 and args:
            del args[min(at, len(args) - 1)]
        elif kind == 1:
            args.insert(at, rng.choice(spare))
        elif kind == 2 and args:
            args[min(at, len(args) - 1)] = rng.choice(spare)
        elif kind == 3 and at + 1 < len(args) and args[at].startswith("--"):
            args[at:at + 2] = [f"{args[at]}={args[at + 1]}"]
        elif kind == 4:
            rng.shuffle(args)
        elif kind == 5:
            args.insert(at, rng.choice(["-h", "--help", "--", "-", "-hx", "-hh", "-h=1", "-h-", "-hh=", "--help=x", "--he", "-1.5", "-.", "--db"]))
        elif args:
            args += args[at:at + 2]
    return args


def key_state(root):
    """A registry in one of many conditions."""
    from forgebench_gateway.gateway_core.client_keys import ClientAccess
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys

    db = root / "keys.db"
    (root / "taken").write_text("something")
    os.chmod(root / "taken", 0o644)
    kind = rng.choice(["none"] * 2 + ["good"] * 26 + ["empty", "text", "mode", "dir", "link", "loop", "is_dir", "malformed", "schema", "wal", "unreadable", "journal"])
    if kind == "none":
        return
    if kind == "is_dir":
        db.mkdir(mode=0o700)
        return
    if kind == "loop":
        db.symlink_to(db)
        return
    if kind in ("empty", "text"):
        db.write_text("" if kind == "empty" else "not a database" * 100)
        os.chmod(db, 0o600)
        return
    registry = SQLiteClientKeys(db)
    for i in range(rng.randint(0, 4)):
        key = registry.register(f"old-{i}", ClientAccess(
            rng.choice(["reports", "client-a", "Ünï"]), frozenset(rng.sample(MODELS[:4], rng.randint(0, 3))),
            rng.choice([None, frozenset(), frozenset(PATHS[:2])]), rng.choice([None, 0, 1800000000]),
        ))
        if rng.random() < .3:
            registry.set_blocked(key, True)
        if rng.random() < .2:
            registry.revoke_id(key)
    if kind == "mode":
        os.chmod(db, rng.choice([0o644, 0o660, 0o604]))
    elif kind == "unreadable":
        os.chmod(db, rng.choice([0, 0o200, 0o400]))
    elif kind == "dir":
        os.chmod(root, rng.choice([0o755, 0o770, 0o500]))
    elif kind == "link":
        db.rename(root / "real.db")
        db.symlink_to(root / "real.db")
    elif kind == "journal":
        (root / "keys.db-journal").write_bytes(b"")
    with contextlib.closing(sqlite3.connect(root / "real.db" if kind == "link" else db)) if kind in ("malformed", "schema", "wal") else contextlib.nullcontext() as conn:
        if kind == "wal":
            conn.execute("PRAGMA journal_mode=WAL")
        elif kind == "schema":
            conn.execute(rng.choice(["DROP TABLE retired_keys", "ALTER TABLE client_keys DROP COLUMN expires"]))
        elif kind == "malformed":
            column, value = rng.choice([
                ("models", "{}"), ("models", "[1]"), ("models", "x"), ("models", '["b", "a", "a"]'), ("models", b"\xff"), ("operations", '["v1"]'),
                ("operations", "null"), ("client", " "), ("expires", "soon"), ("expires", 1.5), ("models", '[""]'), ("operations", '[]'),
            ])
            conn.execute(f"UPDATE client_keys SET {column} = ?", (value,))
        if conn:
            conn.commit()


def keys_case(base):
    twins = Twins(base, key_state)
    with contextlib.closing(sqlite3.connect(":memory:")):
        ids = HEX32.findall(repr(snapshot(twins.roots[0]))) or ["0" * 32]
    count = 0
    for _ in range(rng.randint(3, 9)):
        db = ["--db", rng.choice(["{D}/keys.db"] * 80 + ["{D}//./keys.db", "{D}/gone/keys.db", "keys.db", "", "{D}", "/", "{D}/none.db", "{D}/x/../keys.db", "{D}/taken/keys.db"])]
        out = ["--out", rng.choice([
            *[f"{{D}}/new{rng.randrange(1000)}.key"] * 40, "{D}/taken", "{D}/gone/x", "x", "{D}/keys.db", "{D}/keys.db-wal", "{D}/KEYS.DB-shm",
            "{D}/keys.db-journal", "{D}", "/", "{D}/taken/x", "{D}/keys.db-wal2", "{D}/loop/k", "{D}/\udcff.key", "{D}/ﬀ", "{D}/Keys.Db",
        ])]
        known = [f"{{K{i}}}" for i in range(len(twins.ids[0]))]
        key_id = ["--key-id", rng.choice([*known * 3, *ids * 3, "0" * 32, "", "é", "-1", "\udcff"])]
        command = rng.choice(["create", "create", "create", "list", "list", "info", "block", "unblock", "rotate", "rotate", "update", "update", "revoke"])
        parts = {
            "create": [["--client-id", CLIENTS[rng.randrange(3)] if rng.random() < .85 else rng.choice(CLIENTS)], grants(), out],
            "list": [], "rotate": [key_id, out], "update": [key_id, grants()],
        }.get(command, [key_id])
        if rng.random() < .3:
            rng.shuffle(parts)
        args = [*db, command, *sum(parts, [])]
        if rng.random() < .2:
            args = mutate(args, [*MODELS, *PATHS, *CLIENTS, "list", "create", "--model", "--no-models", "--no-expiry", "--zz", "--key-id", "{D}/keys.db"])
        twins.step(["keys", *args], keep=True)
        # A mutated command can print help or JSON. Only IDs may be used later.
        for twin in twins.ids:
            twin[:] = [i for i in twin if HEX32.fullmatch(i)]
        count += 1
    return count


# SQLite ledgers

CAPS = {"client-a": {"daily": 500, "monthly": 3000}, "client-b": {"monthly": 10**20}, "client-c": {"daily": 70}}
TEAMS = {"team-x": {"daily": 900}, "team-y": {"daily": 10**21, "monthly": 10**22}}
MEMBERS = {"client-a": "team-x", "client-b": "team-y", "client-c": "team-x"}
RESPONSE_OBJECTS = """CREATE TABLE response_objects (
    attempt TEXT PRIMARY KEY, digest TEXT UNIQUE NOT NULL, owner TEXT NOT NULL, binding TEXT NOT NULL,
    expires INTEGER NOT NULL, state TEXT NOT NULL, envelope BLOB)"""


def ledger_state(root, facts):
    from forgebench_gateway.gateway_core import budget_policy
    from forgebench_gateway.gateway_core.budget import BudgetExceeded, Hold
    from forgebench_gateway.gateway_core.sqlite_budget import SQLiteBudget

    path = root / "spend.db"
    kind = rng.choice(["policy"] * 10 + ["single"] * 5 + ["none", "text"])
    facts.update(kind=kind, attempts=[], scopes=[], ledger="0" * 32)
    if kind in ("none", "text"):
        if kind == "text":
            path.write_text("no")
            os.chmod(path, 0o600)
        return
    amounts = [0, 1, 5, 40, 69]
    if kind == "single":
        store = SQLiteBudget(path, "client/2026-12/usd", 1000)
        for i in range(rng.randint(1, 5)):
            hold = Hold(f"try-{i}", rng.choice(amounts))
            asyncio.run(store.reserve(hold))
            if rng.random() < .4:
                asyncio.run(store.settle(hold, rng.choice([0, hold.estimate, 7])))
            facts["attempts"].append((hold.attempt, hold.estimate, ""))
        facts["scopes"].append((store.scope, store.limit))
        os.chmod(path, 0o600)
        return
    facts["ledger"] = budget_policy.provision_budget_db(path)
    with contextlib.closing(sqlite3.connect(path)) as db, db:
        db.execute(RESPONSE_OBJECTS)
    teams = TEAMS if rng.random() < .5 else {}
    stores = budget_policy._ClientBudgets(path, CAPS, teams, MEMBERS if teams else {}, facts["ledger"])
    many = 102 if rng.random() < .04 else rng.randint(1, 6)
    owned_only = many > 100 and rng.random() < .5
    for i in range(many):
        hold = Hold(f"{rng.getrandbits(128):032x}", rng.choice(amounts) if many < 100 else 0)
        group = stores[rng.choice(list(CAPS))]
        stage = ""
        try:
            if owned_only or (many < 100 and rng.random() < .35):
                stage = rng.choice(["pending", "dispatched", "dispatched", "active"])

                def create(db):
                    db.execute("INSERT INTO response_objects VALUES (?,?,'o','b',9999999999,?,?)",
                               (hold.attempt, hold.attempt[::-1], stage, b"x" if stage == "active" else None))
                    return True

                asyncio.run(group.reserve_operation(hold, create=create, abort=create))
                if stage == "active":
                    asyncio.run(group.settle_operation(hold, 3, finish=lambda db: True))
            else:
                asyncio.run(group.reserve(hold))
                if rng.random() < .3:
                    asyncio.run(group.settle(hold, rng.choice([0, hold.estimate, 7])))
                elif rng.random() < .3:
                    shared = "f" * 32 if rng.random() < .3 else f"{rng.getrandbits(128):032x}"
                    group._record_request(hold, "openai", "req_" + shared)
        except BudgetExceeded:
            continue
        facts["attempts"].append((hold.attempt, hold.estimate, stage))
    with contextlib.closing(sqlite3.connect(path)) as db, db:
        facts["scopes"] = [(s, int(c)) for s, c in db.execute("SELECT scope, cap FROM budget_scopes")]
        if rng.random() < .25:
            db.execute(*rng.choice([
                ("UPDATE budget_scopes SET balance = '007'",), ("UPDATE budget_scopes SET balance = balance - 1",),
                ("UPDATE budget_attempts SET kind = 'single'",), ("UPDATE budget_attempts SET actual = '05' WHERE actual IS NOT NULL",),
                ("UPDATE budget_groups SET scopes = '[]'",), ("DELETE FROM budget_groups",), ("DELETE FROM budget_scopes",),
                ("UPDATE budget_groups SET estimate = 'x'",), ("UPDATE budget_groups SET attempt = 'zz' WHERE rowid = 1",),
                ("UPDATE budget_ledger SET id = ?", ("1" * 32,)), ("DROP TABLE response_objects",), ("DROP TABLE budget_ledger",),
                ("UPDATE response_objects SET envelope = x'00'",), ("UPDATE budget_scopes SET cap = '1'",),
                ("UPDATE budget_attempts SET estimate = 12",), ("UPDATE budget_attempts SET actual = estimate WHERE rowid % 2",),
            ]))
    if rng.random() < .15:
        marker = root / "spend.db.ledger-id"
        rng.choice([
            marker.unlink, lambda: marker.write_text("0" * 32), lambda: marker.write_text("bad"), lambda: os.chmod(marker, 0o644),
            lambda: os.chmod(path, 0o644), lambda: os.chmod(path, 0), lambda: os.chmod(root, 0o755),
        ])()


ODD = [None, True, False, 0, 1, -1, 1.0, 1.5, "", " ", "x", "é", [], {}, "\0", "0" * 32, 2**64, 2**100, "/", -0.0, 1e400]


def as_json(request):
    """Serialize, sometimes with damage that a parser must notice."""
    text = json.dumps(request, ensure_ascii=rng.random() < .5).encode()
    if rng.random() < .06:
        text = rng.choice([
            b"", b"[]", b"null", text + b"x", text[:-1], b"\xef\xbb\xbf" + text, text[:-1] + b',"path":"/x"}', text.replace(b'"', b"'"),
            b"{}", text + b"\n\n", b" " + text, b"\xff" + text, text[:-1] + b',"zz":NaN}', b"[" * 600, text.replace(b"0", b"-0"),
            text[:-1] + b',"a":1,"a":1}', text.replace(b":", b" : "),
        ])
    return text


def damage(request):
    request = dict(request)
    for _ in range(rng.choice([1, 1, 2])):
        name = rng.choice([*request, "zz"]) if request else "zz"
        if rng.random() < .3:
            request.pop(name, None)
        else:
            request[name] = rng.choice(ODD)
    return request


def evidence():
    actual = rng.choice([0, 0, 0, 1, 7, 7, 7, 40, 5000, 2**70])
    right = "exact_spend" if actual else "confirmed_non_spend"
    return {
        "actual": actual, "reference": rng.choice(["case-1"] * 12 + ["é", " ", ""]),
        "evidence": right if rng.random() < .95 else rng.choice(["exact_spend", "confirmed_non_spend", "none"]),
    }


def tool_step(twins, tool, actions, request):
    action = rng.choice(actions)
    if rng.random() < .1:
        request = damage(request)
    if rng.random() < .05:
        return twins.step(["ledger", tool, *rng.choice([[], ["-h"], ["--help"], ["zz"], [action, "x"], ["-h", action], [""]])], as_json(request))
    if rng.random() < .01:
        return twins.step(["ledger", tool, action], None)
    return twins.step(["ledger", tool, action], as_json(request))


def ledger_case(base):
    if rng.random() < .15:
        return provision_case(base)
    if rng.random() < .15:
        return replay_case(base)
    facts = {}
    twins = Twins(base, lambda root: ledger_state(root, facts))
    path = {"path": rng.choice(["{D}/spend.db"] * 15 + ["{D}/none.db", "spend.db", "{D}//spend.db/", "", "{D}"])}
    steps = rng.randint(3, 9)
    for _ in range(steps):
        attempt, estimate, stage = rng.choice(facts["attempts"] or [("0" * 32, 5, "pending")])
        hold = {"attempt": attempt, "estimate": estimate if rng.random() < .93 else estimate + 1}
        tool = rng.choice(["scope", "scope", "sqlite"] if facts["kind"] == "single" else ["sqlite", "sqlite", "scope", "stored", "stored"])
        if tool == "sqlite":
            action = rng.choice(["pending", "inspect", "apply", "apply"])
            request = path | ({} if action == "pending" else hold) | (evidence() if action == "apply" else {})
            if action == "pending" and rng.random() < .3:
                request["cursor"] = rng.choice([attempt, "", "0" * 32, "z", None])
        elif tool == "scope":
            scope, limit = rng.choice(facts["scopes"] or [("client/2026-12/usd", 1000)])
            action = rng.choice(["inspect", "apply"])
            request = path | {"scope": scope, "limit": limit if rng.random() < .93 else limit + 1}
            if action == "apply" or rng.random() < .5:
                request |= hold
            if action == "apply":
                request |= evidence()
        else:
            action = rng.choice(["inspect", "apply"])
            request = path | {"ledger_id": facts["ledger"]}
            if action == "apply":
                owned = [a for a in facts["attempts"] if a[2] and (a[2] != "active" or rng.random() < .1)]
                attempt, estimate, stage = rng.choice(owned or facts["attempts"] or [("0" * 32, 5, "pending")])
                request |= {"attempt": attempt, "estimate": estimate, "stage": stage} | evidence()
            elif rng.random() < .3:
                request["after"] = rng.choice([attempt, "0" * 32, "z"])
        if rng.random() < .03:
            action = "zz"
        tool_step(twins, tool, [action], request)
    return steps


def provision_case(base):
    def build(root):
        kind = rng.choice(["clean"] * 4 + ["exists", "marker", "wal", "dir", "link"])
        if kind == "exists":
            (root / "spend.db").touch(0o600)
        elif kind == "marker":
            (root / "spend.db.ledger-id").touch(0o600)
        elif kind == "wal":
            (root / "spend.db-wal").touch(0o600)
        elif kind == "link":
            (root / "spend.db").symlink_to(root / "gone")
        elif kind == "dir":
            os.chmod(root, rng.choice([0o755, 0o500]))

    twins = Twins(base, build)
    for _ in range(3):
        args = ["--db", rng.choice(["{D}/spend.db"] * 5 + ["{D}/two.db", "spend.db", "", "/", "{D}/gone/x.db", "{D}/", "{D}/é.db", "{D}/a%20?b#.db"])]
        if rng.random() < .35:
            args = mutate(args, ["x", "--zz", "--db", "{D}/3.db", ""])
        twins.step(["ledger", "provision", *args])
    return 3


def replay_case(base):
    from forgebench_gateway.gateway_core.sqlite_idempotency import SQLiteIdempotencyStore

    def build(root):
        path = root / "replay.db"
        store = SQLiteIdempotencyStore(path)
        for i in range(rng.randint(1, 6)):
            claim = asyncio.run(store.claim("caller", f"key-{i}", "print"))
            end = rng.choice([None, None, claim.release, claim.uncertain, claim.complete_stream, lambda: claim.complete(200, b"{}", "x")])
            if end:
                asyncio.run(end())
        with contextlib.closing(sqlite3.connect(path)) as db, db:
            if rng.random() < .4:
                db.execute(rng.choice([
                    "UPDATE replay SET expires = 5", "UPDATE replay_config SET occupied = 99", "PRAGMA user_version = 2",
                    "UPDATE replay SET owner = x'00'", "DELETE FROM replay_config", "DROP TABLE replay", "UPDATE replay SET expires = 9e12",
                    "UPDATE replay SET rowid = rowid + 5000000000",
                ]))
        if rng.random() < .3:
            rng.choice([
                lambda: os.chmod(path, 0o644), lambda: os.chmod(root, 0o750), lambda: (root / "replay.db-wal").touch(), path.unlink,
                lambda: (path.rename(root / "real"), path.symlink_to(root / "real")), lambda: path.write_text("x"),
            ])()

    twins = Twins(base, build)
    for _ in range(2):
        tool_step(twins, "replay", ["inspect"], {"path": rng.choice(["{D}/replay.db"] * 9 + ["replay.db", "{D}/no"])})
    return 2


# Valkey

NOW = datetime.now(timezone.utc)
MONTH = NOW.strftime("%Y-%m")
OLD = (NOW.replace(day=1) - timedelta(days=1)).strftime("%Y-%m")


class Server:
    def __init__(self):
        with socket.socket() as probe:
            probe.bind(("127.0.0.1", 0))
            self.port = probe.getsockname()[1]
        self.process = subprocess.Popen(
            ["valkey-server", "--port", str(self.port), "--save", "", "--bind", "127.0.0.1"], stdout=subprocess.DEVNULL, cwd="/tmp")
        import redis

        self.clients = [redis.Redis(port=self.port, db=db) for db in (0, 1)]
        for _ in range(100):
            with contextlib.suppress(redis.ConnectionError):
                self.clients[0].ping()
                return
            time.sleep(.05)
        raise RuntimeError("valkey-server did not start")

    def dump(self, twin):
        client, result = self.clients[twin], {}
        for key in sorted(client.keys()):
            kind = client.type(key)
            value = client.hgetall(key) if kind == b"hash" else client.zrange(key, 0, -1, withscores=True) if kind == b"zset" else client.get(key)
            result[key] = kind, value, client.pttl(key) > 0
        return result


def craft_month(client, namespace, month, attempts, pending=None, sealed=False):
    """Write a month as the script leaves it. The script itself accepts only the current day."""
    key = f"{namespace}:month:{month}"
    fields, balances, open_count = {}, {}, 0
    for attempt, estimate, actual, owners in attempts:
        day = f"{month}-{attempt[8:10]}"
        names = [f"{day if period == 'daily' else month}:{owner}" for period, owner, _ in owners]
        for (period, owner, cap), name in zip(owners, names):
            entry = balances.setdefault(name, [cap, 0, 0])
            entry[1 if actual is not None else 2] += estimate if actual is None else actual
        fields["a:" + attempt] = f"{'' if actual is None else actual}:{estimate}:{json.dumps(sorted(names), separators=(',', ':'))}"
        open_count += actual is None
    fields |= {"s:" + name: ":".join(map(str, entry)) for name, entry in balances.items()}
    size = len(fields) + 1
    state = "sealed" if sealed else str(open_count if pending is None else pending)
    for command in client:
        command.hset(key, mapping={"budget:month:v1": f"{state}:{size}:{key}", **fields})


def valkey_state(server, facts):
    from forgebench_gateway.gateway_core import valkey_budget
    from forgebench_gateway.gateway_core.valkey_allowance import TAG
    from redis.asyncio import Redis

    for client in server.clients:
        client.flushdb()
    facts.update(records=[], tickets=[])
    owners = rng.choice([
        [("daily", "client:alex", 900), ("monthly", "client:alex", 9000)], [("monthly", "client:a:b", 500)],
        [("daily", "client:é", 900), ("monthly", "team:design", 2**53 - 1)],
        [("daily", "client:x", 5000), ("monthly", "client:x", 5000), ("daily", "team:y", 5000), ("monthly", "team:y", 5000)],
    ])
    caps = {p: {o: c for q, o, c in owners if p == q} for p in ("daily", "monthly")}
    if rng.random() < .8:
        many = rng.choice([0, 1, 2, 3, 5, 5, 200 if rng.random() < .3 else 4])
        attempts = []
        for _ in range(many):
            tag = TAG if rng.random() < .15 else ""
            attempt = f"{OLD}:{rng.randint(1, 28):02}:{tag}{rng.getrandbits(128):032x}"[:43]
            estimate, actual = rng.choice([0, 1, 5]), rng.choice([None, None, 0, 3])
            attempts.append((attempt, estimate, actual, owners))
            facts["records"].append({"namespace": "prod", "attempt": attempt, "estimate": estimate, **caps} | ({"allowance": True} if tag and actual is None else {}))
        settled = all(a[2] is not None for a in attempts)
        craft_month(server.clients, "prod", OLD, attempts, pending=99 if rng.random() < .05 else None, sealed=settled and rng.random() < .3)
    if rng.random() < .8:
        holds = [(f"{NOW:%Y-%m:%d}:{TAG if rng.random() < .15 else ''}{rng.getrandbits(128):032x}"[:43], rng.choice([0, 4, 100])) for _ in range(rng.randint(0, 5))]
        plan = [(rng.random() < .3, rng.random() < .4, f"req_{rng.getrandbits(128):032x}") for _ in holds]

        async def fill(db):
            async with Redis(port=server.port, db=db) as client:
                await valkey_budget.provision_month(client, "prod", MONTH)
                ledger = valkey_budget.ValkeyCalendarBudget(client, "prod", **caps)
                for (attempt, estimate), (settle, hint, request) in zip(holds, plan):
                    hold = valkey_budget.Hold(attempt, estimate)
                    await ledger.reserve(hold)
                    if settle:
                        await ledger.settle(hold, 3)
                    elif hint:
                        await ledger.record_request(hold, "openai", request)

        for db in (0, 1):
            asyncio.run(fill(db))
        for attempt, estimate in holds:
            facts["records"].append({"namespace": "prod", "attempt": attempt, "estimate": estimate, **caps})
    if rng.random() < .15:
        key = f"prod:month:{rng.choice([OLD, MONTH])}"
        breakage = rng.choice([("expire", key, 9999), ("hset", key, "zz", "1"), ("hdel", key, "budget:month:v1"), ("hset", key, "budget:month:v1", "0:1:x")])
        for client in server.clients:
            if client.exists(key):
                getattr(client, breakage[0])(*breakage[1:])
    # Concurrency tickets
    key = "forgebench:slots:v1:{" + b"slots-1".hex() + "}"
    members = {"g:" + "a" * 64: 0} if rng.random() < .8 else {}
    for _ in range(rng.randint(0, 4) if members else 0):
        ticket, scope = f"{rng.getrandbits(256):064x}", "c" + f"{rng.getrandbits(256):064x}"
        members |= {f"p:{ticket}:{scope}:": 0, f"s:{scope}:{ticket}": 0, f"m:{scope}:5": 0}
        facts["tickets"].append(ticket)
    if members and rng.random() < .1:
        members["p:zz:x:"] = 0
    if members:
        for client in server.clients:
            client.zadd(key, members)


def valkey_env(server):
    good = lambda twin: {"FORGEBENCH_GATEWAY_VALKEY_URL": f"redis://127.0.0.1:{server.port}/{twin}"}
    if rng.random() < .85:
        return good
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        closed = probe.getsockname()[1]
    return rng.choice([
        lambda twin: {}, lambda twin: {"FORGEBENCH_GATEWAY_BUDGET_URL": f"redis://127.0.0.1:{server.port}/{twin}"},
        lambda twin: good(twin) | {"FORGEBENCH_GATEWAY_BUDGET_URL": "redis://127.0.0.1"},
        lambda twin: {"FORGEBENCH_GATEWAY_VALKEY_URL": f"redis://127.0.0.1:{closed}"},
        lambda twin: {"FORGEBENCH_GATEWAY_VALKEY_URL": "unix:///nonexistent/valkey.sock"},
        lambda twin: {"FORGEBENCH_GATEWAY_VALKEY_URL": f"redis://:wrong@127.0.0.1:{server.port}/{twin}"},
        lambda twin: {"FORGEBENCH_GATEWAY_VALKEY_URL": f"redis://127.0.0.1:{server.port}/99"},
        lambda twin: {"FORGEBENCH_GATEWAY_VALKEY_URL": rng.choice(["http://x", "", "redis://", "redis://h/x", "redis://h?db=1"])},
    ])


def valkey_case(base):
    server, facts = Shared.server, {}
    valkey_state(server, facts)

    def build(root):
        policy = {"version": 1, "key_db": "/k", "client_concurrency": {"a": 5}, "valkey_concurrency_namespace": "slots-1"}
        if rng.random() < .3:
            policy = damage(policy) if rng.random() < .5 else policy | rng.choice([
                {"client_concurrency": {}}, {"client_concurrency": {"a": 2**32}}, {"team_concurrency": {" ": 1}}, {"zz": 1}, {"version": 2},
                {"client_concurrency_dir": "/x"}, {"valkey_concurrency_namespace": "a b"}, {"key_source": "external"}, {"valkey_pipeline": True},
            ])
        (root / "policy.json").write_bytes(as_json(policy))

    twins = Twins(base, build, valkey_env(server))
    twins.extra = server.dump
    steps = rng.randint(3, 8)
    for _ in range(steps):
        kind = rng.choice(["valkey"] * 5 + ["month", "month", "slots", "slots", "report"])
        space = rng.choice(["prod"] * 40 + ["other", "a b", "", "é"])
        if kind == "valkey":
            action = rng.choice(["pending", "pending", "inspect", "apply", "apply"])
            if action == "pending":
                request = {"namespace": space, "month": rng.choice([OLD, MONTH] * 12 + ["2026-13", "2026-1", "x", "2026-W01"])}
                if rng.random() < .3:
                    request["cursor"] = rng.choice(["0", "0", "0", "1", "77", "00", "", "-1", "é", 0, str(2**64)])
            else:
                record = rng.choice(facts["records"] or [{"namespace": "prod", "attempt": f"{MONTH}:01:{'0' * 32}", "estimate": 1, "daily": {"client:a": 1}, "monthly": {}}])
                request = record | (evidence() if action == "apply" else {})
                if rng.random() < .1:
                    request["allowance"] = rng.choice([True, False, 0, 1, 1.0, 0.0, "x", None, 2])
                if rng.random() < .1:
                    request["daily"] = rng.choice([{}, {"client:a": 1, "client:b": 2}, {"x:y": 1}, {"client: ": 1}, {"client": 1}, {"team:z": 2**53}, {"client:alex": True}, []])
                if rng.random() < .07:
                    request["attempt"] = rng.choice([request["attempt"].upper(), request["attempt"] + "0", f"2026-02:30:{'0' * 32}", f"{MONTH}:01:{'1' * 32}"])
            if rng.random() < .03:
                action = "zz"
            results = tool_step(twins, "valkey", [action], request)
            if action == "pending" and results[0][0] == 0 and results[0][1].startswith("{"):
                facts["records"] += json.loads(results[0][1])["records"][:3]
        elif kind == "slots":
            action = rng.choice(["pending", "release"])
            request = {"policy": rng.choice(["{D}/policy.json"] * 9 + ["{D}/none", "policy.json", "{D}"])}
            if action == "release":
                request |= {"ticket": rng.choice([*facts["tickets"], *facts["tickets"], "0" * 64, "x"]), "owner_stopped": rng.random() < .9}
            elif rng.random() < .5:
                request["limit"] = rng.choice([1, 2, 100, 1000, 1001, 0, "5"])
            tool_step(twins, "slots", [action], request)
        elif kind == "month":
            args = [rng.choice(["provision", "seal"]), "--namespace", space, "--month", rng.choice([OLD, OLD, MONTH, "2020-02", "2031-01", "2026-00", "x"])]
            if rng.random() < .3:
                args = mutate(args, ["seal", "x", "--zz", "--namespace", "prod", "", "é"])
            twins.step(["ledger", "month", *args])
        else:
            today = NOW.date()
            args = ["--namespace", space, "--day", rng.choice([str(today)] * 4 + [OLD + "-07"] * 3 + [OLD + "-05", str(today + timedelta(days=3)), "x", f"{today:%Y%m%d}"])]
            for name in ("--daily", "--monthly"):
                known = ["client:alex", "client:x", "team:y", "team:design", "client:é", "nobody"]
                for scope in rng.sample(known, rng.randint(0, 3)) + ([rng.choice([" ", *known])] if rng.random() < .1 else []):
                    args += [name, scope]
            twins.step(["ledger", "report", *args])
    return steps


# check


def pin_policies(server, policy):
    """Use some namespaces from Python first, with the same limits or others. Returns the others."""
    from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
    from forgebench_gateway.gateway_core.valkey_idempotency import ValkeyIdempotencyStore
    from forgebench_gateway.gateway_core.valkey_rate_limit import ValkeyMinutes, _Receipt
    from forgebench_gateway.gateway_core.valkey_slots import ValkeySlots
    from redis.asyncio import Redis

    others = set()
    more = {name: rng.choice([None, 0, 0, 1]) for name in ("valkey_limits", "valkey_concurrency", "valkey_idempotency")}
    # A committed charge ends with the minute. A hold stays.
    operation = rng.choice(["admit", "hold"]) if time.time() % 60 < 45 else "hold"

    async def use(db):
        async with Redis(port=server.port, db=db) as client:
            for name, extra in more.items():
                if extra is None or name + "_namespace" not in policy:
                    continue
                if extra:
                    others.add(name)
                if name == "valkey_limits":
                    limit = MinuteLimiter(rpm=policy["client_limits"]["a"]["rpm"] + extra)
                    store = ValkeyMinutes(client, "mins", {"a": limit}, {})
                    await store._admit(operation, _Receipt("r:" + "0" * 32, store._scopes("a", "chat")), 1, None)
                elif name == "valkey_concurrency":
                    cap = ("a", policy["client_concurrency"]["a"] + extra)
                    await ValkeySlots(client, "slots-1").for_policy({"a": cap}, None, {}).acquire(client=cap, team=None)
                else:
                    await ValkeyIdempotencyStore(client, "idem", max_entries=10_000 + extra).claim("caller", "key", "print")

    # The databases then differ in random tickets, so only the first is copied.
    asyncio.run(use(0))
    for key in server.clients[0].keys():
        server.clients[1].restore(key, 0, server.clients[0].dump(key), replace=True)
        if (left := server.clients[0].pexpiretime(key)) > 0:
            server.clients[1].pexpireat(key, left)
    return others


def check_case(base):
    from forgebench_gateway.gateway_core import budget_policy
    from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys

    server, facts = Shared.server, {}
    policy = {"version": 1, "key_db": "{D}/keys.db"}
    shared = rng.random() < .4
    budgets, minutes = rng.random() < .6, rng.random() < .6
    if budgets:
        policy |= {"client_budgets": {"a": {"daily": 5}}, "model_prices": {"openai": {"gpt-4o-mini": {"text": {"input_per_token": 1, "output_per_token": 2}}}}}
        policy |= {"valkey_budget_namespace": "prod"} if shared else {"budget_db": "{D}/spend.db"}
    if minutes:
        policy |= {"client_limits": {"a": {"rpm": rng.choice([5, 6])}}}
        policy |= {"valkey_limits_namespace": "mins"} if shared else {"client_limits_db": "{D}/minutes.db"}
    if rng.random() < .4:
        policy |= {"valkey_idempotency_namespace": "idem"} if shared else {"idempotency_db": "{D}/replay.db"}
    if shared and rng.random() < .5:
        policy |= {"client_concurrency": {"a": 2}, "valkey_concurrency_namespace": "slots-1"}
    for client in server.clients:
        client.flushdb()
    month = rng.choice(["open"] * 4 + ["sealed", "missing"])
    if month != "missing":
        craft_month(server.clients, "prod", MONTH, [], sealed=month == "sealed")
    expected = {"budget month"} if shared and budgets and month != "open" else set()
    if shared:
        expected |= pin_policies(server, policy)

    def build(root):
        SQLiteClientKeys(root / "keys.db")
        state = rng.choice(["fresh", "fresh", "ledger", "pinned", "wrong pin", "no marker", "keys text", "keys gone", "keys mode", "minutes other", "minutes text", "spend text"])
        facts["state"] = state
        spend = root / "spend.db"
        if budgets and not shared and state in ("ledger", "pinned", "wrong pin", "no marker"):
            pin = budget_policy.provision_budget_db(spend)
            if state != "ledger":
                policy["budget_ledger_id"] = pin if state != "wrong pin" else "0" * 32
            if state == "no marker":
                (root / "spend.db.ledger-id").unlink()
        if state == "keys gone":
            (root / "keys.db").unlink()
        elif state == "keys text":
            (root / "keys.db").write_text("x")
        elif state == "keys mode":
            os.chmod(root / "keys.db", 0o644)
        elif state == "spend text":
            spend.write_text("x" * 50)
            os.chmod(spend, 0o600)
        elif state == "minutes text":
            (root / "minutes.db").write_text("x" * 50)
        elif state == "minutes other":
            from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
            from forgebench_gateway.gateway_core.sqlite_rate_limit import SQLiteMinutes

            SQLiteMinutes(root / "minutes.db", {"a": MinuteLimiter(rpm=5)}, {})

    twins = None

    def env(twin):
        url = f"redis://127.0.0.1:{server.port}/{twin}" if facts["reachable"] else "redis://127.0.0.1:1"
        return {
            "FORGEBENCH_GATEWAY_MODELS": '{"chat":"openai/gpt-4o-mini"}', "OPENAI_API_KEY": "sk-synthetic-secret",
            "FORGEBENCH_GATEWAY_POLICY": "{D}/policy.json", **({"FORGEBENCH_GATEWAY_VALKEY_URL": url} if shared else {}),
        } | facts["env"]

    facts["reachable"] = rng.random() < .8
    facts["env"] = rng.choice([{}] * 24 + [{"OPENAI_API_KEY": ""}, {"FORGEBENCH_GATEWAY_MODELS": "{"}, {"FORGEBENCH_GATEWAY_TOKEN": "x"}, {"FORGEBENCH_GATEWAY_POLICY": "/none"}])
    twins = Twins(base, build, env)
    for twin, root in enumerate(twins.roots):
        (root / "policy.json").write_text(json.dumps(policy).replace("{D}", str(root)))
        os.chmod(root / "policy.json", 0o600)
    twins.extra = server.dump
    original = snapshot

    def judge(python, rust):
        line = lambda text: next((x for x in text.splitlines() if x.startswith("Gateway not started")), "")
        ours, theirs = line(rust[2]), line(python[2])
        if "synthetic-secret" in rust[1] + rust[2]:
            raise Failure(twins.explain("secret"))
        if python[0] == 0 and rust[0] == 1 and shared and ("alkey" in ours or "budget month" in ours):
            # Python doesn't look at Valkey. This crate must have a reason.
            found = {name for name in ("budget month", "valkey_limits", "valkey_concurrency", "valkey_idempotency") if name in rust[2]}
            if facts["reachable"] and found != expected:
                raise Failure(twins.explain("Valkey problem", found, expected))
            Stats.declared["Valkey is checked"] = Stats.declared.get("Valkey is checked", 0) + 1
            return True
        if rust[0] == 0 and not twins.swap and expected:
            raise Failure(twins.explain("Valkey problem not noticed", expected))
        if rust[0] == 0 and not twins.swap and not facts["reachable"] and any(name.startswith("valkey") for name in policy):
            raise Failure(twins.explain("unreachable Valkey not noticed"))
        if python[0] == rust[0] == 1 and facts["env"]:
            # This crate reads all settings before it opens a store, so a wrong setting is named
            # first and nothing is created. Python may have created a ledger by then.
            same = "a wrong setting creates nothing" if ours == theirs else "a wrong setting before a broken store"
            Stats.declared[same] = Stats.declared.get(same, 0) + 1
            return True
        if python[0] == rust[0] == 1 and ours != theirs and theirs.startswith("Gateway not started. Check"):
            Stats.declared["clearer message"] = Stats.declared.get("clearer message", 0) + 1
            return True
        return False

    args = ["check"] if rng.random() < .93 else ["check", rng.choice(["x", "--check", "-x", "sk-abc"])]
    run = Twins.step

    def step():
        # Hide the differing paths while comparing.
        real = globals()["snapshot"]
        globals()["snapshot"] = lambda root: {k: v for k, v in original(root).items() if k != "policy.json"}
        try:
            return run(twins, args, b"", judge=judge)
        finally:
            globals()["snapshot"] = real

    step()
    step()
    return 2


class Shared:
    server = None


def main():
    cases = {"keys": keys_case, "ledger": ledger_case, "valkey": valkey_case, "check": check_case}[SECTION]
    Path("/dev/shm/gw-cli").mkdir(exist_ok=True)
    if SECTION in ("valkey", "check"):
        Shared.server = Server()
    if os.geteuid() == 0:
        # Root could read files whatever their mode.
        os.chown("/dev/shm/gw-cli", 1000, 1000)
        os.setgid(1000)
        os.setuid(1000)
    os.umask(0o022)
    base = Path(tempfile.mkdtemp(dir="/dev/shm/gw-cli"))
    try:
        while Stats.cases < CASES:
            try:
                cases(base / "case")
            finally:
                for root in base.glob("case/*"):
                    os.chmod(root, 0o700)
    except Failure as failure:
        print(failure)
        sys.exit(1)
    finally:
        if Shared.server:
            Shared.server.clients[0].shutdown(nosave=True)
        shutil.rmtree(base, ignore_errors=True)
    codes = {f"{tool} -> {code}": n for (tool, code), n in sorted(Stats.codes.items())}
    print(json.dumps({"section": SECTION, "cases": Stats.cases, "rust": Stats.rust, "python on both": Stats.swapped, "codes": codes, "declared": Stats.declared}))


main()
