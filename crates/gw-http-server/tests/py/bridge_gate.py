"""The Python gateway behind examples/front, for ../../../../../blood/conform:

    python conform.py --reference python --cmd "python .../tests/py/bridge_gate.py {config}"

Python runs as the hybrid prototype starts it, with its backend.py unchanged.
"""
import os, subprocess, sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
LAB = HERE.parents[4] / "blood"
os.environ.setdefault("GATEWAY_SRC", str(LAB.parent / "src"))
os.environ.setdefault("BENCH_DECODER", "stdlib")
sys.path[:0] = [str(LAB / "hybrid/tests")]
import hybrid_gate


def front(c, root):
    binary = os.environ.get("FRONT", str(HERE.parents[1] / "out/front"))
    return subprocess.Popen([binary, c["listen"], str(root / "python.sock"), str(c["workers"])])


hybrid_gate.front = front
if __name__ == "__main__":
    sys.exit(hybrid_gate.main())
