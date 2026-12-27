"""Compare the two ways to use threads: threads.py ROUNDS SECONDS CONNECTIONS RATE KIND...

Rounds alternate, and medians are shown, because other work shares the machine. A round starts only when
less than QUIET (default 0.3) of the CPU time is in use. `spread` is the CPU time of the busiest worker
thread divided by the average.
"""
import os, re, statistics, subprocess, sys, time
from pathlib import Path

OUT = Path(__file__).resolve().parents[2] / "out"


def threads(pid):
    ticks = []
    for task in Path(f"/proc/{pid}/task").iterdir():
        f = (task / "stat").read_text().rsplit(")", 1)[1].split()
        ticks.append(int(f[11]) + int(f[12]))
    return ticks


def trial(mode, seconds, connections, rate, kinds):
    server = subprocess.Popen(["taskset", "-c", "0-3", OUT / "echo", "127.0.0.1:9000", "4", mode], stdout=subprocess.DEVNULL)
    while subprocess.run(["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/9000"], stderr=subprocess.DEVNULL).returncode:
        time.sleep(0.05)
    load = subprocess.run(["taskset", "-c", "7-9", OUT / "load", "rate", "127.0.0.1:9000", rate, seconds, connections, *kinds],
                          capture_output=True, text=True, check=True).stdout
    used = threads(server.pid)
    server.terminate(); server.wait()
    row = {"cpu us": sum(used) * 1e4 / (float(rate) * float(seconds)), "spread": max(used) / (sum(used) / 4)}
    for line in load.splitlines():
        kind = line.split()[0]
        row |= {f"{kind} {p}": float(v) for p, v in re.findall(r"(p50|p99|p99\.9) +([\d.]+)", line)}
    return row


def in_use():
    def read():
        f = [int(x) for x in open("/proc/stat").readline().split()[1:9]]
        return sum(f), f[3] + f[4]
    a = read(); time.sleep(1); b = read()
    return 1 - (b[1] - a[1]) / (b[0] - a[0])


rounds, seconds, connections, rate, *kinds = sys.argv[1:]
rows = {"shared": [], "per-core": []}
for i in range(int(rounds)):
    while in_use() > float(os.environ.get("QUIET", 0.3)):
        time.sleep(5)
    for mode in sorted(rows, reverse=i % 2):
        rows[mode].append(trial(mode, seconds, connections, rate, kinds))
print(f"{connections} connections, {rate}/s, {' '.join(kinds)}: median of {rounds}, and rounds in which shared was lower")
for key in rows["shared"][0]:
    a, b = ([r[key] for r in rows[m]] for m in ("shared", "per-core"))
    print(f"  {key:24} shared {statistics.median(a):8.2f}   per-core {statistics.median(b):8.2f}   {sum(x < y for x, y in zip(a, b))}/{rounds}")
