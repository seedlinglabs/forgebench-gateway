"""Both languages on one ledger at the same moment: together.py SECONDS

Each creates, reads what the other created, and deletes. No money or record may be lost.
"""

import json
import sys
import threading
import time
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

from common import Python, Rust, config, rows_of, template
from kill import create, use


def main(seconds):
    with TemporaryDirectory(dir="/dev/shm") as folder:
        folder = Path(folder)
        ledger_id, _ = template(folder)
        settings = config(folder, ledger_id, clients={"a": {"daily": 10**12}})
        python, rust, second = Python(), Rust(), Rust()
        engines = [python, rust, second]
        for engine in engines:
            assert engine.do(do="open", **settings) is True
        shared, seen, failures = [], Counter(), []
        end = time.time() + seconds

        def work(engine, base):
            try:
                n = base
                while time.time() < end:
                    n += 1
                    answer = engine.do(do="call", **create(n))
                    seen[f"{engine.name} create {answer['status']}"] += 1
                    if answer["status"] == 200:
                        shared.append((json.loads(answer["body"])["id"], n))
                    if len(shared) > 6:
                        handle, number = shared.pop(0)
                        read = engine.do(do="call", **use("GET", handle, number))
                        gone = engine.do(do="call", **use("DELETE", handle, number))
                        seen[f"{engine.name} read {read['status']}, delete {gone['status']}"] += 1
            except Exception as error:  # noqa: BLE001 - Reported below.
                failures.append(error)

        threads = [threading.Thread(target=work, args=(e, 10**6 * (i + 1))) for i, e in enumerate(engines)]
        [t.start() for t in threads]
        [t.join() for t in threads]
        assert not failures, failures
        path = settings["path"]
        actual = [a for (a,) in rows_of(path, "SELECT actual FROM budget_attempts")]
        created = sum(n for name, n in seen.items() if name.endswith("create 200"))
        failed = sum(n for name, n in seen.items() if "create" in name) - created
        assert actual.count("77") >= created and len(actual) <= created + failed, (len(actual), created, failed)
        for cap, balance in rows_of(path, "SELECT cap, balance FROM budget_scopes"):
            estimates = rows_of(path, "SELECT estimate, actual FROM budget_attempts")
            assert int(cap) - sum(int(e if a is None else a) for e, a in estimates) == int(balance)
        open_rows = rows_of(path, "SELECT count(*) FROM response_objects WHERE state != 'active'")[0][0]
        assert open_rows == actual.count(None)
        seen["left open"] = open_rows
        print(json.dumps(dict(sorted(seen.items()))))
        rust.close(), second.close(), python.close()


if __name__ == "__main__":
    main(float(sys.argv[1]))
