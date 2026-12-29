"""Python and Rust on one real valkey-server. Run by tests/interop.rs, or directly:

    python3 tests/interop.py PATH_TO_DRIVE CASE [SEED]

Needs PYTHONPATH to hold the reference gateway. Both languages run as worker processes that
speak the line protocol of examples/store_valkey_money_drive.rs, so that both can be killed.
"""

import asyncio
import hashlib
import os
import random
import re
import signal
import subprocess
import sys
import tempfile
import time
from collections import Counter, deque
from datetime import date, datetime, timedelta, timezone
from pathlib import Path
from uuid import uuid4

import hiredis
from redis.asyncio import BlockingConnectionPool, Redis

from forgebench_gateway.gateway_core import valkey_allowance, valkey_budget, valkey_policy
from forgebench_gateway.gateway_core.budget import BudgetConflict, BudgetExceeded, Hold
from forgebench_gateway.gateway_core.budget_evidence import valid_id
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.gateway_core.valkey_allowance import TAG, AllowanceBudget, split
from forgebench_gateway.gateway_core.valkey_budget import _MAX, ValkeyCalendarBudget, provision_month, seal_month
from forgebench_gateway.gateway_core.valkey_pipeline import PipelinedScripts
from forgebench_gateway.gateway_core.valkey_report import read_calendar_report

HERE = Path(__file__).resolve().parent
PORT = 6390
SCOPES = ("client:a", "team:t")
KNOWN = {"Exceeded", "Conflict", "Missing", "Overflow", "Unavailable", "Invalid", "Exists", "Pending"}


def now():
    return datetime.now(timezone.utc)


def label(day=None):
    return ValkeyCalendarBudget._label(day or now().date()) + ":"


def attempt(day=None):
    return label(day) + uuid4().hex


# The Python worker.

def unhex(text):
    return bytes.fromhex(text).decode()


def parse_caps(text):
    return {} if text == "-" else {unhex(k): int(v) for k, _, v in (p.partition(":") for p in text.split(","))}


def balance(b):
    return "-" if b is None else f"{b.limit}:{b.committed}:{b.held}:{b.remaining}"


class PythonWorker:
    def __init__(self):
        self.clients, self.budgets = {}, {}

    async def run(self, op, *args):
        if op == "open":
            name, url, namespace, pooled, daily, monthly = args
            if url not in self.clients:
                environ = {"FORGEBENCH_GATEWAY_VALKEY_URL": unhex(url)}
                raw = valkey_policy.primary(environ=environ)
                self.clients[url] = raw, PipelinedScripts(raw)
            raw, scripts = self.clients[url]
            exact = ValkeyCalendarBudget(scripts, unhex(namespace), daily=parse_caps(daily), monthly=parse_caps(monthly))
            self.budgets[name] = raw, scripts, unhex(namespace), exact, AllowanceBudget(exact) if pooled == "1" else None
            return "ok"
        raw, scripts, namespace, exact, pooled = self.budgets[args[0]]
        budget = pooled or exact
        if op in ("reserve", "settle", "correlate", "inspect", "lookup", "split"):
            hold = Hold(unhex(args[1]), int(args[2]))
        if op == "reserve":
            fresh = str(await budget.reserve(hold)).lower()
            return f"{fresh} {str(hold.attempt in pooled._local).lower()}" if pooled else fresh
        if op == "settle":
            await budget.settle(hold, None if args[3] == "-" else int(args[3]))
            return "ok"
        if op == "correlate":
            await budget.record_request(hold, unhex(args[3]), unhex(args[4]))
            return "ok"
        if op == "split":
            await split(exact, hold, int(args[3]), [Hold(k, v) for k, v in parse_caps(args[4]).items()])
            return "ok"
        if op == "inspect":
            actual = await exact.inspect(hold)
            return "-" if actual is None else str(actual)
        if op == "lookup":
            actual, found = await exact.inspect_request(hold)
            pair = f"{found['provider']}:{found['provider_request_id']}" if found else "-"
            return f"{'-' if actual is None else actual} {pair}"
        if op == "snapshots":
            return " ".join(map(balance, await exact.for_day(date.fromisoformat(args[1])).snapshots()))
        if op == "report":
            daily, monthly = ([] if a == "-" else list(map(unhex, a.split(","))) for a in args[2:])
            r = await read_calendar_report(raw, namespace, date.fromisoformat(args[1]), daily=daily, monthly=monthly)
            rows = " ".join(map(balance, [*r.daily.values(), *r.monthly.values()]))
            seen = f"{int(r.observed_at.timestamp())}.{r.observed_at.microsecond:06}"
            return f"{seen} {str(r.sealed).lower()} {r.pending_attempts} {rows}"
        if op in ("provision", "seal"):
            return await (provision_month if op == "provision" else seal_month)(scripts, namespace, unhex(args[1]))
        assert op == "close", op
        if pooled:
            await pooled.aclose()
        return "ok"

    async def reply(self, number, *args):
        try:
            text = "ok " + await self.run(*args)
        except BudgetExceeded:
            text = "err Exceeded"
        except BudgetConflict:
            text = "err Conflict"
        except KeyError:
            text = "err Missing"
        except FileExistsError:
            text = "err Exists"
        except GatewayError:
            text = "err Unavailable"
        except ValueError as error:
            text = "err Overflow" if "committed spend" in str(error) else "err Invalid"
        except RuntimeError:
            text = "err Pending"
        print(number, text, flush=True)

    async def main(self):
        reader = asyncio.StreamReader(limit=2**24)
        await asyncio.get_running_loop().connect_read_pipe(lambda: asyncio.StreamReaderProtocol(reader), sys.stdin)
        tasks = set()
        while line := await reader.readline():
            task = asyncio.create_task(self.reply(*line.decode().split()))
            tasks.add(task)
            task.add_done_callback(tasks.discard)


# Harness.

class Refused(Exception):
    pass


class Killed(Exception):
    pass


def hexed(text):
    return text.encode().hex()


def caps(limits):
    return ",".join(f"{hexed(k)}:{v}" for k, v in limits.items()) or "-"


def names(scopes):
    return ",".join(map(hexed, scopes)) or "-"


class Peer:
    """A worker process in either language."""

    def __init__(self, language, env=None):
        self.language, self.env = language, env or {}

    async def __aenter__(self):
        command = [sys.executable, __file__, DRIVE, "worker"] if self.language == "python" else [DRIVE]
        self.process = await asyncio.create_subprocess_exec(
            *command, stdin=subprocess.PIPE, stdout=subprocess.PIPE, limit=2**24, env=os.environ | self.env,
        )
        self.waiting, self.count, self.dead = {}, 0, False
        self.reading = asyncio.create_task(self.read())
        return self

    async def read(self):
        while line := await self.process.stdout.readline():
            number, state, text = line.decode().rstrip("\n").split(" ", 2)
            waiter = self.waiting.pop(number)
            if waiter.done():
                continue
            if state == "ok":
                waiter.set_result(text)
            else:
                assert text in KNOWN, text
                waiter.set_exception(Refused(text))
        self.dead = True
        for waiter in self.waiting.values():
            if not waiter.done():
                waiter.set_exception(Killed())

    async def __call__(self, *args):
        if self.dead:
            raise Killed
        self.count += 1
        waiter = self.waiting[str(self.count)] = asyncio.get_running_loop().create_future()
        self.process.stdin.write((" ".join(map(str, (self.count, *args))) + "\n").encode())
        return await waiter

    async def open(self, name, url=None, namespace="test", limits=None, pooled=False):
        daily, monthly = limits or ({s: 10**12 for s in SCOPES},) * 2
        return await self("open", name, hexed(url or f"redis://127.0.0.1:{PORT}"), hexed(namespace), int(pooled),
                          caps(daily), caps(monthly))

    def kill(self):
        self.process.kill()

    async def __aexit__(self, *_):
        if self.process.returncode is None:
            self.process.kill()
        await self.process.wait()
        await self.reading


