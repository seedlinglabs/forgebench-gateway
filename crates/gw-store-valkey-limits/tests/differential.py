"""Compare the Rust stores with the Python gateway on a real valkey-server.

    python3 differential.py DRIVER text|config|minutes|slots|replay|memory|load|crash

Schedules run twice. In namespace X each step goes to Python or Rust at random, and either
side finishes what the other began. In namespace Y Python does everything. Every answer and
the stored state must agree. SEED and SCALE (default 0.4) come from the environment.
"""

import asyncio
import json
import math
import os
import random
import resource
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
from collections import Counter
from hashlib import sha256
from pathlib import Path

from redis.asyncio import Redis

from forgebench_gateway.gateway_core import (
    idempotency, valkey_idempotency, valkey_rate_limit, valkey_slots,
)
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.errors import GatewayError, LimitExceeded
from forgebench_gateway.gateway_core.idempotency import Conflict, LocalIdempotencyStore, Replay
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter
from forgebench_gateway.gateway_core.valkey_idempotency import StorageError, ValkeyClaim, ValkeyIdempotencyStore
from forgebench_gateway.gateway_core.valkey_rate_limit import ValkeyMinutes, _Receipt
from forgebench_gateway.gateway_core.valkey_slots import ValkeySlots
from forgebench_gateway.standalone_concurrency import ConcurrencyLimits

HERE = Path(__file__).parent
SEED = int(os.environ.get("SEED", time.time_ns() % 10**9))
SCALE = float(os.environ.get("SCALE", 0.4))
rng = random.Random(SEED)
UNAVAILABLE = {"error": "Unavailable"}
REFUSED = {"error": "Config"}


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class Server:
    def __init__(self, durable=False):
        self.port, self.durable = free_port(), durable
        self.dir = tempfile.TemporaryDirectory()
        self.start()

    def start(self):
        save = ["--appendonly", "yes", "--appendfsync", "always"] if self.durable else []
        self.process = subprocess.Popen(
            ["valkey-server", "--port", str(self.port), "--dir", self.dir.name, "--save", "", *save,
             "--maxmemory-policy", "noeviction", "--logfile", "server.log"])
        for _ in range(500):
            try:
                with socket.create_connection(("127.0.0.1", self.port), 1) as s:
                    s.sendall(b"PING\r\n")
                    if s.recv(5) == b"+PONG":
                        return
            except OSError:
                pass
            time.sleep(0.01)
        raise RuntimeError("valkey-server did not start")

    def kill(self):
        self.process.kill()
        self.process.wait()


class Rust:
    def __init__(self, driver, port):
        self.process = subprocess.Popen([driver, f"127.0.0.1:{port}"], stdin=subprocess.PIPE,
                                        stdout=subprocess.PIPE, text=True, encoding="utf-8")

    def __call__(self, op, **fields):
        self.process.stdin.write(json.dumps({"op": op, **fields}) + "\n")
        self.process.stdin.flush()
        return json.loads(self.process.stdout.readline())


def same(a, b, *context):
    if a != b:
        raise AssertionError(f"seed {SEED}\nleft  {a!r}\nright {b!r}\n{context!r}")


# --- text ---------------------------------------------------------------------------------

ODD_TEXT = ["", "a", "é", "\x7f", "\x00\x1f", '"\\/', "\n\r\t\b\f", "\u2028", "\ud7ff", "\uffff", "😀", "𐀀z", "{}"]
ODD_NUMBERS = [
    "0", "-0", "-0.0", "0.0", "0e5", "1e16", "1E15", "1e-4", "0.0001", "0.00001", "1e-05", "1.0", "1e0", "1E+2",
    "123456789012345678", "1" * 400, "-" + "9" * 60, "5e-324", "2.2250738585072014e-308",
    "1.7976931348623157e308", "9007199254740993.0", "9999999999999998.0", "99999999999999990.0", "1e22", "1e23",
    "5.684341886080801e-14", "5.684341886080802e-14", "0.1", "0.30000000000000004", "1e-7", "1.5e300", "4.35",
]


def number():
    kind = rng.randrange(6)
    if kind == 0:
        return rng.choice(ODD_NUMBERS)
    if kind == 1:
        return str(rng.randrange(-10**rng.randrange(1, 40), 10**rng.randrange(1, 40)))
    if kind == 2:  # Any finite double.
        value = struct.unpack("d", rng.randbytes(8))[0]
        return repr(value) if math.isfinite(value) else "0"
    if kind == 3:  # Powers of two have uneven neighbours.
        return repr(math.ldexp(1, rng.randrange(-1074, 1024)))
    if kind == 4:
        return f"{rng.randrange(10**6)}.{rng.randrange(10**rng.randrange(1, 25))}"
    return f"{rng.uniform(-10, 10):.{rng.randrange(1, 20)}}".replace("e", rng.choice("eE")) + rng.choice(["", "e3", "E-9"]) \
        if rng.random() < 0.5 else f"{rng.randrange(1, 10)}e{rng.randrange(-320, 308)}"


def text():
    if rng.random() < 0.3:
        return rng.choice(ODD_TEXT)
    top = rng.choice([0x7f, 0x250, 0xd7ff, 0x10ffff])
    chars = (rng.randrange(top + 1) for _ in range(rng.randrange(8)))
    return "".join(chr(c) for c in chars if not 0xd800 <= c < 0xe000)


