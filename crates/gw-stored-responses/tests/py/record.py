"""Record golden sequences from Python: record.py OUT COUNT. Synthetic text and test keys only."""

import json
import sys
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory

import forgebench_gateway
from common import KEYS, Python, config, run_sql, rows_of, template
from differential import Side
from scenario import Scenario

SOURCES = ("providers/standalone_stored.py", "providers/stored_responses.py", "providers/stored_history.py",
           "providers/stored_functions.py", "providers/standalone_stored_request.py", "providers/resource_request.py",
           "gateway_core/response_store.py", "gateway_core/resource_ledger.py")


def main(out, count):
    root = Path(forgebench_gateway.__file__).parent
    source = sha256(b"".join((root / name).read_bytes() for name in SOURCES)).hexdigest()
    lines = [{"python": source, "keys": KEYS}]
    with TemporaryDirectory(dir="/dev/shm") as folder:
        folder = Path(folder)
        ledger_id, ids = template(folder / "template")
        side = Side(folder / "p", [Python()])
        for seed in range(900_000, 900_000 + count):
            scenario = Scenario(seed, {bearer: f"${{id:{bearer}}}" for bearer in KEYS})
            scenario.changes.pop("limits", None)
            side.start(folder / "template", ledger_id, scenario.changes)
            settings = {k: v for k, v in config(Path("/"), "").items() if k not in ("path", "keys_db", "ledger_id")}
            case = {"id": f"stored/{seed}", "config": {**settings, **scenario.changes}, "steps": []}

            def real(text):
                for bearer, key_id in ids.items():
                    text = text.replace(f"${{id:{bearer}}}", key_id)
                return text

            for _ in range(8):
                step = scenario.step()
                case["steps"].append(step)
                if "call" not in step:
                    run_sql(side.config["path"], step.get("ledger", []))
                    run_sql(side.config["keys_db"], [real(text) for text in step.get("keys", [])])
                    continue
                call = json.loads(json.dumps(step["call"]))
                for text in call["reply"].get("during", {}).get("keys", []):
                    call["reply"]["during"]["keys"] = [real(text)]
                step["answer"] = side.call(side.engines[0], call)
                if call["method"] == "POST" and step["answer"]["status"] == 200:
                    scenario.published()
            case["charges"] = rows_of(side.config["path"], "SELECT budget_attempts.estimate, actual FROM budget_attempts "
                                      "JOIN budget_groups USING (attempt) ORDER BY budget_groups.rowid, scope")
            case["objects"] = rows_of(side.config["path"], "SELECT state, count(*) FROM response_objects GROUP BY state ORDER BY state")
            lines.append(case)
    Path(out).write_text("".join(json.dumps(line, ensure_ascii=False) + "\n" for line in lines))
    print(f"{count} sequences, {sum(len(c['steps']) for c in lines[1:])} steps, source {source[:12]}")


if __name__ == "__main__":
    main(sys.argv[1], int(sys.argv[2]))