async def outcome(work):
    try:
        return await work
    except Refused as error:
        return str(error)


class Server:
    def __init__(self, *options, port=PORT):
        self.dir = tempfile.TemporaryDirectory()
        self.port = port
        self.process = subprocess.Popen(
            ["valkey-server", "--port", str(port), "--save", "", "--dir", self.dir.name, *options],
            stdout=subprocess.DEVNULL,
        )

    async def __aenter__(self):
        for _ in range(200):
            try:
                _, writer = await asyncio.open_connection("127.0.0.1", self.port)
                writer.close()
                break
            except OSError:
                await asyncio.sleep(.05)
        self.redis = Redis(port=self.port)
        return self

    async def __aexit__(self, *_):
        await self.redis.aclose()
        self.process.send_signal(signal.SIGCONT)
        self.process.kill()
        self.process.wait()
        self.dir.cleanup()


class Peers:
    """One worker of each language, with one budget open on each."""

    def __init__(self, env=None, **options):
        self.options = options
        self.rust, self.python = Peer("rust", env), Peer("python", env)

    async def __aenter__(self):
        await self.rust.__aenter__()
        await self.python.__aenter__()
        for peer in self:
            await peer.open("b", **self.options)
        return self

    def __iter__(self):
        return iter((self.rust, self.python))

    async def __aexit__(self, *_):
        await self.rust.__aexit__()
        await self.python.__aexit__()


async def ledger(redis, namespace="test", month=None):
    key = f"{namespace}:month:{month or now().strftime('%Y-%m')}"
    return {k.decode(): v.decode() for k, v in (await redis.hgetall(key)).items()}


def entries(table):
    found = {}
    for field, value in table.items():
        if field.startswith("a:"):
            actual, estimate, _ = value.split(":", 2)
            found[field[2:]] = int(estimate), int(actual) if actual else None
    return found


# Cases.

async def case_scripts(rng):
    for name, script in (("budget", valkey_budget._SCRIPT), ("split", valkey_allowance._SPLIT)):
        copy = (HERE.parent / f"src/scripts/{name}.lua").read_bytes()
        assert copy == script.encode(), name
        print(name, hashlib.sha1(copy).hexdigest(), len(copy), "bytes")


def random_scope(rng):
    alphabet = "ab:cZ09_- .\"\\/\t\n\x01\x7fé߿한😀\u2028"
    while not (text := "".join(rng.choices(alphabet, k=rng.randint(1, 12)))).strip():
        pass
    return text


async def case_wire(rng):
    """Every command is the same, byte for byte, but for two blocks in the budget script."""
    seen, missing = [], False
    python = valkey_budget._SCRIPT.encode()
    native = python
    for name, line in (("refusal", b"    if exceeded then return 'exceeded' end\n"),
                       ("day", b"if redis.call('PTTL', key) ~= -1 then return 'unavailable' end\n")):
        assert python.count(line) == 1
        native = native.replace(line, (HERE.parent / f"src/scripts/{name}.lua").read_bytes())

    def common(text):
        for own, reference in ((native, python), *[[hashlib.sha1(s).hexdigest().encode() for s in (native, python)]]):
            text = text.replace(b"$%d\r\n%b\r\n" % (len(own), own), b"$%d\r\n%b\r\n" % (len(reference), reference))
        return text

    async def serve(reader, writer):
        parser = hiredis.Reader()
        raw = b""
        try:
            while data := await reader.read(2**20):
                raw += data
                parser.feed(data)
                while (command := parser.gets()) is not False:
                    size = len(b"*%d\r\n" % len(command)) + sum(len(b"$%d\r\n" % len(p)) + len(p) + 2 for p in command)
                    text, raw = raw[:size], raw[size:]
                    if command[0] == b"CLIENT":
                        writer.write(b"+OK\r\n")
                        continue
                    seen.append(text)
                    writer.write(b"-NOSCRIPT x\r\n" if command[0] == b"EVALSHA" and missing else b"$2\r\nno\r\n")
        except ConnectionError:
            pass
        writer.close()

    server = await asyncio.start_server(serve, "127.0.0.1", 0)
    url = f"redis://127.0.0.1:{server.sockets[0].getsockname()[1]}"
    count = 0
    async with Peers() as peers:
        for _ in range(150):
            limits = []
            total = rng.choice((1, 2, 3, 8, 64))
            for size in (cut := rng.randint(0, total), total - cut):
                period = {}
                while len(period) < size:
                    period[random_scope(rng)] = rng.choice((0, 1, 999, _MAX, rng.randint(0, _MAX)))
                limits.append(period)
            namespace = random_scope(rng)
            for peer in peers:
                await peer.open("w", url, namespace, limits)
            for _ in range(12):
                day = date(1, 1, 1) + timedelta(rng.randrange(3_652_059)) if rng.random() < .3 else now().date()
                hold = hexed(label(day) + rng.choice((uuid4().hex, random_scope(rng)))), rng.choice((0, 7, _MAX))
                extra = {label(day) + uuid4().hex: rng.randint(0, 99) for _ in range(rng.choice((0, 1, 5, 200)))}
                command = rng.choice((
                    ("reserve", "w", *hold), ("settle", "w", *hold, "-"), ("settle", "w", *hold, rng.choice((0, 5, _MAX))),
                    ("inspect", "w", *hold), ("lookup", "w", *hold), ("snapshots", "w", day.isoformat()),
                    ("correlate", "w", *hold, hexed("openai"), hexed("req_" + uuid4().hex)),
                    ("split", "w", *hold, rng.randint(0, 9), caps(extra)),
                    (rng.choice(("provision", "seal")), "w", hexed(day.isoformat()[:7])),
                ))
                sent = []
                missing = rng.random() < .2
                for peer in peers:
                    seen.clear()
                    assert await outcome(peer(*command)) == "Unavailable"
                    # Python asks for a missing script twice before it sends the source.
                    sent.append([text for i, text in enumerate(seen) if i == 0 or text != seen[i - 1]])
                assert [*map(common, sent[0])] == sent[1] and len(sent[0]) == 1 + missing, (command, sent)
                count += len(sent[0])
    server.close()
    print(count, "commands identical")