def json_text(depth=0):
    """A JSON source text and the driver's form of the same value."""
    kind = rng.randrange(8 if depth < 4 else 5)
    if kind < 2:
        n = number()
        try:
            json.loads(n)
        except ValueError:
            n = "7.25"
        return n, {"n": n}
    if kind < 4:
        t = text()
        return json.dumps(t, ensure_ascii=rng.random() < 0.5), t
    if kind == 4:
        return rng.choice([("null", None), ("true", True), ("false", False)])
    items = [json_text(depth + 1) for _ in range(rng.randrange(5))]
    if kind == 5:
        return "[" + ",".join(s for s, _ in items) + "]", [v for _, v in items]
    names = list({text() for _ in items})
    pairs = list(zip(names, items))
    source = "{" + ",".join(json.dumps(k) + ":" + s for k, (s, _) in pairs) + "}"
    return source, {"o": [[k, v] for k, (_, v) in pairs]}


async def check_text(driver, server):
    for name, script in (
        ("minutes", valkey_rate_limit._SCRIPT), ("slots", valkey_slots._SCRIPT),
        ("replay", valkey_idempotency._SCRIPT), ("replay_inspect", valkey_idempotency._INSPECT_SCRIPT),
    ):
        same((HERE / f"../src/scripts/{name}.lua").read_bytes(), script.encode(), name)
    rust = Rust(driver, server.port)
    values = [(n, {"n": n}) for n in [*ODD_NUMBERS, "1e999", "-1e999"]] + [(json.dumps(t), t) for t in ODD_TEXT]
    values += [(json.dumps(chr(c)), chr(c)) for c in range(0x3000)]
    values += [(n, {"n": n}) for n in (repr(math.ldexp(1, e)) for e in range(-1074, 1024))]
    fixed = len(values)
    values += [json_text() for _ in range(int(100_000 * SCALE))]
    for start in range(0, len(values), 500):
        batch = values[start:start + 500]
        for (source, _), got in zip(batch, rust("dumps", values=[v for _, v in batch]), strict=True):
            try:
                want = json.dumps(json.loads(source), allow_nan=False, sort_keys=True, separators=(",", ":"))
            except ValueError:
                want = None
            same(got, want, source)
    print(f"text: 4 scripts, {fixed} fixed and {len(values) - fixed} random values")


# --- configuration ------------------------------------------------------------------------

NAMES = ["a", "b", "ü", 'q"\\', "😀", "Z", "a b", "\ue000"]
BLANK = ["", " ", "\x1c", "\u3000", "\x85", "\u200b"]


def name(bad=0.0):
    return rng.choice(BLANK) if rng.random() < bad else rng.choice(NAMES)


def bound(bad=0.0):
    return None if rng.random() < 0.3 else 0 if rng.random() < bad else rng.choice([1, 2, 3, 5, 40, 200, 2**40])


def bounds(bad=0.0):
    return [bound(bad), bound(bad)]


def minute_config(bad=0.0):
    clients = {name(bad): bounds(bad) for _ in range(rng.randrange(4))}
    teams = {name(bad): bounds(bad) for _ in range(rng.randrange(3))}
    aliases = ["m", "ñ"]

    def scoped(owners):
        owners = [*owners, *(["nobody"] if rng.random() < bad else [])]
        return {(rng.choice(owners), name(bad) if rng.random() < bad else rng.choice(aliases)): bounds(bad)
                for _ in range(rng.randrange(3)) if owners}

    owners = [*teams, *(["nobody"] if rng.random() < bad else [])]
    members = {name(): rng.choice(owners) for _ in range(rng.randrange(4 if bad else 1, 7)) if owners}
    return clients, scoped(clients), teams, scoped(teams), members


def rust_minutes(config, ns):
    clients, models, teams, team_models, members = config
    pairs = lambda d: [[k, v] for k, v in d.items()]
    return dict(ns=ns, clients=pairs(clients) or None, client_models=pairs(models), teams=pairs(teams),
                team_models=pairs(team_models), membership=pairs(members))


def python_minutes(client, config, ns):
    clients, models, teams, team_models, members = config
    limiters = lambda d: {k: MinuteLimiter(rpm=r, tpm=t) for k, (r, t) in d.items()}
    return ValkeyMinutes(client, ns, limiters(clients), limiters(models), teams=limiters(teams),
                         membership=members, team_model_limits=limiters(team_models))


def slot_config(bad=0.0):
    def cap():
        return rng.choice([0, 2**32, 2**32 - 1]) if rng.random() < bad else rng.randrange(1, 5)

    clients = {name(bad): cap() for _ in range(rng.randrange(4))} if rng.random() < 0.8 else None
    teams = {name(bad): cap() for _ in range(rng.randrange(1, 3))} if clients is None or rng.random() < 0.6 else None
    owners = [*(teams or {}), *(["nobody"] if rng.random() < bad else [])]
    members = {name(): rng.choice(owners) for _ in range(rng.randrange(7)) if owners}
    return clients, teams, members


def rust_slots(config, ns):
    clients, teams, members = config
    pairs = lambda d: None if d is None else [[k, v] for k, v in d.items()]
    return dict(ns=ns, clients=pairs(clients), teams=pairs(teams), membership=pairs(members))


