"""Compare how worker processes share open-loop bursts, with a stub provider.

burst.py uvicorn,deal --rate 11000 --hot 6

Needs Linux and 8 CPUs: four for workers, one for the provider, two for clients.
Each client reuses its latest idle connection first, as Go's HTTP client does.
"""

import argparse
import asyncio
import json
import os
import random
import subprocess
import sys
import time

import uvloop

TOKEN = "bench-" + "x" * 40
BODY = json.dumps({
    "id": "c", "object": "chat.completion", "created": 1, "model": "gpt-4o-mini",
    "choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"}, "finish_reason": "stop"}],
    "usage": {"prompt_tokens": 1000, "completion_tokens": 50, "total_tokens": 1050},
}).encode()
REPLY = b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: %d\r\n\r\n%s" % (len(BODY), BODY)
SERVERS = {
    "uvicorn": [
        "-m", "uvicorn", "chat:gateway", "--factory", "--port", "8080", "--workers", "4", "--no-access-log",
        "--log-level", "warning", "--no-proxy-headers", "--timeout-keep-alive", "75",
    ],
    "deal": ["balance.py", "deal", "4"],
}


class Messages(asyncio.Protocol):
    """Split a stream into HTTP messages that carry a content-length."""

    buffer = b""

    def connection_made(self, transport):
        self.transport = transport

    def data_received(self, data):
        self.buffer += data
        while (head := self.buffer.find(b"\r\n\r\n")) >= 0:
            length = self.buffer[:head].lower().split(b"content-length:")[1].split(b"\r\n")[0]
            end = head + 4 + int(length)
            if len(self.buffer) < end:
                return
            message, self.buffer = self.buffer[:end], self.buffer[end:]
            self.message(message)


async def stub(delay):
    class Stub(Messages):
        def message(self, _):
            if delay:
                asyncio.get_running_loop().call_later(delay, self.transport.write, REPLY)
            else:
                self.transport.write(REPLY)

    server = await asyncio.get_running_loop().create_server(Stub, "127.0.0.1", 8000, backlog=4096)
    await server.serve_forever()


async def load(args):
    loop, rng = asyncio.get_running_loop(), random.Random(args.seed)
    text = json.dumps({
        "model": "gpt-4o-mini", "max_tokens": 256, "messages": [{"role": "user", "content": "word " * 80}],
    }).encode()
    request = (
        b"POST /v1/chat/completions HTTP/1.1\r\nhost: gateway\r\ncontent-type: application/json\r\n"
        b"authorization: Bearer %s\r\ncontent-length: %d\r\n\r\n%s" % (TOKEN.encode(), len(text), text)
    )
    clients = [[] for _ in range(args.clients // 2)]
    took, failed, opening = [], 0, set()
    begin = loop.time() + 0.5

    class Client(Messages):
        idle: list
        due = None

        def send(self, due):
            self.due = due
            self.transport.write(request)

        def message(self, message):
            nonlocal failed
            if not message.startswith(b"HTTP/1.1 200"):
                failed += 1
            elif self.due > begin + 1:
                took.append((loop.time() - self.due) * 1000)
            self.due = None
            self.idle.append(self)

        def connection_lost(self, exc):
            nonlocal failed
            if self.due is not None:
                failed += 1
            elif self in self.idle:
                self.idle.remove(self)

    async def open_and_send(idle, due):
        _, client = await loop.create_connection(Client, "127.0.0.1", 8080)
        client.idle = idle
        client.send(due)

    def burst(due, count):
        for _ in range(count):
            # Hot clients send half of all requests.
            hot = args.hot and rng.random() < 0.5
            idle = clients[rng.randrange(args.hot // 2)] if hot else rng.choice(clients)
            if idle:
                idle.pop().send(due)
            else:
                task = loop.create_task(open_and_send(idle, due))
                opening.add(task)
                task.add_done_callback(opening.discard)

    at, sent = 0.0, 0
    while at < args.secs:
        count = min(40, 1 + int(rng.expovariate(1 / (args.burst - 0.5))))
        loop.call_at(begin + at, burst, begin + at, count)
        sent += count
        at += rng.expovariate(args.rate / 2 / args.burst)
    await asyncio.sleep(args.secs + 2)
    print(json.dumps({"took": took, "sent": sent, "failed": failed}))


def cpu_seconds(root):
    used = {}
    for pid in filter(str.isdigit, os.listdir("/proc")):
        try:
            with open(f"/proc/{pid}/stat") as file:
                fields = file.read().rsplit(")", 1)[1].split()
        except OSError:
            continue
        if root in (int(pid), int(fields[1])):
            used[pid] = (int(fields[11]) + int(fields[12])) / os.sysconf("SC_CLK_TCK")
    return used


def pinned(cpus, *command, **kwargs):
    return subprocess.Popen(["taskset", "-c", cpus, sys.executable, *command], **kwargs)


def trial(arm, args):
    env = {**os.environ, "FORGEBENCH_GATEWAY_TOKEN": TOKEN, "BENCH_APP": "chat:gateway"}
    provider = pinned("4", __file__, "stub", "--delay", str(args.delay))
    server = pinned("0-3", *SERVERS[arm], env=env)
    try:
        time.sleep(3)
        options = [x for k in ("rate", "secs", "clients", "burst", "hot") for x in (f"--{k}", str(getattr(args, k)))]
        drivers = [
            pinned(str(5 + i), __file__, "load", *options, "--seed", str(args.seed + i), stdout=subprocess.PIPE)
            for i in range(2)
        ]
        time.sleep(2.5)
        before, start = cpu_seconds(server.pid), time.monotonic()
        time.sleep(args.secs - 1.7)
        after, wall = cpu_seconds(server.pid), time.monotonic() - start
        rows = [json.loads(d.communicate(timeout=60)[0]) for d in drivers]
    finally:
        server.terminate()
        server.wait(30)
        provider.kill()
        provider.wait()
    took = sorted(t for r in rows for t in r["took"])
    return {
        "arm": arm, **{f"p{q}_ms": round(took[len(took) * q // 100], 2) for q in (50, 90, 99)},
        "cores": sorted((round((after[p] - before.get(p, 0)) / wall, 2) for p in after), reverse=True)[:4],
        "sent": sum(r["sent"] for r in rows), "failed": sum(r["failed"] for r in rows),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("arms", help="comma-separated: uvicorn, deal")
    parser.add_argument("--rate", type=float, default=11000, help="mean requests per second")
    parser.add_argument("--secs", type=float, default=4)
    parser.add_argument("--delay", type=float, default=0, help="provider delay in seconds")
    parser.add_argument("--clients", type=int, default=100)
    parser.add_argument("--burst", type=float, default=6, help="mean requests that arrive together")
    parser.add_argument("--hot", type=int, default=0, help="clients that send half of all requests, an even number")
    parser.add_argument("--rounds", type=int, default=1)
    parser.add_argument("--seed", type=int, default=1)
    args = parser.parse_args()
    if args.arms == "stub":
        uvloop.run(stub(args.delay))
    elif args.arms == "load":
        uvloop.run(load(args))
    else:
        for _ in range(args.rounds):
            for arm in args.arms.split(","):
                print(json.dumps(trial(arm, args)), flush=True)
            args.seed += 10


if __name__ == "__main__":
    main()