async def case_urls(rng):
    """The same URLs, namespaces and request IDs are accepted, with the same meaning."""
    pieces = ["redis", "rediss", "unix", "REDIS", "http", "://", ":///", ":", "//", "/", "0", "1", "15", "007", "6379",
              "65536", "h", "Host.example", "127.0.0.1", "[::1]", "[fe80::1%25eth0]", "[", "]", "u", "p%40ss", "%zz", "%C3%A9",
              "%ff", "@", ":pw@", "u:pw@", "?", "?db=1", "#", "#x", " ", "\n", "\x7f", ";a", "x.sock", "é", "%2F", "."]
    fixed = [
        "redis://h", "redis://h/", "redis://h:1/2", "rediss://:pw@h:6380/0", "redis://u:p%40@h", "redis://u@h", "redis://@h",
        "redis://:@h", "unix:///tmp/x.sock", "unix:/tmp/x", "unix://u@/x", "unix:///a%20b", "redis://h:0", "redis://h:65535",
        "redis://a@b@h", "redis://h/1/", "redis://h//1", "redis://h?", "redis://h#", "redis://[::1]:1/3", "", "redis://",
        "redis://H%41", "redis://h:", "redis://h:+1", "redis://h/1?x=1", "unix:///a;b/c;d", "redis:h", "redis:/h",
    ]
    accepted = refused = 0
    stricter = Counter()
    async with Peer("rust") as rust:
        for i in range(12_000):
            if i < len(fixed):
                url = fixed[i]
            elif i % 2:
                url = rng.choice(("redis", "rediss", "unix")) + "://" + "".join(rng.choices(pieces, k=rng.randint(1, 6)))
            else:
                url = "".join(rng.choices(pieces, k=rng.randint(1, 8)))
            try:
                pool = valkey_policy.primary(environ={"FORGEBENCH_GATEWAY_VALKEY_URL": url}).connection_pool
                kw = pool.connection_kwargs
                kind = pool.connection_class.__name__
                port = kw.get("port", 6379)
                expected = (kind, kw.get("host") or kw.get("path"), port if "host" in kw else None,
                            kw.get("username"), kw.get("password"), kw.get("db", 0))
            except ValueError:
                expected = None
            reply = await rust("url", hexed(url))
            if expected is None:
                assert reply == "refused", (url, reply)
                refused += 1
                continue
            if reply == "refused":
                # Known and documented: hosts that are not ASCII, and databases beyond 64 bits.
                host = re.sub(r"^[^/]*//([^/]*@)?", "", url)
                why = "host" if not host.isascii() else "database" if expected[5] >= 2**64 else None
                assert why, (url, expected)
                stricter[why] += 1
                continue
            kind, place, port, *rest = expected
            shown = lambda value: "None" if value is None else f"Some({quote(value)})"
            address = (f"Unix({quote(place)})" if kind.startswith("Unix") else
                       f"Tcp {{ host: {quote(place)}, port: {port}, tls: {str(kind == 'SSLConnection').lower()} }}")
            assert reply == f"{address} {shown(rest[0])} {shown(rest[1])} {rest[2]}", (url, expected, reply)
            accepted += 1
        for _ in range(4000):
            text = "".join(rng.choices("aZ0_-:. é", k=rng.choice((1, 3, 128, 129))))
            try:
                expected = bool(valkey_policy.validate_namespace(text))
            except ValueError:
                expected = False
            assert await rust("namespace", hexed(text)) == str(expected).lower(), text
        for _ in range(4000):
            provider = rng.choice(("openai", "anthropic", "x"))
            alphabet = rng.choice(("0123456789abcdef", "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz", "0OIlAg"))
            text = rng.choice(("req_", "req_01")) + "".join(rng.choices(alphabet, k=rng.choice((21, 22, 32, 30))))
            text += rng.choice(("", "", "", "\n"))
            assert await rust("valid", hexed(provider), hexed(text)) == str(valid_id(provider, text)).lower(), text
    assert accepted > 500 and refused > 500
    print(accepted, "accepted alike,", refused, "refused alike, stricter:", dict(stricter))


def quote(text):
    """Rust's Debug for the characters used here."""
    out = text.replace("\\", "\\\\").replace('"', '\\"')
    return '"' + out.replace("\x7f", "\\u{7f}").replace("\n", "\\n") + '"'


async def case_twins(rng):
    """The same random operations on two ledgers, one per language, damage included."""
    seen = Counter()
    month = now().strftime("%Y-%m")
    limits = {"client:a": 900, "team:t": 1500}, {"client:a": 4000, "team:t": 5000}
    async with Server() as server, Peer("rust") as rust, Peer("python") as python:
        redis = server.redis
        for part in range(12):
            twins = [(rust, f"r{part}"), (python, f"p{part}")]
            for peer, namespace in twins:
                await peer.open("b", namespace=namespace, limits=limits)
                assert await peer("provision", "b", hexed(month)) == f"{namespace}:month:{month}"
            for step in range(500):
                day = now().date() - timedelta(rng.choice((0, 0, 0, 0, 1)))
                shape = rng.random()
                name = label(day) + str(rng.randrange(40))
                if shape < .03:
                    name = rng.choice(("", " ", "x" * 12, name[:11], name[:10] + "x", "2026-13:01:x", "2026-02:30:x", label() + " "))
                hold = hexed(name), rng.choice((0, 9, 9, 9, 200, _MAX + 1 if shape > .94 else 9))
                extra = {name + f"-{rng.choice((0, step))}-{i}": rng.choice((0, 3, 9)) for i in range(rng.choice((0, 1, 3)))}
                command = rng.choice((
                    ("reserve", "b", *hold), ("reserve", "b", *hold),
                    ("settle", "b", *hold, rng.choice(("-", 0, 5, 20, _MAX, _MAX + 1))),
                    ("inspect", "b", *hold), ("lookup", "b", *hold), ("snapshots", "b", day.isoformat()),
                    ("correlate", "b", *hold, hexed("openai"), hexed(f"req_{rng.randrange(60):032x}")),
                    ("split", "b", *hold, rng.choice((0, 5, 5, 300, _MAX)), caps(extra)),
                    ("report", "b", (day + timedelta(rng.choice((0, 0, 1)))).isoformat(),
                     names(rng.sample(("client:a", "team:t", "other"), 2)), names(rng.sample(("client:a", "team:t"), 1))),
                    (rng.choice(("provision", "seal")), "b", hexed(rng.choice((month, "2020-02", "2020-2", "x")))),
                ))
                if not name.strip():
                    continue  # Python refuses to build such a hold at all.
                results = []
                for peer, namespace in twins:
                    result = (await outcome(peer(*command))).replace(namespace + ":", "NS:")
                    results.append(result.split(" ", 1)[1] if command[0] == "report" and " " in result else result)
                assert results[0] == results[1], (command, results)
                seen[f"{command[0]} {results[0].split()[0] if results[0] in KNOWN else 'ok'}"] += 1
                if step > 350 and rng.random() < .04:
                    await damage(rng, redis, [f"{namespace}:month:{month}" for _, namespace in twins])
                if step % 10 == 0:
                    tables = [await ledger(redis, namespace) for _, namespace in twins]
                    for table, (_, namespace) in zip(tables, twins):
                        if "budget:month:v1" in table:
                            table["budget:month:v1"] = table["budget:month:v1"].replace(namespace + ":", "NS:")
                    assert tables[0] == tables[1]
    needed = {f"{op} {state}" for op, states in {
        "reserve": "ok Exceeded Conflict Unavailable Invalid", "settle": "ok Conflict Missing Overflow Unavailable Invalid",
        "inspect": "ok Missing Conflict", "lookup": "ok Missing", "correlate": "ok Missing", "split": "ok Conflict Missing",
        "snapshots": "ok Unavailable", "report": "ok Unavailable", "provision": "Exists Invalid Unavailable",
        "seal": "Unavailable Invalid"}.items() for state in states.split()}
    assert needed <= seen.keys(), needed - seen.keys()
    print(sum(seen.values()), "operations alike:", dict(sorted(seen.items())))


async def damage(rng, redis, keys):
    kind, pick = rng.randrange(6), rng.random()
    for key in keys:
        fields = sorted(f for f in await redis.hkeys(key) if f != b"budget:month:v1")
        if not fields:
            continue
        field = fields[int(pick * len(fields))]
        if kind == 0:
            await redis.expire(key, 1000)
        elif kind == 1:
            await redis.persist(key)
        elif kind == 2:
            await redis.hdel(key, field)
        elif kind == 3:
            await redis.hset(key, field, b"901:3:x" if field.startswith(b"s:") else b"7")
        elif kind == 4:
            await redis.hset(key, "budget:month:v1", b"3:9:" + key.encode())
        else:
            await redis.hset(key, "budget:month:v1", b"5:%d:" % await redis.hlen(key) + key.encode())