def python_slots(config, store):
    clients, teams, members = config
    limits = ConcurrencyLimits(clients=clients, teams=teams, membership=members, directory=None, store=store)
    limits.bind_policy()
    return limits


async def check_config(driver, server):
    rust, client = Rust(driver, server.port), Redis(port=server.port)
    accepted = Counter()
    rounds = int(4000 * SCALE)
    for _ in range(rounds):
        bad = rng.choice([0, 0.1])
        ns = rng.choice(BLANK) if rng.random() < bad else rng.choice(["ns", "{x}", "é:"])
        config = minute_config(bad)
        try:
            want = python_minutes(client, config, ns)._policy
        except ValueError:
            want = REFUSED
        same(rust("minutes", **rust_minutes(config, ns)), want, config, ns)
        accepted["minutes"] += want is not REFUSED
        config = slot_config(bad)
        try:
            want = python_slots(config, ValkeySlots(client, ns))._store._policy
        except ValueError:
            want = REFUSED
        same(rust("slots", **rust_slots(config, ns)), want, config, ns)
        accepted["slots"] += want is not REFUSED
        entries, size = rng.choice([0, 1, 2**32 - 1]), rng.choice([0, 1, 2**53 - 1, 2**53])
        try:
            want = ValkeyIdempotencyStore(client, ns, max_entries=entries, max_replay_bytes=size) and "ok"
        except ValueError:
            want = REFUSED
        same(rust("replay", ns=ns, entries=entries, bytes=size), want, ns, entries, size)
        accepted["replay"] += want == "ok"
    print(f"config: {rounds} of each kind, accepted {dict(accepted)}")


# --- schedules ----------------------------------------------------------------------------

class Restart(Exception):
    """The server's second changed inside one step, so X and Y may fairly differ."""


class Twin:
    """One round: a store pair, a clock guard and ID translation between X and Y."""

    def __init__(self, client, rust, ns):
        self.client, self.rust, self.x, self.y = client, rust, ns + "x", ns + "y"
        self.steps = Counter()

    async def step(self, action, *args):
        second, micros = await self.client.time()
        if micros > 950_000:
            await asyncio.sleep((1_000_100 - micros) / 1e6)
            second += 1
        failure = None
        try:
            await action(*args)
        except AssertionError as exc:
            failure = exc
        if (await self.client.time())[0] != second:
            raise Restart
        if failure:
            raise failure


async def rounds(count, play):
    done = restarts = 0
    steps = Counter()
    while done < count:
        try:
            steps += await play(done + restarts)
            done += 1
        except Restart:
            restarts += 1
            if restarts > 5 * count + 20:
                raise
    return f"{done} rounds, {steps.total()} steps ({dict(steps)}), {restarts} rounds restarted at a clock edge"


def minute_args(key):
    return "\n".join([key.field, *(str(p) if p is not None else "" for s in key.scopes for p in s)])


def receipt_of(value):
    field, *parts = value.split("\n")
    limit = lambda s: int(s) if s else None
    return _Receipt(field, tuple((parts[i], limit(parts[i + 1]), limit(parts[i + 2])) for i in range(0, len(parts), 3)))


async def python_reserve(store, op, client, alias, tokens):
    usage = []
    try:
        scopes = store._scopes(client, alias)
        if all(s[1:] == (None, None) for s in scopes):
            return {"held": True, "receipt": None, "windows": [[r, t, 0, 0] for _, r, t in scopes]}
        key = _Receipt("r:" + valkey_rate_limit.uuid4().hex, scopes)
        decision = await store._admit(op, key, tokens, usage)
    except GatewayError as exc:
        return {"error": "Missing"} if exc.status_code == 403 else UNAVAILABLE
    if decision.accepted:
        return {"held": True, "receipt": minute_args(key), "windows": [list(w) for w in usage]}
    return {"held": False, "retry": decision.retry_after, "windows": [list(w) for w in usage]}


async def python_change(store, op, receipt, tokens):
    try:
        if op == "settle":
            await store.settle(receipt_of(receipt), tokens)
        else:
            await store._change(op, receipt_of(receipt))
        return "ok"
    except GatewayError:
        return UNAVAILABLE


