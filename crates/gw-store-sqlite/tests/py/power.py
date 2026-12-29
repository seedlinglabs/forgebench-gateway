"""Cut the power right after an acknowledgement. The hold, the settlement and the revocation
must survive. usage: power.py
"""

import os
import subprocess
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory

from common import Rust, sql

CAPS = [{"scope": "client:a", "daily": "1000", "monthly": "5000"}]
SHIM = f"/tmp/power-{os.getpid()}.so"
subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-o", SHIM, Path(__file__).with_name("power.c"), "-ldl"], check=True)


def cut_after(path, steps):
    rust = Rust({"LD_PRELOAD": SHIM})
    for command, fields in steps:
        answer = rust.do(command, path, **fields)
        assert not (isinstance(answer, dict) and "error" in answer), (command, answer)
    rust.process.kill()
    rust.process.wait()
    journal = Path(f"{path}-journal.volatile")
    if journal.exists():
        journal.rename(f"{path}-journal")


failed = []
with TemporaryDirectory() as root:
    path = Path(root) / "spend.db"
    hold = {"attempt": "a" * 32, "estimate": "10", "caps": CAPS}
    cut_after(path, [("prepare", {}), ("reserve", hold)])
    if [("10", None)] * 2 != sql(path, "SELECT estimate, actual FROM budget_attempts"):
        failed.append("an acknowledged hold is gone")
        cut_after(path, [("prepare", {}), ("reserve", hold), ("balances", {"caps": CAPS})])
        Rust().do("prepare", path)
    cut_after(path, [("prepare", {}), ("settle", {**hold, "actual": "7"})] if not failed else [("prepare", {})])
    if [("7",)] * 2 != sql(path, "SELECT actual FROM budget_attempts"):
        failed.append("an acknowledged settlement is gone")
    path = Path(root) / "keys.db"
    cut_after(path, [("keys_open", {"create": True}), ("register", {"key": "k", "client": "a", "models": ["m"]}),
                     ("lookup", {"digest": "0" * 64})])
    if not sql(path, "SELECT 1 FROM client_keys"):
        failed.append("an acknowledged key is gone")
        sql(path, "SELECT 1")
        rust = Rust()
        rust.do("keys_open", path, create=True)
        rust.do("register", path, key="k", client="a", models=["m"])
        rust.close()
    cut_after(path, [("keys_open", {"create": True}), ("revoke", {"key": "k"})])
    rust = Rust()
    rust.do("keys_open", path, create=True)
    if rust.do("lookup", path, digest=sha256(b"k").hexdigest()) is not None:
        failed.append("a revoked key works again")
    rust.close()
assert not failed, failed
print("power: ok")
