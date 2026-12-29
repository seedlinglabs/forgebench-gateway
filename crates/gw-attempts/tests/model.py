"""Replay ledger traces from tests/model.rs in the Python gateway's own model of its script."""

import json
import sys
from datetime import datetime, timezone
from pathlib import Path

import forgebench_gateway

sys.path.insert(0, str(Path(forgebench_gateway.__file__).parent.parent / "tests"))
from budget_model import Ledger  # noqa: E402


def month(label):
    year, number = map(int, label.split("-"))
    after = (year + number // 12, number % 12 + 1)
    return [int(datetime(*start, 1, tzinfo=timezone.utc).timestamp()) for start in ((year, number), after)]


commands = 0
for trace in json.load(sys.stdin):
    clock = {"now": 0}
    ledger = Ledger(lambda: clock["now"])
    known = set()
    expected = {}
    for now, op, attempt, estimate, actual, scopes, answer in trace:
        clock["now"] = now
        label = attempt[:7]
        first, last = month(label)
        key = f"model:month:{label}"
        if key not in known:
            known.add(key)
            clock["now"] = first
            assert ledger.run([key], ["month", first, last, "provision"]) == b"created"
            clock["now"] = now
        fields = [part for name, cap in scopes for part in (f"s:{name}", cap)]
        reply = ledger.run(
            [key], ["month", first, last, op, f"a:{attempt}", estimate, actual or "", "terms", *fields],
        )
        assert reply.decode() == answer, (reply, answer, op, attempt)
        if answer in ("fresh", "settled"):
            expected[attempt] = (int(estimate), None if actual is None else int(actual))
        commands += 1
    assert ledger.attempts() == expected
    for name, (cap, used, held) in ledger.balances().items():
        rows = [
            expected[a] for a in {t[2] for t in trace if any(s[0] == name for s in t[5])} if a in expected
        ]
        assert used == sum(actual for _, actual in rows if actual is not None), name
        assert held == sum(estimate for estimate, actual in rows if actual is None), name
print(f"Python agrees on {commands} commands")