async def check_minutes(driver, server):
    rust, client = Rust(driver, server.port), Redis(port=server.port)

    async def play(number):
        while True:
            config = minute_config()
            if config[0] or config[2]:
                break
        twin = Twin(client, rust, f"m{number}")
        x, y = python_minutes(client, config, twin.x), python_minutes(client, config, twin.y)
        same(rust("minutes", **rust_minutes(config, twin.x)), x._policy)
        receipts = []  # (X, Y)

        async def state(store):
            side = store is y
            names = {pair[side].split("\n")[0]: str(i) for i, pair in enumerate(receipts)}
            result = []
            for key in store._keys:
                fields = {k.decode(): v.decode() for k, v in (await client.hgetall(key)).items()}
                result.append(({names.get(k, k): v for k, v in fields.items()}, await client.expiretime(key)))
            return result

        async def one():
            op = rng.choices(["hold", "admit", "commit", "release", "rollback", "settle", "minute"],
                             [30, 10, 18, 8, 5, 14, 3])[0]
            native = rng.random() < 0.5
            twin.steps[("rust " if native else "python ") + op] += 1
            if op == "minute":  # As if the minute had turned. Holds stay.
                for store in (x, y):
                    marker = await client.hget(store._keys[0], "policy")
                    if marker:
                        minute, policy = marker.decode().split(":")
                        await client.persist(store._keys[0])
                        await client.hset(store._keys[0], "policy", f"{int(minute) - 60}:{policy}")
            elif op in ("hold", "admit"):
                who, alias = rng.choice([*NAMES, *config[0], *config[4]]), rng.choice(["m", "ñ", "other"])
                tokens = rng.choice([0, 1, 7, 30, 100, 10**12, rng.randrange(60)])
                got = (rust(op, ns=twin.x, client=who, alias=alias, tokens=tokens) if native
                       else await python_reserve(x, op, who, alias, tokens))
                want = await python_reserve(y, op, who, alias, tokens)
                pair = got.pop("receipt", None), want.pop("receipt", None)
                same(got, want, op, who, alias, tokens, native)
                same(*(p and p.split("\n")[1:] for p in pair))
                if pair[0]:
                    receipts.append(pair)
            elif receipts:
                pair = rng.choice(receipts[-6:])
                tokens = rng.choice([0, 1, 20, 300, 10**13])
                got = (rust(op, ns=twin.x, receipt=pair[0], tokens=tokens) if native
                       else await python_change(x, op, pair[0], tokens))
                same(got, await python_change(y, op, pair[1], tokens), op, pair, native)
            same(await state(x), await state(y), op, native)

        for _ in range(100):
            await twin.step(one)
        return twin.steps

    print("minutes:", await rounds(int(150 * SCALE), play))


async def python_acquire(limits, who):
    """What ConcurrencyLimits does, but keep the ticket."""
    tickets = []
    store = limits._store
    if store is not None:
        original = store.acquire

        class Spy:
            async def acquire(self, **caps):
                tickets.append(await original(**caps))
                return tickets[0]
        limits._store = Spy()
    try:
        release = await limits.acquire(ClientAccess(who, frozenset()))
        return {"ticket": tickets[0] if tickets else release}
    except LimitExceeded:
        return {"ticket": None}
    except GatewayError as exc:
        return {"error": "Missing"} if exc.status_code == 403 else UNAVAILABLE
    finally:
        limits._store = store


async def python_give(store, ticket):
    try:
        return await store.release(ticket)
    except GatewayError:
        return UNAVAILABLE


async def check_slots(driver, server):
    rust, client = Rust(driver, server.port), Redis(port=server.port)

    async def play(number):
        config, other = slot_config(), slot_config()
        twin = Twin(client, rust, f"s{number}")
        x, y = (python_slots(config, ValkeySlots(client, ns)) for ns in (twin.x, twin.y))
        same(rust("slots", **rust_slots(config, twin.x)), x._store._policy)
        tickets = []

        async def state(limits):
            side = limits is y
            names = {pair[side]: str(i) for i, pair in enumerate(tickets)}
            rows = [r.decode() for r in await client.zrange(limits._store._key, 0, -1)]
            return sorted(":".join(names.get(p, p) for p in row.split(":")) for row in rows)

        async def one():
            op = rng.choices(["acquire", "give", "pending", "foreign"], [50, 40, 5, 5])[0]
            native = rng.random() < 0.5
            twin.steps[("rust " if native else "python ") + op] += 1
            if op == "acquire":
                who = rng.choice([*NAMES, *(config[0] or {}), *config[2]])
                got = rust(op, ns=twin.x, client=who) if native else await python_acquire(x, who)
                want = await python_acquire(y, who)
                pair = got.get("ticket"), want.get("ticket")
                same({k: v and True for k, v in got.items()}, {k: v and True for k, v in want.items()}, who, native)
                if pair[0]:
                    tickets.append(pair)
            elif op == "give" and tickets:
                pair = rng.choice(tickets[-8:]) if rng.random() < 0.9 else ("ab" * 32,) * 2
                got = rust(op, ns=twin.x, ticket=pair[0]) if native else await python_give(x._store, pair[0])
                same(got, await python_give(y._store, pair[1]), pair, native)
            elif op == "pending":
                limit = rng.choice([1, 3, 1000])
                same(rust(op, ns=twin.x, limit=limit), await x._store.pending(limit=limit))
            elif op == "foreign" and other != config:
                # A different policy must fail on both sides once this one is pinned.
                who = rng.choice([*(other[0] or {}), *other[2], "a"])
                rust("slots", **rust_slots(other, twin.x))
                stranger = python_slots(other, ValkeySlots(client, twin.x))
                if await client.exists(x._store._key):
                    same(rust("acquire", ns=twin.x, client=who), await python_acquire(stranger, who), other)
                rust("slots", **rust_slots(config, twin.x))
            same(await state(x), await state(y), op, native)

        for _ in range(80):
            await twin.step(one)
        return twin.steps

    print("slots:", await rounds(int(150 * SCALE), play))


def show_claim(claim):
    return {"claim": [claim.key, claim.digest, claim.owner]}


async def python_claim(store, *args):
    try:
        claim = store.claim(*args)
        if asyncio.iscoroutine(claim):
            claim = await claim
    except StorageError:
        return UNAVAILABLE, None
    except Conflict as exc:
        return {"refused": [exc.status, exc.code, exc.message]}, None
    if isinstance(claim, Replay):
        return {"replay": [claim.status, claim.body.hex(), claim.media_type]}, None
    return (show_claim(claim) if isinstance(claim, ValkeyClaim) else {"claim": True}), claim


