"""Exchange records with the real `cryptography` package, which the image of the tests may lack.

On a machine with it:      python real.py make DIR
Where the tests run:       python real.py use DIR
On the first machine:      python real.py verify DIR
"""

import json
import sys
from pathlib import Path

import cryptography
from cryptography.fernet import Fernet

from common import LEDGER_KEY, Python, Rust, config, copy, dump, template
from kill import create, use


def text_of(answer):
    assert answer["status"] == 200, answer
    return json.loads(answer["body"])["output"][0]["content"][0]["text"]


def read(engine, handle, n):
    assert text_of(engine.do(do="call", **use("GET", handle, n))) == f"answer {n}"


def main(step, folder):
    folder = Path(folder)
    notes = folder / "notes.json"
    if step == "use":
        # The mounted folder has another owner, and SQLite wants a real local disk.
        note = json.loads(notes.read_text())
        copy(folder / "state", Path("/dev/shm/state"))
        engine, settings = Rust(), config(Path("/dev/shm/state"), note["ledger_id"])
        assert engine.do(do="open", **settings) is True
        first, second = note["handles"]
        read(engine, first, 1)
        read(engine, second, 2)
        note["handles"] = [first]
        for n, parent in ((3, first), (4, None)):
            answer = engine.do(do="call", **create(n, parent=parent))
            assert text_of(answer) == f"answer {n}"
            note["handles"].append(json.loads(answer["body"])["id"])
        assert engine.do(do="call", **use("DELETE", second, 2))["status"] == 200
        note["deleted"] = second
        engine.close()
        for name in ("ledger/spend.db", "keys/keys.db"):
            (folder / "state" / name).write_bytes((Path("/dev/shm/state") / name).read_bytes())
        notes.write_text(json.dumps(note))
        print("native read 2, continued 1, created 1 and deleted 1")
        return
    print("cryptography", cryptography.__version__)
    engine = Python()
    if step == "make":
        ledger_id, _ = template(folder / "state")
        assert engine.do(do="open", **config(folder / "state", ledger_id)) is True
        answers = [engine.do(do="call", **create(n)) for n in (1, 2)]
        assert [text_of(answer) for answer in answers] == ["answer 1", "answer 2"]
        notes.write_text(json.dumps({"ledger_id": ledger_id, "handles": [
            json.loads(answer["body"])["id"] for answer in answers]}))
        return
    note = json.loads(notes.read_text())
    settings = config(folder / "state", note["ledger_id"])
    assert engine.do(do="open", **settings) is True
    for handle, n in zip(note["handles"], (1, 3, 4)):
        read(engine, handle, n)
    assert text_of(engine.do(do="call", **create(5, parent=note["handles"][2]))) == "answer 5"
    assert engine.do(do="call", **use("GET", note["deleted"], 2))["status"] == 404
    assert len(dump(settings["path"], Fernet(LEDGER_KEY))["objects"]) == 4
    print("Python read 3 and continued what native created")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