class Load:
    """Requests that reserve in one process and settle in another, and what is known of each."""

    def __init__(self, rng, limit=10**12):
        self.rng, self.limit = rng, limit
        self.rows = {}  # attempt: [estimate, actual, reserve, settle]
        self.days = set()
        self.crossed = []  # Reserved while the day ended.

    async def request(self, reserver, settler, hold_for=.02):
        rng = self.rng
        day = now().date()
        self.days.add(day)
        name, estimate = attempt(day), rng.choice((0, 5, 100, 900))
        row = self.rows[name] = [estimate, rng.randint(0, estimate), "lost", "none"]
        row[2] = await self.call(reserver, "reserve", "b", hexed(name), estimate)
        if now().date() != day:
            self.crossed.append(name)
        if row[2] == "true":
            await asyncio.sleep(rng.uniform(0, hold_for))
            row[3] = await self.call(settler, "settle", "b", hexed(name), estimate, row[1])

    @staticmethod
    async def call(peer, *args):
        try:
            return await peer(*args)
        except Killed:
            return "lost"
        except Refused as error:
            return "lost" if str(error) == "Unavailable" else str(error)

    async def run(self, seconds, pick, width=40, pause=0.0, hold_for=.02, until=None):
        end = time.monotonic() + seconds

        async def loop():
            while time.monotonic() < end and not (until and until.is_set()):
                await self.request(*pick(), hold_for=hold_for)
                if pause:
                    await asyncio.sleep(self.rng.uniform(0, pause))
        await asyncio.gather(*(loop() for _ in range(width)))

    async def reconcile(self, redis, finisher):
        """Check every logged outcome, resolve what is ambiguous, and compare all balances."""
        stored = {}
        for month in {d.strftime("%Y-%m") for d in self.days}:
            stored |= entries(await ledger(redis, month=month))
        assert stored.keys() <= self.rows.keys()
        count = Counter()
        for name, (estimate, actual, reserved, settled) in self.rows.items():
            entry = stored.get(name)
            count[f"{reserved}/{settled}"] += 1
            if reserved == "true":
                assert entry is not None and entry[0] == estimate, (name, entry)
                if settled == "ok":
                    assert entry[1] == actual, (name, entry, actual)
                else:
                    assert settled == "lost" and entry[1] in (None, actual), (name, entry, settled)
                    assert await finisher("settle", "b", hexed(name), estimate, actual) == "ok"
            else:
                assert reserved == "lost", (name, reserved)
                assert entry in (None, (estimate, None)), (name, entry)
                result = await outcome(finisher("settle", "b", hexed(name), estimate, 0))
                assert result == ("Missing" if entry is None else "ok"), result
        spent = Counter()
        for name, (_, actual, reserved, _) in self.rows.items():
            for period in (name[:7] + "-" + name[8:10], name[:7]):
                spent[period] += actual if reserved == "true" else 0
        await self.balances(redis, spent)
        return dict(count)

    async def balances(self, redis, spent):
        for day in self.days:
            table = await ledger(redis, month=day.strftime("%Y-%m"))
            assert table["budget:month:v1"].startswith("0:"), table["budget:month:v1"]
            for period in (day.isoformat(), day.strftime("%Y-%m")):
                for scope in SCOPES:
                    value = table.get(f"s:{period}:{scope}", f"{self.limit}:0:0")
                    assert value == f"{self.limit}:{spent[period]}:0", (period, scope, value, spent[period])


async def same_reports(peers, redis, days):
    for day in days:
        found = []
        for peer in peers:
            reply = await peer("report", "b", day.isoformat(), names(SCOPES), names(SCOPES))
            found.append(reply.split(" ", 1)[1])
            found.append(await peer("snapshots", "b", day.isoformat()))
        assert found[:2] == found[2:], found


async def case_mixed(rng):
    """Each settles the other's holds, while scripts are flushed and workers are killed."""
    async with Server() as server, Peers() as peers:
        redis = server.redis
        await peers.rust("provision", "b", hexed(now().strftime("%Y-%m")))
        load, kills, crossed = Load(rng), 0, Counter()
        extra = {}
        for language in ("rust", "python"):
            extra[language] = await Peer(language).__aenter__()
            await extra[language].open("b")

        def pick():
            pool = [*peers, *extra.values()]
            pair = rng.choice(pool), rng.choice(pool)
            crossed[f"{pair[0].language} to {pair[1].language}"] += 1
            return pair

        async def chaos():
            nonlocal kills
            for i in range(16):
                await asyncio.sleep(rng.uniform(.2, .8))
                await redis.script_flush()
                language = ("rust", "python")[i % 2]
                old = extra[language]
                old.kill()
                kills += 1
                fresh = await Peer(language).__aenter__()
                await fresh.open("b")
                extra[language] = fresh
                await old.__aexit__()
        await asyncio.gather(load.run(12, pick), chaos())
        count = await load.reconcile(redis, rng.choice((peers.rust, peers.python)))
        await same_reports(peers, redis, load.days)
        for peer in extra.values():
            await peer.__aexit__()
        assert count["lost/none"] + count.get("true/lost", 0) > 0
        print(len(load.rows), "requests,", kills, "kills,", dict(crossed), count)


class Proxy:
    """Cuts connections before, inside or after a command, and counts every command."""

    def __init__(self, rng, faults):
        self.rng, self.faults = rng, faults
        self.sent = Counter()
        self.allowed = Counter()
        self.cuts = Counter()
        self.noscript = 0

    async def __aenter__(self):
        self.server = await asyncio.start_server(self.serve, "127.0.0.1", 0)
        self.url = f"redis://127.0.0.1:{self.server.sockets[0].getsockname()[1]}"
        return self

    async def __aexit__(self, *_):
        self.server.close()

    async def serve(self, reader, writer):
        up_reader, up_writer = await asyncio.open_connection("127.0.0.1", PORT)
        order, mute = deque(), False

        def cut(kind):
            self.cuts[kind] += 1
            writer.transport.abort()
            up_writer.close()

        async def replies():
            nonlocal mute
            parser = hiredis.Reader()
            while data := await up_reader.read(65536):
                parser.feed(data)
                while (reply := parser.gets()) is not False:
                    name = order.popleft()
                    if isinstance(reply, hiredis.ReplyError) and str(reply).startswith("NOSCRIPT"):
                        self.allowed[name] += 1
                        self.noscript += 1
                if mute:
                    continue
                writer.write(data)

        task = asyncio.create_task(replies())
        parser, raw = hiredis.Reader(), b""
        try:
            while data := await reader.read(65536):
                raw += data
                parser.feed(data)
                while (command := parser.gets()) is not False:
                    size = len(b"*%d\r\n" % len(command)) + sum(len(b"$%d\r\n" % len(p)) + len(p) + 2 for p in command)
                    text, raw = raw[:size], raw[size:]
                    name = None
                    if command[0].startswith(b"EVAL") and command[7] in (b"reserve", b"settle"):
                        name = command[7].decode(), command[8].decode()
                        self.sent[name] += 1
                    roll = self.rng.random() if name else 1
                    if roll < self.faults:
                        return cut("before")
                    if roll < 2 * self.faults:
                        up_writer.write(text[:self.rng.randrange(len(text))])
                        await up_writer.drain()
                        return cut("inside")
                    if roll < 3 * self.faults:
                        mute = True  # The command runs and its reply is lost.
                    order.append(name)
                    up_writer.write(text)
                    if roll < 3 * self.faults:
                        await asyncio.sleep(.02)
                        return cut("after")
                    if roll < 3.1 * self.faults:
                        mute = True  # Only the two-second limit ends this one.
                        self.cuts["silent"] += 1
        except ConnectionError:
            pass
        finally:
            await asyncio.sleep(.05)
            task.cancel()
            writer.close()
            up_writer.close()