async def python_end(claim, end):
    kind, *reply = end
    try:
        if kind == "reply":
            result = claim.complete(reply[0], bytes.fromhex(reply[1]), reply[2])
        else:
            result = {"release": claim.release, "uncertain": claim.uncertain, "stream": claim.complete_stream}[kind]()
        if asyncio.iscoroutine(result):
            await result
        return "ok"
    except StorageError:
        return UNAVAILABLE


def random_end(statuses=(200, 200, 201, 299, 300, 199, 404)):
    kind = rng.choices(["release", "uncertain", "stream", "reply"], [2, 1, 1, 5])[0]
    if kind != "reply":
        return [kind]
    size = rng.choice([0, 1, 2, 3, 40, 200, 700]) if rng.random() < 0.97 else rng.choice([256 * 1024, 256 * 1024 + 1])
    mime = rng.choice(["application/json", "application/json", 'x/y; q="\\a\\\\"', "", "a" * 1024, "a" * 1025, "é/x", "a\tb", "/\x7f"])
    return ["reply", rng.choice(statuses), rng.randbytes(size).hex(), mime]


def random_claim():
    key = rng.choice(["k1", "k2", " k3\t", "k3", "k 4", "", " \t", "é", "x" * 128, "x" * 129, "a\x7f", "\x0bk1", "~"])
    return rng.choice(["single", "client:ü"]), key, rng.choice(["[1]", "[1]", "[2]", "é"])


async def check_replay(driver, server):
    rust, client = Rust(driver, server.port), Redis(port=server.port)

    async def play(number):
        entries, size = rng.choice([1, 3, 10_000]), rng.choice([0, 1, 500, 1500, 2**30])
        twin = Twin(client, rust, f"i{number}")
        x, y = (ValkeyIdempotencyStore(client, ns, max_entries=entries, max_replay_bytes=size)
                for ns in (twin.x, twin.y))
        same(rust("replay", ns=twin.x, entries=entries, bytes=size), "ok")
        claims = []

        async def state(store):
            side = store is y
            names = {pair[side].owner: str(i) for i, pair in enumerate(claims)}
            markers = {}
            for k, v in (await client.hgetall(store._prefix + "markers")).items():
                k, v = k.decode(), v.decode()
                markers[k] = v[:65] + names.get(v[65:], v[65:])
                if v[64:65] == "R":
                    markers[k + " reply"] = await client.get(store._prefix + "response:" + k)
            deadlines = await client.zrange(store._prefix + "deadlines", 0, -1, withscores=True)
            charges = await client.zrange(store._prefix + "charges", 0, -1)
            charged = sorted((c.split(b":")[0], names[c.split(b":")[1].decode()]) for c in charges)
            return markers, sorted((k, s == -1) for k, s in deadlines), charged

        async def warp(ms):
            """As if ms had passed."""
            for store in (x, y):
                for suffix in ("deadlines", "charges"):
                    for member, score in await client.zrange(store._prefix + suffix, 0, -1, withscores=True):
                        if score != -1:
                            await client.zadd(store._prefix + suffix, {member: score - ms})
                async for key in client.scan_iter(match=store._prefix.replace("[", "\\[") + "response:*", count=1000):
                    left = await client.pttl(key) - ms
                    await (client.pexpire(key, left) if left > 0 else client.delete(key))

        async def one():
            op = rng.choices(["claim", "end", "warp", "inspect"], [50, 42, 5, 3])[0]
            native = rng.random() < 0.5
            twin.steps[("rust " if native else "python ") + op] += 1
            if op == "claim":
                args = random_claim()
                want, theirs = await python_claim(y, *args)
                if native:
                    got = rust("claim", ns=twin.x, scope=args[0], key=args[1], fingerprint=args[2])
                    ours = ValkeyClaim(x, *got["claim"]) if "claim" in got else None
                else:
                    got, ours = await python_claim(x, *args)
                owner = lambda r: {k: v[:2] if k == "claim" else v for k, v in r.items()}
                same(owner(got), owner(want), args, native)
                if ours:
                    claims.append((ours, theirs))
            elif op == "end" and claims:
                ours, theirs = rng.choice(claims[-4:])
                end = random_end()
                got = (rust("end", ns=twin.x, claim=show_claim(ours)["claim"], end=end) if native
                       else await python_end(ours, end))
                same(got, await python_end(theirs, end), end, native)
            elif op == "warp":
                await warp(rng.choice([rng.randrange(20 * 60_000), rng.randrange(2 * 3600_000), rng.randrange(26 * 3600_000)]))
            elif op == "inspect":
                same(rust("inspect", ns=twin.x), await x.inspect_offline())
            same(await state(x), await state(y), op, native)

        for _ in range(100):
            await twin.step(one)
        return twin.steps

    result = await rounds(int(150 * SCALE), play)

    # Tampered replies are refused by both. Large inspections agree, including the limit.
    for size, active in ((127, 3), (128, 128), (129, 0), (1000, 400), (10_000, 1), (10_001, 1)):
        ns = f"big{size}"
        store = ValkeyIdempotencyStore(client, ns, max_entries=20_000, max_replay_bytes=9)
        rust("replay", ns=ns, entries=20_000, bytes=9)
        same(rust("inspect", ns=ns), {"active": 0, "uncertain": 0})
        future = time.time() * 1000 // 1 + 10**7
        fields = [f"{i:0128x}" for i in range(size)]
        value = lambda i: "0" * 64 + ("A" + "0" * 64 if i < active else rng.choice("CU"))
        await client.hset(store._prefix + "markers", mapping={
            "policy": ":".join(store._policy), "used": 0, **{f: value(i) for i, f in enumerate(fields)}})
        await client.zadd(store._prefix + "deadlines", {f: -1 if i < active else future for i, f in enumerate(fields)})
        try:
            want = await store.inspect_offline()
        except StorageError:
            want = {"error": "Overflow"}
        same(rust("inspect", ns=ns), want, size)
        same("error" in want, size > 10_000)
    store = ValkeyIdempotencyStore(client, "bad", max_replay_bytes=99)
    rust("replay", ns="bad", entries=10_000, bytes=99)
    _, claim = await python_claim(store, "single", "k", "f")
    await claim.complete(200, b"hello", "a/b")
    good = await client.get(store._prefix + "response:" + claim.key)
    ask = lambda: rust("claim", ns="bad", scope="single", key="k", fingerprint="f")
    same(ask(), {"replay": [200, b"hello".hex(), "a/b"]})
    for bad in (good + b" ", good.replace(b"200", b"201"), b"", b"\xff", good[:-1]):
        await client.set(store._prefix + "response:" + claim.key, bad)
        same(ask(), UNAVAILABLE)
        same((await python_claim(store, "single", "k", "f"))[0], UNAVAILABLE)
    print("replay:", result, "| 6 large inspections, 5 tampered replies")


