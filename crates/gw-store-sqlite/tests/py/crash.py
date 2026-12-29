"""Kill busy native writers at random moments. What they acknowledged must have survived.

usage: crash.py ROUNDS
"""

import json
import random
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory
from time import sleep

from common import DRIVE, check_model, sql
from forgebench_gateway.gateway_core.budget_policy import prepare_budget_db

with TemporaryDirectory() as root:
    path = Path(root) / "spend.db"
    ledger_id = prepare_budget_db(path)
    logs = [Path(root) / f"{n}.log" for n in range(2)]
    silent = 0
    for round in range(int(sys.argv[1])):
        sql(path, f"PRAGMA journal_mode={random.choice(['DELETE', 'WAL', 'PERSIST'])}")
        victims = [subprocess.Popen([DRIVE, "load", path, ledger_id, "60", "32", log]) for log in logs]
        for victim in victims:
            sleep(0.3 + random.random())
            victim.kill()
        for victim in victims:
            victim.wait()
        for log in logs:
            log.touch()
        found = check_model(path, logs, finished=False)
        assert prepare_budget_db(path) == ledger_id
    known = {json.loads(line)["attempt"] for log in logs for line in log.read_text().splitlines()}
    silent = sum(a not in known for (a,) in sql(path, "SELECT DISTINCT attempt FROM budget_attempts"))
    assert found["settled"] > 20, found
    print(json.dumps(found), "committed but not yet acknowledged:", silent)