async def case_lost(rng):
    """Lost requests and replies: nothing is sent twice, except after NOSCRIPT."""
    async with Server() as server, Proxy(rng, .004) as proxy, Peers(url=proxy.url) as peers, Peer("rust") as direct:
        await direct.open("b")
        await direct("provision", "b", hexed(now().strftime("%Y-%m")))
        load = Load(rng)

        async def flush():
            for _ in range(20):
                await asyncio.sleep(.5)
                await server.redis.script_flush()
        await asyncio.gather(load.run(15, lambda: (rng.choice([*peers]), rng.choice([*peers]))), flush())
        extra = {name for name, n in proxy.sent.items() if n > 1 + proxy.allowed[name]}
        assert not extra, extra
        count = await load.reconcile(server.redis, direct)
        assert proxy.cuts.keys() == {"before", "inside", "after", "silent"} and proxy.noscript
        print(len(load.rows), "requests,", dict(proxy.cuts), "cuts,", proxy.noscript, "NOSCRIPT, 0 resent,", count)


async def case_frozen(rng):
    """A frozen primary fails requests within the limit, and is used again once it thaws."""
    async with Server() as server, Peers() as peers:
        await peers.python("provision", "b", hexed(now().strftime("%Y-%m")))
        load, slowest = Load(rng), 0.0

        def pick():
            return rng.choice([*peers]), rng.choice([*peers])
        for seconds in (1, 3, 5):
            await load.run(.5, pick)
            server.process.send_signal(signal.SIGSTOP)
            before = len(load.rows)

            async def one():
                nonlocal slowest
                start = time.monotonic()
                await load.request(*pick())
                if seconds > 1:
                    slowest = max(slowest, time.monotonic() - start)
            frozen = asyncio.gather(*(one() for _ in range(200)))
            await asyncio.sleep(seconds)
            server.process.send_signal(signal.SIGCONT)
            await frozen
            states = Counter(row[2] for row in list(load.rows.values())[before:])
            assert states == {"true" if seconds == 1 else "lost": 200}, states
            await asyncio.sleep(.2)
            await load.run(.5, pick)
        assert slowest < 2.6, slowest
        count = await load.reconcile(server.redis, peers.rust)
        print(len(load.rows), "requests, slowest failure", round(slowest, 2), "s,", count)


async def case_rollover(rng):
    """Day and month ends under load, with every clock shifted alike.

    The clocks jump only once everything runs, and each side of midnight lasts until enough has
    happened there. So a slow machine makes this longer, and never different.
    """
    if "CLOCK_OFFSET_FILE" not in os.environ:
        with tempfile.TemporaryDirectory() as folder:
            library = f"{folder}/clock.so"
            subprocess.run(["gcc", "-shared", "-fPIC", "-O2", "-o", library, HERE / "clock.c"], check=True)
            for number, (day, pooled) in enumerate(((date(2027, 1, 30), False), (date(2027, 1, 31), False), (date(2028, 2, 28), True))):
                env = os.environ | {"LD_PRELOAD": library, "CLOCK_OFFSET_FILE": f"{folder}/{number}", "ROLLOVER_POOLED": "1" * pooled}
                shift(env["CLOCK_OFFSET_FILE"], datetime(day.year, day.month, day.day, 12))
                done = await asyncio.create_subprocess_exec(
                    sys.executable, __file__, DRIVE, "rollover", str(rng.randrange(10**6)), env=env,
                )
                assert await done.wait() == 0
        return
    first, pooled = now().date(), bool(os.environ["ROLLOVER_POOLED"])
    second = first + timedelta(1)
    async with Server() as server, Peers(pooled=pooled) as peers, Peer("rust") as other:
        await other.open("b")
        for month in {first.strftime("%Y-%m"), second.strftime("%Y-%m")}:
            await other("provision", "b", hexed(month))
        load, done, tally = Load(rng), asyncio.Event(), {}
        if pooled:
            running = asyncio.create_task(pooled_load(load, peers, 10**6, until=done, local=tally))
        else:
            running = asyncio.create_task(load.run(10**6, lambda: (rng.choice([*peers]), rng.choice([*peers])), hold_for=.5, until=done))

        async def enough(day):
            """Both languages have admitted requests on this day, from allowances if those are on."""
            def seen():
                if pooled:
                    return all(tally.get(peer.language, {}).get(day, 0) >= 50 for peer in peers)
                return sum(row[3] == "ok" for name, row in load.rows.items() if name.startswith(label(day))) >= 200
            try:
                async with asyncio.timeout(240):  # Seconds on an idle machine.
                    while not seen():
                        assert not running.done(), running.result()
                        await asyncio.sleep(.02)
            except TimeoutError:
                raise AssertionError(f"Too few requests or allowances on {day}: {tally or len(load.rows)}") from None
        try:
            await enough(first)
            # Held on the first day and settled on the second, by the other language. Without
            # allowances, which must be over before the day is.
            sleepers = []
            for reserver, settler in ((peers.rust, peers.python), (peers.python, peers.rust)) if not pooled else ():
                for _ in range(10):
                    name = attempt(first)
                    load.rows[name] = [100, rng.randint(0, 100), "true", "ok"]
                    sleepers.append((settler, name))
                    assert await reserver("reserve", "b", hexed(name), 100) == "true"
            # Allowances stop 30 seconds before midnight, so they need a moment before that.
            shift(os.environ["CLOCK_OFFSET_FILE"], datetime(first.year, first.month, first.day, 23, 59, 28 if pooled else 58))
            while now().date() == first:
                await asyncio.sleep(.02)
            assert now().date() == second
            for settler, name in sleepers:
                assert await settler("settle", "b", hexed(name), 100, load.rows[name][1]) == "ok"
            await enough(second)
        finally:
            done.set()  # The load would never end, also after a failure.
        await running
        # The store refuses a reservation that arrives after the day in its ID. Nothing else may fail.
        crossed = [name for name in load.crossed if load.rows[name][2] == "lost"]
        failed = [name for name, row in load.rows.items() if row[2] == "lost" and name not in crossed]
        assert not failed, (len(failed), failed[:3])
        if pooled:
            for peer in peers:
                await peer("close", "b")
            await reconcile_pooled(load, server.redis, other)
        else:
            count = await load.reconcile(server.redis, other)
            assert count.keys() <= {"true/ok", "lost/none"}, count
        assert load.days == {first, second}
        await same_reports(peers, server.redis, load.days)
        for peer in peers if not pooled and first.month != second.month else ():
            month = first.strftime("%Y-%m")
            assert await peer("seal", "b", hexed(month)) == f"test:month:{month}"
            assert (await ledger(server.redis, month=month))["budget:month:v1"].startswith("sealed:")
            assert await outcome(peer("reserve", "b", hexed(attempt(first)), 1)) == "Unavailable"
        print(first, "to", now().isoformat(), len(load.rows), "requests,", len(crossed), "arrived a day late, allowances:", pooled)