async def check_memory(driver, server):
    rust = Rust(driver, server.port)
    steps = Counter()
    for number in range(int(300 * SCALE)):
        config, ns = slot_config(), str(number)
        limits = python_slots(config, None)
        same(rust("memory_slots", **rust_slots(config, ns)), "ok")
        held = []
        for _ in range(100):
            if held and rng.random() < 0.45:
                ticket, release = held.pop(rng.randrange(len(held)))
                await release()
                rust("memory_give", ns=ns, ticket=ticket)
                steps["give"] += 1
            else:
                who = rng.choice([*NAMES, *(config[0] or {}), *config[2]])
                got, want = rust("memory_acquire", ns=ns, client=who), await python_acquire(limits, who)
                same({k: v and True for k, v in got.items()}, {k: v and True for k, v in want.items()}, who, config)
                steps["acquire"] += 1
                if want.get("ticket"):
                    held.append((got["ticket"], want["ticket"]))
    now = 0
    for number in range(int(300 * SCALE)):
        entries, size, ns = rng.choice([1, 3, 10_000]), rng.choice([0, 1, 500, 1500, 2**30]), f"r{number}"
        store = LocalIdempotencyStore(max_entries=entries, max_replay_bytes=size, clock=lambda: now)
        same(rust("memory_replay", ns=ns, entries=entries, bytes=size), "ok")
        claims = []
        for _ in range(100):
            kind = rng.random()
            if kind < 0.1:
                now += rng.choice([1, 60, 1799, 1800, 3600, 43200, 86400])
                rust("clock", now=now)
            elif kind < 0.55 and claims:
                ours, theirs = rng.choice(claims[-4:])
                end = random_end((200,))
                same(rust("end", ns=ns, claim=ours, end=end), await python_end(theirs, end))
                steps["end"] += 1
            else:
                args = random_claim()
                got = rust("claim", ns=ns, scope=args[0], key=args[1], fingerprint=args[2])
                want, claim = await python_claim(store, *args)
                if claim:
                    claims.append((got["claim"], claim))
                    got = {"claim": True}
                same(got, want, args)
                steps["claim"] += 1
    print("memory:", dict(steps))


# --- mixed load ---------------------------------------------------------------------------

