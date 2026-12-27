"""The same envelopes with the real `cryptography` package, which the build image lacks.

1. In the image:  real.py make DIR      native fills a database
2. On the host:   real.py read DIR      Python reads it with the real package and adds to it
3. In the image:  real.py check DIR     native reads what Python added
"""
import json
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
KEY, OWNER, ROUTE = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=", "0" * 64, "1" * 64


def main():
    action, root = sys.argv[1], Path(sys.argv[2]).resolve()
    sys.path.insert(0, str(HERE))
    if action == "read":
        sys.path = [p for p in sys.path if "shim" not in p] + [str(HERE.parents[4] / "wt-rc5")]
        import cryptography
        from cryptography.fernet import Fernet
        from forgebench_gateway.gateway_core.batch_store import BatchStore

        assert "shim" not in cryptography.__file__
        told = json.loads((root / "told.json").read_text())
        store = BatchStore(root / "spend.db", told["ledger_id"], KEY)
        file = store.file(told["owner"], told["file"])
        job = store.job(told["owner"], told["batch"])
        assert job.phase == "done" and job.input_handle == file.handle and store.file(told["owner"], job.output)
        assert Fernet(KEY).decrypt(told["token"].encode()) == b"from native"
        added = store.add_file(OWNER, ROUTE, "file-FromPython", 5, 6, 7, {"model": "chat", "text": "caf\u00e9"})
        told.update(added=added.handle, back=Fernet(KEY).encrypt(b"from python").decode())
        (root / "told.json").write_text(json.dumps(told))
        print("read with cryptography", cryptography.__version__)
        return
    import random

    import common
    from kill import rows
    from provider import CHAT, Provider

    assert common.STORAGE_KEY == KEY
    provider = Provider()
    if action == "make":
        root.mkdir()
        site = common.Site(root)
        site.register("ka", "a")
        side = common.Native(site, provider)
        file = json.loads(common.upload(side, "ka", rows(CHAT, 3))[2])["id"]
        batch = json.loads(common.create(side, "ka", file, CHAT, {"a": "\u00e9"})[2])["id"]
        provider.advance("batch_R2", random.Random(3), "completed")
        assert side.poll() == {"ok": True}
        [(owner,)] = site.sql("SELECT owner FROM batch_jobs")
        token = side.check("encrypt", b"from native", key=KEY)["ok"]
        (root / "told.json").write_text(json.dumps(dict(ledger_id=site.ledger_id, owner=owner, file=file, batch=batch, token=token)))
    else:
        told = json.loads((root / "told.json").read_text())
        site = common.Site.__new__(common.Site)
        site.budget, site.keys_path, site.ledger_id, site.daily = root / "spend.db", root / "keys.db", told["ledger_id"], common.DAILY
        site.max_bytes, site.max_lines = 1000, 5
        side = common.Native(site, provider)
        assert side.check("decrypt", told["back"].encode(), key=KEY) == {"ok": "from python"}
        shown = side.check("file", b"", key=KEY, path=str(site.budget), ledger_id=site.ledger_id, owner=OWNER, handle=told["added"])
        assert shown["ok"] == {"model": "chat", "text": "caf\u00e9"}, shown
        print("native read what Python wrote")
    side.close()


main()