def shift(path, moment):
    """Set every clock to this moment. In one step, because the clocks read the file all the time."""
    real = time.time() - int(Path(path).read_text() if Path(path).exists() else 0) * (os.environ.get("CLOCK_OFFSET_FILE") == path)
    Path(path + ".new").write_text(str(round(moment.replace(tzinfo=timezone.utc).timestamp() - real)))
    os.replace(path + ".new", path)


class Late(AssertionError):
    """A lost hold was found too late, or not at all."""


class Gateway:
    """A native gateway that says why it refuses. A client's caps are its own and its team's."""

    WINDOW = 6.0

    def __init__(self, peer, name, pooled=False, window=WINDOW):
        self.peer, self.name, self.pooled, self.window = peer, name, pooled, window

    async def open(self):
        url = hexed(f"redis://127.0.0.1:{PORT}")
        await self.peer("gateway", self.name, url, hexed(self.name), int(self.pooled), int(1000 * self.window))
        return self

    @staticmethod
    def caps(client, day=100, month=1000, team=200, team_month=2000):
        return f"{hexed('client:' + client)}/{day}/{month},{hexed('team:t')}/{team}/{team_month}"

    async def ask(self, client, estimate, **limits):
        """The attempt, or why there is none."""
        return await self.peer("ask", self.name, self.caps(client, **limits), estimate)

    async def hold(self, client, estimate, **limits):
        found = await self.ask(client, estimate, **limits)
        assert ":" in found, found
        return client, estimate, found, limits

    async def end(self, held, actual=0):
        client, estimate, name, limits = held
        assert await self.peer("end", self.name, self.caps(client, **limits), estimate, name, actual) == "ok"

    async def leave(self, held):
        client, estimate, name, limits = held
        assert await self.peer("leave", self.name, self.caps(client, **limits), estimate, name) == "ok"

    async def until(self, wanted, client, estimate, **limits):
        """How many windows pass until the answer changes to this one."""
        start = time.monotonic()
        while (found := await self.ask(client, estimate, **limits)) != wanted:
            assert found in ("own", "busy"), found
            if time.monotonic() - start > 4 * self.window:
                raise Late(found)
            # A question that is still open when a gateway looks makes that window find less. So ask seldom.
            await asyncio.sleep(self.window / 12)
        return round((time.monotonic() - start) / self.window, 1)


async def case_refusals(rng):
    """Every reason, with two native gateways and a frozen Python on one ledger."""
    if "CLOCK_OFFSET_FILE" in os.environ:
        return await refusals_at_midnight()
    daily, monthly = {"client:a": 100, "team:t": 200}, {"client:a": 1000, "team:t": 2000}
    async with Server() as server, Peer("rust") as one, Peer("rust") as two, Peer("python") as python:
        count = 0

        async def fresh(pooled, window=Gateway.WINDOW):
            """Two gateways and Python on an unused ledger."""
            nonlocal count
            count += 1
            space = f"r{count}"
            await python.open("b", namespace=space, limits=(daily, monthly))
            await python("provision", "b", hexed(now().strftime("%Y-%m")))
            return [await Gateway(peer, space, pooled, window).open() for peer in (one, two)]

        async def lost_holds(pooled, window):
            # A long request of a living gateway stays a running one. Those of a dead one and of
            # Python, which doesn't say what it runs, count as running for one or two windows.
            a, b = await fresh(pooled, window)
            limits = {"team": 300}
            await python.open("b", namespace=a.name, limits=({"client:a": 100, "team:t": 300}, monthly))
            long = await a.hold("d", 60, **limits)
            name = attempt()
            assert await python("reserve", "b", hexed(name), 60) == "true"
            async with Peer("rust") as third:
                await (await Gateway(third, a.name, window=window).open()).hold("c", 60, **limits)
                third.kill()
            assert await b.ask("a", 60, **limits) == "own" and await b.ask("c", 60, **limits) == "own"
            waited = await asyncio.gather(b.until("spent", "a", 60, **limits), a.until("spent", "c", 60, **limits))
            assert min(waited) > .9, waited
            if max(waited) > 2.6:
                raise Late(waited)
            assert await b.ask("d", 60, **limits) == "own" and await a.ask("d", 60, **limits) == "own"
            assert await python("settle", "b", hexed(name), 60, 5) == "ok"
            await b.end(await b.hold("a", 60, **limits))
            await a.end(long, 7)

            # The notes expire by themselves.
            notes = await server.redis.keys(f"{a.name}:waits:*")
            assert len(notes) == 2 and all([await server.redis.ttl(key) > 0 for key in notes]), notes

            # The ledger has nothing that Python doesn't know, and Python still works on it.
            table = await ledger(server.redis, a.name)
            assert {field[:2] for field in table} == {"bu", "a:", "s:"}, table
            assert await python("reserve", "b", hexed(name := attempt()), 10) == "true"
            assert await python("settle", "b", hexed(name), 10, 10) == "ok"
            await python("report", "b", now().date().isoformat(), names(daily), names(monthly))
            return waited

        for pooled in (False, True):
            a, b = await fresh(pooled)
            assert await a.ask("a", 101) == "large 100"
            await a.hold("a", 60)
            assert await a.ask("a", 60, team=250) == "Err(Unavailable)"  # Not the ledger's limit.
            assert [await g.ask("a", 60) for g in (a, b)] == ["own", "own"]
            assert await b.ask("a", 101) == "large 100"
            await b.hold("b", 60)

            # The team's money is in use. A client hears about its own requests if they are enough.
            a, b = await fresh(pooled)
            await a.hold("a", 80), await a.hold("b", 80)
            assert await b.ask("c", 60) == "busy"
            assert await b.ask("a", 60) == "own"
            await a.hold("a", 20)

            # An unknown cost is told apart at once, by every gateway.
            a, b = await fresh(pooled)
            lost = await a.hold("a", 60)
            assert await b.ask("a", 60) == "own"
            await a.leave(lost)
            assert [await g.ask("a", 60) for g in (a, b)] == ["spent", "spent"]
            fits = await b.hold("a", 40)
            assert [await g.ask("a", 40) for g in (a, b)] == ["own", "own"]
            await b.end(fits, 1)
            assert await a.ask("a", 40) == "spent"
            # An operator settles it with Python, and it fits again.
            assert await python("settle", "b", hexed(lost[2]), 60, 0) == "ok"
            await a.end(await a.hold("a", 99))

            # The client's day is spent for good, whatever the team does.
            a, b = await fresh(pooled)
            await a.end(await a.hold("a", 90), 90)
            await b.hold("b", 100)
            assert await a.ask("a", 20) == "spent"

            # A look that meets an open question, or that comes late by more than four sixtieths of the
            # window, delays the find by a window. Here chance or a busy machine can do it, so being late
            # must repeat with longer windows.
            for window in (6.0, 12.0, 24.0):
                try:
                    waited = await lost_holds(pooled, window)
                    break
                except Late as error:
                    if window == 24.0:
                        raise
                    print("again with a longer window:", error)
            print("allowances:", pooled, "windows until lost holds were seen:", waited)
        await refusals_race(server.redis, await fresh(False), python)
    with tempfile.TemporaryDirectory() as folder:
        library, offset = f"{folder}/clock.so", f"{folder}/offset"
        subprocess.run(["gcc", "-shared", "-fPIC", "-O2", "-o", library, HERE / "clock.c"], check=True)
        for start in (datetime(2027, 1, 30, 23, 59, 56), datetime(2027, 1, 31, 23, 59, 56)):
            Path(offset).write_text(str(int(start.replace(tzinfo=timezone.utc).timestamp() - time.time())))
            env = os.environ | {"LD_PRELOAD": library, "CLOCK_OFFSET_FILE": offset}
            done = await asyncio.create_subprocess_exec(sys.executable, __file__, DRIVE, "refusals", env=env)
            assert await done.wait() == 0