async def python_load(port, options):
    """The same workload as `load` in examples/store_valkey_limits_driver.rs."""
    client = Redis(port=port)
    options["minutes"], options["slots"] = json.loads(options["minutes"]), json.loads(options["slots"])
    m, s = options["minutes"], options["slots"]
    config = (dict(m["clients"]), {tuple(k): v for k, v in m["client_models"]}, dict(m["teams"]),
              {tuple(k): v for k, v in m["team_models"]}, dict(m["membership"]))
    minutes = python_minutes(client, config, m["ns"])
    caps = dict(s["clients"])
    limits = python_slots((caps, dict(s["teams"]), dict(s["membership"])), ValkeySlots(client, s["ns"]))
    replay = ValkeyIdempotencyStore(client, options["replay"], max_entries=100_000, max_replay_bytes=1 << 20)
    totals, faults, counts = {}, [], [0, 0, 0, 0]
    until = time.monotonic() + options["seconds"]

    async def work(dice):
        while time.monotonic() < until:
            who, key = dice.choice(list(caps)), f"key-{dice.randrange(3000)}"
            answer, claim = await python_claim(replay, "single", key, f"[{key}]")
            if claim is None:
                if "replay" in answer or answer.get("refused", [0])[0] == 409:
                    counts[0] += 1
                else:
                    faults.append(f"claim {answer}")
                continue
            try:
                release = await limits.acquire(ClientAccess(who, frozenset()))
            except LimitExceeded:
                counts[1] += 1
                await claim.release()
                continue
            if await client.incr(f"live:{who}") > caps[who]:
                faults.append(f"over the cap of {who}")
            tokens, sent, abandon = dice.randrange(50), False, dice.randrange(4) == 0
            try:
                async with minutes.reserve(who, "m", tokens, pending=True) as (decision, receipt):
                    if not decision.accepted:
                        counts[2] += 1
                    elif abandon:
                        raise InterruptedError
                if decision.accepted:
                    if await client.incr(f"sent:{key}") != 1:
                        faults.append(f"{key} sent twice")
                    actual = dice.randrange(80)
                    await minutes.settle(receipt, actual)
                    total = totals.setdefault(who, [0, 0])
                    total[0] += 1
                    total[1] += actual
                    counts[3] += 1
                    sent = True
            except InterruptedError:
                pass
            await client.decr(f"live:{who}")
            await release()
            await (claim.complete(200, key.encode(), "application/json") if sent else claim.release())

    async def guarded(dice):
        try:
            await work(dice)
        except Exception as exc:  # noqa: BLE001
            faults.append(repr(exc))

    await asyncio.gather(*(guarded(random.Random(f"{options['seed']}-{i}")) for i in range(options["tasks"])))
    print(json.dumps({"totals": totals, "faults": faults, "counts": counts}))


