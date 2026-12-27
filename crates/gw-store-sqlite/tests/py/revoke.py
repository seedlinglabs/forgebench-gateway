"""A committed change must count at the very next lookup, in every process.

usage: revoke.py MODE STEPS SEED SECONDS

First in lockstep: random writers in both languages, then every reader is asked.
Then freely: a writer that changes one key all the time, and native readers that must never be behind it.
"""

import json
import os
import random
import subprocess
import sys
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory
from time import monotonic, sleep

from common import DRIVE, Python, Rust, sql
from forgebench_gateway.gateway_core.client_keys import ClientAccess
from forgebench_gateway.gateway_core.sqlite_client_keys import SQLiteClientKeys


def lockstep(path, rng, steps):
    writers = [Rust(), Python()]
    readers = [Rust(), Rust()]
    observer = Python()
    for side in (*writers, *readers, observer):
        assert side.do("keys_open", path, create=False) is True
    model, fresh, counts = {}, 0, {"changes": 0, "lookups": 0, "raced": 0, "raced saw old": 0}

    def expected(key):
        entry = model.get(key)
        return entry and not entry[2] and {"client": "a", "models": [entry[1]], "operations": None, "expires": None} or None

    def ask(reader, key):
        reader.send("lookup", path, digest=sha256(key.encode()).hexdigest())

    for step in range(steps):
        writer = rng.choice(writers)
        key = rng.choice(list(model)) if model else None
        action = rng.choice(["block", "block", "unblock", "update", "rotate", "revoke"]) if len(model) > 3 else "register"
        old = expected(key) if key else None
        # Lookups already on their way when the change happens may see either side.
        racing = [r for r in readers if key and rng.random() < 0.5]
        for reader in racing:
            ask(reader, key)
        watched = [key] if key else []
        if action == "register":
            fresh += 1
            new = f"key-{fresh}"
            model[new] = [writer.do("register", path, key=new, client="a", models=["m0"]), "m0", False]
            watched.append(new)
        elif action in ("block", "unblock"):
            assert writer.do("block", path, key_id=model[key][0], blocked=action == "block") is True
            model[key][2] = action == "block"
        elif action == "update":
            assert writer.do("update", path, key_id=model[key][0], client="a", models=[f"m{step}"]) is True
            model[key][1] = f"m{step}"
        elif action == "rotate":
            fresh += 1
            new = f"key-{fresh}"
            assert writer.do("rotate_id", path, key_id=model[key][0], new=new) is True
            model[new] = model.pop(key)
            watched.append(new)
        else:
            assert writer.do("revoke_id", path, key_id=model[key][0]) is True
            del model[key]
        counts["changes"] += 1
        for reader in readers:
            for name in watched:
                ask(reader, name)
        for reader in readers:
            if reader in racing:
                seen = reader.receive()
                assert seen in (old, expected(key)), (step, action, seen)
                counts["raced"] += 1
                counts["raced saw old"] += seen == old != expected(key)
            for name in watched:
                seen = reader.receive()
                assert seen == expected(name), (step, action, writer.name, name, seen, expected(name))
                counts["lookups"] += 1
        if step % 20 == 0:
            for name in watched:
                assert observer.do("lookup", path, digest=sha256(name.encode()).hexdigest()) == expected(name)
        if step % 50 == 0 and rng.random() < 0.5:
            sql(path, "PRAGMA wal_checkpoint(TRUNCATE)")
    for side in (*writers, *readers, observer):
        side.close()
    return counts


def free_run(path, seconds):
    keys = SQLiteClientKeys(path)
    key_id = keys.register("moving", ClientAccess("a", frozenset({"g0"})))
    counter = path.with_suffix(".count")
    digest = sha256(b"moving").hexdigest()
    readers = [subprocess.Popen([DRIVE, "freshness", path, str(seconds), digest, counter], stdout=subprocess.PIPE, text=True)
               for _ in range(2)]
    end, generation, busy = monotonic() + seconds, 0, 0
    while monotonic() < end:
        generation += 1
        while True:
            try:
                if generation % 2:
                    keys.set_blocked(key_id, True)
                else:
                    keys.update(key_id, ClientAccess("a", frozenset({f"g{generation}"})))
                    keys.set_blocked(key_id, False)
                break
            except Exception:  # Busy. Repeating is harmless.
                busy += 1
        counter.with_suffix(".new").write_text(str(generation))
        os.replace(counter.with_suffix(".new"), counter)
        # Without a rollback journal's gaps, readers mostly wait for the lock.
        sleep(random.random() * 0.01)
    total = {"generations": generation, "writer busy": busy}
    for reader in readers:
        found = json.loads(reader.communicate()[0])
        assert found["stale"] == 0, found
        assert found["looks"] > 100 and found["changes"] > 10, found
        for name, n in found.items():
            total[name] = total.get(name, 0) + n
    return total


def main():
    mode, steps, seed, seconds = sys.argv[1], int(sys.argv[2]), int(sys.argv[3]), int(sys.argv[4])
    with TemporaryDirectory() as root:
        path = Path(root) / "keys.db"
        SQLiteClientKeys(path)
        assert sql(path, f"PRAGMA journal_mode={mode}")[0][0] == mode.lower()
        print(mode, "lockstep", json.dumps(lockstep(path, random.Random(seed), steps)))
        print(mode, "free", json.dumps(free_run(path, seconds)))


main()