async def refusals_race(redis, gateways, python):
    """While money is only in use, nobody may hear that it is spent. Python takes part."""
    heard, done = Counter(), 0

    async def call(n):
        nonlocal done
        while True:
            if n % 5 == 0:
                name = attempt()
                found = await outcome(python("reserve", "b", hexed(name), 60))
                if found == "true":
                    await asyncio.sleep(.005)
                    await python("settle", "b", hexed(name), 60, 1)
                    break
            else:
                gateway = gateways[n % 2]
                found = await gateway.ask("a", 60)
                if ":" in found:
                    await asyncio.sleep(.005)
                    await gateway.end(("a", 60, found, {}), 1)
                    break
            heard[found] += 1
            assert found in ("own", "Exceeded"), found
            await asyncio.sleep(.01)
        done += 1
    await asyncio.gather(*(call(n) for n in range(40)))
    table = await ledger(redis, gateways[0].name)
    assert table[f"s:{now().date()}:client:a"] == "100:40:0", table
    print("race:", done, "calls,", dict(heard))


async def refusals_at_midnight():
    start, one = now(), Peer("rust")
    async with Server(), one:
        a = await Gateway(one, "g").open()
        await one.open("b", namespace="g")
        for month in {start.strftime("%Y-%m"), (start + timedelta(1)).strftime("%Y-%m")}:
            await one("provision", "b", hexed(month))
        limits = {"day": 100, "month": 150, "team": 1000}
        lost, running = await a.hold("a", 60, **limits), await a.hold("b", 100, **limits)
        await a.leave(lost)
        assert await a.ask("a", 60, **limits) == "spent" and await a.ask("b", 60, **limits) == "own"
        while now().date() == start.date():
            await asyncio.sleep(.05)
        if now().month == start.month:
            # A new day, but the month still knows both.
            assert await a.ask("a", 100, **limits) == "spent" and await a.ask("b", 60, **limits) == "own"
            await a.end(await a.hold("a", 90, **limits), 0)
        else:
            await a.end(await a.hold("a", 100, **limits), 0)
            await a.end(await a.hold("b", 100, **limits), 0)
            # An operator settles the rest of the old month and closes it with Python's tools.
            async with Peer("python") as python:
                old = {"client:a": 100, "team:t": 1000}, {"client:a": 150, "team:t": 2000}
                await python.open("b", namespace="g", limits=old)
                assert await python("settle", "b", hexed(lost[2]), 60, 2) == "ok"
                await a.end(running, 3)
                assert await python("seal", "b", hexed(start.strftime("%Y-%m"))) == f"g:month:{start:%Y-%m}"
        await a.end(running, 3)
        await a.end(await a.hold("b", 100, **limits), 0)
        print("refusals from", start.isoformat(), "to", now().isoformat())


async def pooled_load(load, peers, seconds, dead=(), until=None, local=None):
    """Allowances live in one process, so each request stays in the one that admitted it."""
    rng, local = load.rng, {} if local is None else local

    async def request(peer):
        day = now().date()
        load.days.add(day)
        name, estimate = attempt(day), rng.choice((5, 100, 100, 900))
        actual = rng.randint(0, 2 * estimate) if rng.random() < .1 else rng.randint(0, estimate)
        row = load.rows[name] = [estimate, None if rng.random() < .01 else actual, "lost", "none", peer]
        reply = await load.call(peer, "reserve", "b", hexed(name), estimate)
        row[2], _, held = reply.partition(" ")
        if now().date() != day:
            load.crossed.append(name)
        if row[2] == "true":
            if held == "true":
                local.setdefault(peer.language, {}).setdefault(day, 0)
                local[peer.language][day] += 1
            await asyncio.sleep(rng.choice((.001, .02, .1, rng.uniform(0, 8) if rng.random() < .1 else .01)))
            row[3] = await load.call(peer, "settle", "b", hexed(name), estimate, "-" if row[1] is None else row[1])

    async def loop(peer):
        end = time.monotonic() + seconds
        while time.monotonic() < end and not peer.dead and not (until and until.is_set()):
            await request(peer)
            await asyncio.sleep(rng.uniform(0, .03))
    await asyncio.gather(*(loop(peer) for peer in peers for _ in range(20)))
    return local


async def reconcile_pooled(load, redis, finisher, killed=()):
    """Exact without kills. With kills, everything spent is still committed or held."""
    stored = {}
    for month in {d.strftime("%Y-%m") for d in load.days}:
        stored |= entries(await ledger(redis, month=month))
    spent, count = Counter(), Counter()
    for name, (estimate, actual, reserved, settled, peer) in load.rows.items():
        entry = stored.get(name)
        periods = name[:7] + "-" + name[8:10], name[:7]
        if reserved in ("true", "lost") and peer in killed and entry is None:
            for period in periods:  # Inside a lost allowance, or never held.
                spent[period] += (actual if settled == "ok" and actual is not None else 0) if reserved == "true" else 0
            count["in a killed worker"] += 1
            continue
        if reserved != "true":
            assert reserved in ("lost", "Exceeded"), reserved
            assert entry is None or peer in killed, (name, entry)
            if entry is not None:
                assert await finisher("settle", "b", hexed(name), estimate, 0) == "ok"
            continue
        if actual is None:
            assert entry == (estimate, None), (name, entry)
            assert await finisher("settle", "b", hexed(name), estimate, 0) == "ok"
            count["unknown"] += 1
            continue
        for period in periods:
            spent[period] += actual
        if entry is None:
            count["pooled"] += 1
        elif entry[1] is None:
            assert peer in killed, (name, entry)
            assert await finisher("settle", "b", hexed(name), estimate, actual) == "ok"
        else:
            assert entry == (estimate, actual), (name, entry, actual)
            count["own record"] += 1
    lost = {k: v for k, v in stored.items() if k[11:].startswith(TAG) and v[1] is None}
    count["allowances"] = sum(k[11:].startswith(TAG) for k in stored)
    assert not lost or killed, lost
    if not killed:
        await load.balances(redis, spent)
        return dict(count)
    count["allowances left"] = len(lost)
    for day in load.days:
        table = await ledger(redis, month=day.strftime("%Y-%m"))
        for period in (day.isoformat(), day.strftime("%Y-%m")):
            for scope in SCOPES:
                limit, committed, held = map(int, table[f"s:{period}:{scope}"].split(":"))
                assert committed <= spent[period] <= committed + held, (committed, spent[period], held)
                assert held == sum(v[0] for v in lost.values())
    return dict(count)


async def case_allowances(rng):
    """Python and Rust allowances on one ledger, first clean, then with kills and a frozen primary."""
    if 86400 - time.time() % 86400 < 90:
        await asyncio.sleep(95)  # Allowances pause around midnight.
    for chaos in (False, True):
        async with Server() as server, Peers(pooled=True) as peers, Peer("python") as other:
            await other.open("b")
            await other("provision", "b", hexed(now().strftime("%Y-%m")))
            load, killed = Load(rng), []
            more = []
            for language in ("rust", "python") if chaos else ():
                more.append(await Peer(language).__aenter__())
                await more[-1].open("b", pooled=True)

            async def trouble():
                if not chaos:
                    return
                await asyncio.sleep(3)
                await server.redis.script_flush()
                for peer in more:
                    await asyncio.sleep(rng.uniform(.5, 1.5))
                    peer.kill()
                    killed.append(peer)
            tally, _ = await asyncio.gather(pooled_load(load, [*peers, *more], 12), trouble())
            for peer in peers:
                await peer("close", "b")
            count = await reconcile_pooled(load, server.redis, other, killed)
            assert tally.keys() == {"rust", "python"}
            calls = {k: v["calls"] for k, v in (await server.redis.info("commandstats")).items() if "eval" in k}
            print("kills" if chaos else "clean", len(load.rows), "requests,", count, "script calls", calls)
            for peer in more:
                await peer.__aexit__()


