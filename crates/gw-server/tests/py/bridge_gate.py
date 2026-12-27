"""The native gateway with a real Python behind it, from a lab CONFIG.json (../../../../../blood/SPEC.md).

    python bridge_gate.py CONFIG.json     PYTHON_ONLY=1 turns every native row off, BINARY names the lab build

Both halves use the same keys, policy and ledger. Python is started by the hybrid prototype's backend.py.
"""
import json, os, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
LAB = HERE.parents[4] / "blood"
os.environ.setdefault("GATEWAY_SRC", str(LAB.parent / "wt-rc5"))
os.environ.setdefault("BENCH_DECODER", "stdlib")
sys.path[:0] = [str(LAB / "hybrid/tests")]
import hybrid_gate

env = {}
configure = hybrid_gate.configure


def configured(c, root):
    env.update(configure(c, root))
    return env


def front(c, root):
    own = {k: v for k, v in env.items() if k.startswith("FORGEBENCH_GATEWAY_") or k.endswith("_API_KEY")}
    file = root / "native.json"
    file.write_text(json.dumps({**{k: v for k, v in c.items() if k not in ("policy", "env", "python_workers")}, "env": own,
        "python_socket": str(root / "python.sock"), "python_only": os.environ.get("PYTHON_ONLY") == "1"}))
    return subprocess.Popen([os.environ["BINARY"], str(file)])


def python(c, root, env):
    return subprocess.Popen([sys.executable, str(HERE / "half/backend.py"), str(root / "python.sock"), str(c.get("python_workers", c["workers"]))], env={**os.environ, **env})


hybrid_gate.configure, hybrid_gate.front, hybrid_gate.python = configured, front, python
if __name__ == "__main__":
    sys.exit(hybrid_gate.main())