async def check_load(driver, server):
    client = Redis(port=server.port)
    # Stay within one minute, so that its counters are the sum of what everybody charged.
    seconds = 12
    second = (await client.time())[0] % 60
    if second > 60 - seconds - 12:
        await asyncio.sleep(61 - second)
    minute = (await client.time())[0] // 60
    names = ["a", "b", "ü"]
    config = ({"a": [None, 10**9], "b": [400, None], "ü": [10**6, 20_000]}, {("a", "m"): [10**6, None]},
              {"t": [10**7, 10**9]}, {("t", "m"): [None, 10**9]}, {n: "t" for n in names})
    options = dict(
        seconds=seconds, tasks=8, replay="load",
        minutes=json.dumps(rust_minutes(config, "load")),
        slots=json.dumps(rust_slots(({"a": 4, "b": 5, "ü": 3}, {"t": 9}, config[4]), "load")))
    processes = []
    for seed in range(4):
        if seed % 2:
            command = [sys.executable, __file__, driver, "python-load", str(server.port)]
            choice = {**options, "seed": seed}
        else:
            command = [driver, f"127.0.0.1:{server.port}", "load"]
            choice = {**options, "seed": seed, "minutes": json.loads(options["minutes"]), "slots": json.loads(options["slots"])}
        processes.append(await asyncio.create_subprocess_exec(*command, json.dumps(choice), stdout=subprocess.PIPE))
    reports = [json.loads((await p.communicate())[0]) for p in processes]
    same((await client.time())[0] // 60, minute, "the run crossed a minute")
    same([r["faults"] for r in reports], [[]] * 4)
    store = python_minutes(client, config, "load")
    same(await client.exists(store._keys[1]), 0, "pending holds")
    active = {k.decode(): v.decode() for k, v in (await client.hgetall(store._keys[0])).items()}
    total = {n: [sum(r["totals"].get(n, [0, 0])[i] for r in reports) for i in (0, 1)] for n in names}
    for n in names:
        rpm, tpm = config[0][n]
        requests, tokens = map(int, active[store._clients[n][0]].split(":"))
        same([requests, tokens], [total[n][0], total[n][1] if tpm else 0], n)
        if rpm:
            assert requests <= rpm
    same(active[store._teams["t"][0]], f"{sum(t[0] for t in total.values())}:{sum(t[1] for t in total.values())}")
    slots = ValkeySlots(client, "load")
    same(await slots.pending(), [])
    replay = ValkeyIdempotencyStore(client, "load", max_entries=100_000, max_replay_bytes=1 << 20)
    same(await replay.inspect_offline(), {"active": 0, "uncertain": 0})
    sent = [int(await client.get(k)) for k in await client.keys("sent:*")]
    same(set(sent), {1})
    same(len(sent), sum(r["counts"][3] for r in reports))
    print("load: per process [replayed or refused, no slot, no minute, sent]:", [r["counts"] for r in reports])


# --- crashes ------------------------------------------------------------------------------

class Proxy:
    """Forwards to the server and cuts connections at random bytes, in both directions."""

    def __init__(self, target):
        self.target, self.cuts = target, 0

    async def start(self):
        self.server = await asyncio.start_server(self.serve, "127.0.0.1", 0)
        self.port = self.server.sockets[0].getsockname()[1]

    async def serve(self, reader, writer):
        try:
            up_reader, up_writer = await asyncio.open_connection("127.0.0.1", self.target)
        except OSError:
            writer.transport.abort()
            return

        async def pump(source, sink):
            left = rng.randrange(1, 12_000) if rng.random() < 0.5 else 10**9
            try:
                while data := await source.read(65536):
                    sink.write(data[:left])
                    await sink.drain()
                    left -= len(data)
                    if left <= 0:
                        self.cuts += 1
                        await asyncio.sleep(0.001)  # Let the server receive what passed.
                        break
            except OSError:
                pass

        pumps = [asyncio.ensure_future(pump(reader, up_writer)), asyncio.ensure_future(pump(up_reader, writer))]
        await asyncio.wait(pumps, return_when=asyncio.FIRST_COMPLETED)
        for p in pumps:
            p.cancel()
        writer.transport.abort()
        up_writer.transport.abort()


def fresh(deadline):
    """The first key of this moment. Lanes overlap on the same few, and slowly move on to new ones."""
    return int(40 * SCALE - (deadline - time.monotonic())) * 40


async def python_crash(port, options):
    """The same worker as `crash` in examples/store_valkey_limits_driver.rs. It never returns."""
    client = Redis(port=port, socket_timeout=2, socket_connect_timeout=2)
    store = ValkeyIdempotencyStore(client, options["ns"], max_entries=1_000_000, max_replay_bytes=1 << 20)
    dice = random.Random(options["seed"])
    log = os.open(options["log"], os.O_WRONLY | os.O_APPEND)
    life = 0.002 + dice.random() * options["life_us"] / 1e6
    threading.Thread(target=lambda: (time.sleep(life), os.kill(os.getpid(), signal.SIGKILL)), daemon=True).start()
    # Python takes a while to start on a busy machine. By then the native lanes have used up the keys
    # of the moment when this worker was asked for.
    first = fresh(options["deadline"])
    while True:
        key = f"k{first + dice.randrange(options['keys'])}"
        try:
            if dice.randrange(4) == 0:
                async with asyncio.timeout(dice.random() * 0.002):
                    _, claim = await python_claim(store, "single", key, key)
            else:
                _, claim = await python_claim(store, "single", key, key)
        except TimeoutError:
            continue
        if claim is None:
            continue
        end = dice.choice([["release"], ["uncertain"], ["stream"], *[["reply", 200, key.encode().hex(), "application/json"]] * 3])
        if end != ["release"]:
            os.write(log, f"python {key}\n".encode())
        await python_end(claim, end)


async def check_crash(driver, _):
    server = Server(durable=True)
    try:
        await crash_run(driver, server)
    finally:
        server.kill()


async def crash_run(driver, server):
    proxy = Proxy(server.port)
    await proxy.start()
    log = Path(server.dir.name) / "sends"
    log.touch()
    base = dict(ns="crash", log=str(log), keys=60)
    deadline = time.monotonic() + 40 * SCALE
    number = kills = restarts = 0

    async def lane(native):
        nonlocal number, kills
        while time.monotonic() < deadline:
            number += 1
            options = {**base, "seed": SEED + number, "from": fresh(deadline), "deadline": deadline, "life_us": 150_000 if native else 700_000}
            command = ([driver, f"127.0.0.1:{proxy.port}", "crash"] if native
                       else [sys.executable, __file__, driver, "python-crash", str(proxy.port)])
            p = await asyncio.create_subprocess_exec(*command, json.dumps(options), stderr=subprocess.DEVNULL)
            code = await p.wait()
            assert code in (-signal.SIGABRT, -signal.SIGKILL), code
            kills += 1

    async def restart():
        nonlocal restarts
        while time.monotonic() < deadline - 3:
            await asyncio.sleep(rng.uniform(1, 5))
            server.kill()
            await asyncio.sleep(rng.uniform(0, 0.3))
            await asyncio.to_thread(server.start)
            restarts += 1

    await asyncio.gather(*(lane(i < 4) for i in range(7)), restart())
    sends = log.read_text().split("\n")[:-1]
    by_key = Counter(line.split()[1] for line in sends)
    twice = {k: [s for s in sends if s.endswith(" " + k)] for k, n in by_key.items() if n > 1}
    same(twice, {})
    # Whatever was sent must stay closed to both languages.
    client, rust = Redis(port=server.port), Rust(driver, server.port)
    store = ValkeyIdempotencyStore(client, "crash", max_entries=1_000_000, max_replay_bytes=1 << 20)
    rust("replay", ns="crash", entries=1_000_000, bytes=1 << 20)
    outcomes = Counter()
    for key in by_key:
        answer, claim = await python_claim(store, "single", key, key)
        same(claim, None, key)
        same(rust("claim", ns="crash", scope="single", key=key, fingerprint=key), answer, key)
        outcomes["replay" if "replay" in answer else answer["refused"][1]] += 1
    languages = Counter(line.split()[0] for line in sends)
    assert min(languages["rust"], languages["python"]) > 5, languages
    marks = await store.inspect_offline()
    print(f"crash: {kills} killed workers, {restarts} server kills, {proxy.cuts} cut connections, "
          f"{dict(languages)} sends, none twice. Keys now {dict(outcomes)}, markers {marks}")


def main():
    driver, section, *rest = sys.argv[1:]
    if section.startswith("python-"):
        worker = python_load if section == "python-load" else python_crash
        return asyncio.run(worker(int(rest[0]), json.loads(rest[1])))
    print(f"{section}: seed {SEED}", flush=True)
    resource.setrlimit(resource.RLIMIT_CORE, (0, 0))  # The crash workers abort on purpose.
    server = Server()
    try:
        asyncio.run(globals()["check_" + section](driver, server))
    finally:
        server.kill()


if __name__ == "__main__":
    main()
