"""Both languages reserve and settle in one ledger at once. Then a model that uses only
the logs recomputes every balance. Run it again on the same directory to go on.

usage: mixed.py DIRECTORY SECONDS [JOURNAL_MODE]

SLOW_SYNC_MS=100 delays every sync of every process, like a loaded disk. WRITERS=3 starts
that many processes per language. A native settlement must then always get through, with
the retries that SettleError allows.
"""

import asyncio
import json
import os
import random
import subprocess
import sqlite3
import sys
from pathlib import Path
from time import monotonic
from uuid import uuid4

from common import DRIVE, check_model, scopes, sql
from forgebench_gateway.gateway_core.budget import BudgetConflict, BudgetExceeded, Hold
from forgebench_gateway.gateway_core.budget_policy import prepare_budget_db
from forgebench_gateway.gateway_core.sqlite_budget import SQLiteBudgetGroup


def caps(n):
    """The same caps as load_caps in examples/store_sqlite_drive.rs."""
    client = n % 5
    large = str(2 * 10**24)
    return [
        {"scope": f"client:c{client}", "daily": "200000" if client == 4 else str(10**24), "monthly": large},
        {"scope": f"team:t{client % 2}", "daily": large, "monthly": None},
    ]


async def attempt_answer(call):
    try:
        return await call
    except BudgetExceeded:
        return {"error": "exceeded"}
    except BudgetConflict:
        return {"error": "conflict"}
    except KeyError:
        return {"error": "missing"}
    except (OSError, ValueError, sqlite3.Error):
        return {"error": "unavailable"}


async def load(path, ledger_id, seconds, tasks, log):
    end = monotonic() + seconds

    async def work(n):
        while monotonic() < end:
            n += 1
            wanted = caps(n)
            group = SQLiteBudgetGroup([s for _, s in scopes(path, wanted)], ledger_id=ledger_id)
            hold = Hold(uuid4().hex, random.randrange(1000))
            answer = await attempt_answer(group.reserve(hold))
            print(json.dumps({"op": "reserve", "attempt": hold.attempt, "scopes": [c["scope"] for c in wanted],
                              "estimate": str(hold.estimate), "answer": answer}), file=log, flush=True)
            if answer is not True or random.random() < 1 / 16:
                continue
            actual = random.randrange(1100)
            start = monotonic()
            answer = await attempt_answer(group.settle(hold, actual))
            print(json.dumps({"op": "settle", "attempt": hold.attempt, "actual": str(actual),
                              "seconds": monotonic() - start, "answer": True if answer is None else answer}), file=log, flush=True)

    await asyncio.gather(*map(work, range(tasks)))


def main():
    if sys.argv[1] == "load":
        _, _, path, ledger_id, seconds, tasks, log = sys.argv
        with open(log, "a") as out:
            asyncio.run(load(Path(path), ledger_id, float(seconds), int(tasks), out))
        return
    root = Path(sys.argv[1])
    root.mkdir(mode=0o700, exist_ok=True)
    seconds = sys.argv[2]
    path = root / "spend.db"
    ledger_id = prepare_budget_db(path)
    if len(sys.argv) > 3:
        print("journal", sql(path, f"PRAGMA journal_mode={sys.argv[3]}")[0][0])
    workers = []
    for n in range(int(os.environ.get("WRITERS", "2"))):
        workers.append(([DRIVE, "load"], root / f"rust-{n}.log", "8"))
        workers.append(([sys.executable, __file__, "load"], root / f"python-{n}.log", "3"))
    only = os.environ.get("ONLY", "")  # For a baseline with one language.
    workers = [w for w in workers if w[1].name.startswith(only)]
    env = dict(os.environ)
    if "SLOW_SYNC_MS" in env:
        env["LD_PRELOAD"] = shim = str(root / "slow.so")
        subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-o", shim, Path(__file__).with_name("kill.c"), "-ldl"], check=True)
    running = [subprocess.Popen([*command, path, ledger_id, seconds, tasks, log], env=env)
               for command, log, tasks in workers]
    codes = [process.wait() for process in running]
    assert not any(codes), codes
    for prefix in ("rust", "python"):
        logs = [log for _, log, _ in workers if log.name.startswith(prefix)]
        lines = [json.loads(line) for log in logs for line in log.read_text().splitlines()]
        failed = [entry["op"] for entry in lines if entry["answer"] == {"error": "unavailable"}]
        waits = sorted(entry["seconds"] for entry in lines if "seconds" in entry)
        print(prefix, "calls", len(lines), "unavailable: reserve", failed.count("reserve"), "settle", failed.count("settle"),
              "settlements retried", sum(entry.get("retries", 0) > 0 for entry in lines),
              *(["settle p50 %.2f p99 %.2f max %.2f s" % (waits[len(waits) // 2], waits[len(waits) * 99 // 100], waits[-1])] if waits else []))
        assert prefix == "python" or "settle" not in failed
    print(json.dumps(check_model(path, [log for _, log, _ in workers])))
    print("scopes", len(sql(path, "SELECT * FROM budget_scopes")), "smallest balance of c4",
          min(int(b) for s, b in sql(path, "SELECT scope, balance FROM budget_scopes") if "c4" in s))


main()