async def case_overrun(rng):
    """The former gap: an overrun with no money left must show in the ledger at once."""
    if 86400 - time.time() % 86400 < 90:
        await asyncio.sleep(95)
    limit = 1_000_000
    limits = ({s: limit for s in SCOPES},) * 2
    for unknown_first in (False, True):
        async with Server() as server, Peer("rust") as rust, Peer("python") as python:
            await rust.open("b", pooled=True, limits=limits)
            await python.open("b", limits=limits)
            await rust("provision", "b", hexed(now().strftime("%Y-%m")))

            async def admit(estimate=10):
                name = hexed(attempt()), estimate
                return name, await rust("reserve", "b", *name)
            for _ in range(200):
                (name, held), = [await admit()]
                if held == "true true":
                    break
                await rust("settle", "b", *name, 10)
                await asyncio.sleep(.005)
            over = name
            lost, held = await admit()
            assert held == "true true", held
            left = int((await python("snapshots", "b", now().date().isoformat())).split()[0].split(":")[3])
            assert await python("reserve", "b", hexed(attempt()), left) == "true"
            steps = [(over, 5000), (lost, "-")]
            for item, actual in reversed(steps) if unknown_first else steps:
                assert await rust("settle", "b", *item, actual) == "ok"
            await asyncio.sleep(.1)
            table = entries(await ledger(server.redis))
            assert table[unhex(lost[0])] == (10, None)
            shown = int((await python("snapshots", "b", now().date().isoformat())).split()[0].split(":")[3])
            assert shown < 0, shown
            assert await outcome(python("reserve", "b", hexed(attempt()), 1)) == "Exceeded"
            print("unknown first" if unknown_first else "overrun first", "remaining", shown)


async def case_transports(rng):
    """TLS, passwords, users, database numbers and Unix sockets, and everything that must fail."""
    with tempfile.TemporaryDirectory() as folder:
        run = lambda *args: subprocess.run(["openssl", *args], cwd=folder, check=True, capture_output=True)
        for name in ("ca", "stranger"):
            run("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", f"{name}.key", "-out", f"{name}.pem",
                "-days", "30", "-subj", f"/CN={name}", "-addext", "keyUsage=critical,keyCertSign")
        run("req", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key", "-out", "server.csr", "-subj", "/CN=x")
        Path(folder, "ext").write_text("subjectAltName=DNS:localhost\n")
        run("x509", "-req", "-in", "server.csr", "-CA", "ca.pem", "-CAkey", "ca.key", "-CAcreateserial", "-days", "30",
            "-extfile", "ext", "-out", "server.pem")
        tls, socket = PORT + 1, f"{folder}/v.sock"
        options = ["--tls-port", str(tls), "--tls-cert-file", f"{folder}/server.pem", "--tls-key-file", f"{folder}/server.key",
                   "--tls-ca-cert-file", f"{folder}/ca.pem", "--tls-auth-clients", "no", "--unixsocket", socket]
        trusted = {"SSL_CERT_FILE": f"{folder}/ca.pem"}
        month = now().strftime("%Y-%m")
        async with Server(*options) as server, Peers(env=trusted) as peers, \
                Peer("rust", {"SSL_CERT_FILE": f"{folder}/stranger.pem"}) as stranger:
            redis = server.redis
            await redis.acl_setuser("bob", enabled=True, passwords=["+p@ss:w/rd"], keys=["*"], commands=["+@all"])

            async def works(url, database, options={}):
                await redis.execute_command("FLUSHALL")
                for i, peer in enumerate(peers):
                    await peer.open("t", url)
                    result = await outcome(peer("provision", "t", hexed(month)))
                    assert result == ("Exists" if i else f"test:month:{month}"), (url, result)
                a, b = hexed(attempt()), hexed(attempt())
                await asyncio.gather(peers.rust("reserve", "t", a, 5), peers.python("reserve", "t", b, 6))
                await asyncio.gather(peers.python("settle", "t", a, 5, 5), peers.rust("settle", "t", b, 6, 6))
                assert await redis.info("keyspace") and f"db{database}" in await redis.info("keyspace"), url
                assert (await peers.rust("snapshots", "t", now().date().isoformat())).startswith("1000000000000:11:0:")

            async def fails(peer, url):
                await peer.open("t", url)
                start = time.monotonic()
                assert await outcome(peer("reserve", "t", hexed(attempt()), 1)) == "Unavailable", url
                assert time.monotonic() - start < 2.6

            user = "bob:p%40ss%3Aw%2Frd@"
            await works(f"redis://127.0.0.1:{PORT}/5", 5)
            await works(f"redis://{user}127.0.0.1:{PORT}/3", 3)
            await works(f"rediss://localhost:{tls}", 0)
            await works(f"rediss://{user}localhost:{tls}/9", 9)
            await works(f"unix://{socket}", 0)
            await fails(peers.rust, f"redis://bob:wrong@127.0.0.1:{PORT}")
            await fails(peers.rust, f"redis://127.0.0.1:{PORT}/99")
            await fails(peers.rust, f"redis://127.0.0.1:{tls}")
            await fails(peers.rust, f"rediss://localhost:{PORT}")
            await fails(peers.rust, f"unix://{folder}/missing.sock")
            await fails(stranger, f"rediss://localhost:{tls}")
            # The certificate names localhost only. redis-py 5.2 does not check this.
            await fails(peers.rust, f"rediss://127.0.0.1:{tls}")
            await redis.config_set("requirepass", "s3cret")
            redis = server.redis = Redis(port=PORT, password="s3cret")
            await works(f"rediss://:s3cret@localhost:{tls}/2", 2)
            await fails(peers.rust, f"rediss://localhost:{tls}/2")
            # A lost connection under TLS load, and large writes.
            url = f"rediss://:s3cret@localhost:{tls}"
            await redis.execute_command("FLUSHALL")
            for peer in peers:
                await peer.open("b", url)
            await peers.rust("provision", "b", hexed(month))
            load = Load(rng)

            async def cut():
                for _ in range(8):
                    await asyncio.sleep(.5)
                    await redis.execute_command("CLIENT", "KILL", "TYPE", "normal", "SKIPME", "yes")
            await asyncio.gather(load.run(5, lambda: (rng.choice([*peers]), rng.choice([*peers])), width=200), cut())
            count = await load.reconcile(redis, peers.rust)
            print("5 ways in, 8 refused,", len(load.rows), "requests over TLS with 8 cuts,", count)


if __name__ == "__main__":
    DRIVE, case, *rest = sys.argv[1:]
    if case == "worker":
        asyncio.run(PythonWorker().main())
    else:
        seed = int(rest[0]) if rest else random.randrange(10**6)
        print(case, "seed", seed, flush=True)
        async def main():
            try:
                # This one waits for things to happen, however slow the machine is.
                async with asyncio.timeout(900 if case == "rollover" else 100):
                    await globals()["case_" + case](random.Random(seed))
            except TimeoutError:
                sys.exit("Timed out")

        asyncio.run(main())
