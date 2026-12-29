"""Random sequences through Python, native, and both at once on one ledger.

usage: differential.py SEED SEQUENCES
Every answer, provider request and ledger row must be the same.
"""

import json
import re
import sys
import time
from collections import Counter
from pathlib import Path
from tempfile import TemporaryDirectory

from cryptography.fernet import Fernet

from common import HANDLE, LEDGER_KEY, Python, Rust, config, copy, dump, run_sql, template
from scenario import Scenario


class Side:
    """One ledger, served by one language or by both in turns."""

    def __init__(self, folder, engines):
        self.folder, self.engines, self.handles = folder, engines, []

    def start(self, source, ledger_id, changes):
        copy(source, self.folder)
        self.config = config(self.folder, ledger_id, **changes)
        self.handles.clear()
        for engine in self.engines:
            assert engine.do(do="open", **self.config) is True

    def place(self, text):
        def put(match):
            handle = self.handles[int(match[2])]
            return handle if match[1] == "H" else handle[:-1] + ("0" if handle[-1] != "0" else "1")
        return re.sub(r"@([Hh])(\d+)@", put, text)

    def call(self, engine, call):
        call = {**call, "body": self.place(call["body"])}
        if "handle" in call:
            call["handle"] = self.place(call["handle"])
        answer = engine.do(do="call", **call)
        text = answer.get("body", "")
        if call["method"] == "POST" and answer["status"] == 200:
            self.handles.append(json.loads(text)["id"])
        # Nobody ever sees an ID of the provider.
        assert "resp_up_" not in text and "fc_1" not in text, text
        known = {handle: f"@H{n}@" for n, handle in enumerate(self.handles)}
        answer["body"] = HANDLE.sub(lambda m: known.get(m[0], m[0]), text)
        for line in answer["sent"]:
            assert "resp_fb_" not in line[1] + line[3], line
        return answer


def told_why(answer):
    """Intended difference: only the native gateway says why a budget has no room."""
    code = json.loads(answer["body"] or "{}").get("error", {}).get("code") if answer["status"] == 429 else None
    if code not in ("budget_busy", "insufficient_quota"):
        return answer
    busy, headers = code == "budget_busy", [h for h in answer["headers"] if h[0] != "retry-after"]
    assert len(answer["headers"]) - len(headers) == busy
    if busy:
        assert all(h[0] != "x-should-retry" for h in headers)
        headers.append(["x-should-retry", "false"])
    body = '{"error":{"code":"rate_limit_exceeded","message":"Stored response unavailable."}}'
    return {**answer, "headers": headers, "body": body}


def main(seed, count):
    seen, cipher, started = Counter(), Fernet(LEDGER_KEY), time.time()
    engines = [Python(), Rust(), Python(), Rust()]
    with TemporaryDirectory(dir="/dev/shm") as folder:
        folder = Path(folder)
        ledger_id, ids = template(folder / "template")
        sides = [Side(folder / "p", engines[:1]), Side(folder / "r", engines[1:2]), Side(folder / "m", engines[2:])]
        for number in range(seed, seed + count):
            scenario = Scenario(number, ids)
            # Minute limits in memory can't be shared by two processes.
            running = sides[:2] if "limits" in scenario.changes else sides
            for side in running:
                side.start(folder / "template", ledger_id, scenario.changes)
            for at in range(scenario.r.randint(4, 14)):
                step = scenario.step()
                if "call" not in step:
                    for side in running:
                        run_sql(side.config["path"], step.get("ledger", []))
                        run_sql(side.config["keys_db"], step.get("keys", []))
                    seen["accidents"] += 1
                    continue
                turn = scenario.r.randrange(2)
                answers = [told_why(side.call(side.engines[turn % len(side.engines)], step["call"])) for side in running]
                where = f"seed {number} step {at}"
                for side, answer in zip(running[1:], answers[1:]):
                    assert answer == answers[0], (where, side.folder.name, step, answers[0], answer)
                kind = step["call"]["method"]
                if "previous_response_id" in step["call"]["body"]:
                    kind = "continue"
                seen[f"{kind} {answers[0]['status']}"] += 1
                seen["sends"] += len(answers[0]["sent"])
                if kind in ("POST", "continue") and answers[0]["status"] == 200:
                    scenario.published()
            dumps = [dump(side.config["path"], cipher) for side in running]
            for side, found in zip(running[1:], dumps[1:]):
                assert found == dumps[0], (f"seed {number}", side.folder.name, dumps[0], found)
            seen["pending holds"] += sum(row[3] is None for row in dumps[0]["attempts"])
            seen["sequences"] += 1
            seen["sequences on a shared ledger"] += len(running) == 3
    print(json.dumps(dict(sorted(seen.items()))), f"{time.time() - started:.0f}s")
    for engine in engines:
        engine.close()


if __name__ == "__main__":
    main(int(sys.argv[1]), int(sys.argv[2]))
