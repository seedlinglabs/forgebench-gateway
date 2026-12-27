"""Exercise a real standalone HTTP gateway with a synthetic, loopback-only provider."""

import argparse
import asyncio
import json
import os
import platform
import secrets
import subprocess
import sys
import time
from contextlib import ExitStack, contextmanager
from dataclasses import replace
from http.client import HTTPConnection
from importlib.metadata import version
from pathlib import Path
from tempfile import TemporaryDirectory

MODEL = "gpt-4o-mini"
POLICY_OPTIONS = "valkey_budget_allowances", "valkey_pipeline"


def require_loopback():
    if {p.name for p in Path("/sys/class/net").iterdir()} != {"lo"}:
        raise SystemExit("Run this benchmark in Docker with --network none.")


def traced(app):
    from contextvars import ContextVar
    from starlette.requests import Request
    from forgebench_gateway.providers.aiohttp_transport import AiohttpTransport as T
    now, rows, cur = time.perf_counter, [], ContextVar("t")
    body, send = Request.body, T.handle_async_request
    async def read(self):
        r = await body(self); cur.get().setdefault("body", now()); return r
    async def fwd(self, q):
        cur.get()["send"] = now()
        try: return await send(self, q)
        finally: cur.get()["headers"] = now()
    Request.body, T.handle_async_request = read, fwd
    async def wrap(scope, receive, send):
        if scope["type"] != "http": return await app(scope, receive, send)
        t = {"in": now()}; cur.set(t)
        await app(scope, receive, send)
        if "headers" in t:
            rows.append(t)
            if len(rows) % 60 == 0:
                last = rows[-60:]; med = lambda a, b: round(sorted((r[b] - r[a]) * 1000 for r in last)[30], 3)
                print("TRACE upload_in", med("in", "body"), "work", med("body", "send"), "upload_out", med("send", "headers"), file=sys.stderr, flush=True)
    return wrap


def gateway():
    require_loopback()
    from forgebench_gateway.providers.openai_chat import FAMILIES
    from forgebench_gateway.embedding import from_environment

    os.environ.update(
        FORGEBENCH_GATEWAY_MODELS=json.dumps({MODEL: f"openai/{MODEL}"}),
        OPENAI_API_KEY="synthetic-provider",
        FORGEBENCH_GATEWAY_HTTP_TRANSPORT="aiohttp",
        FORGEBENCH_GATEWAY_JSON_DECODER=os.environ.get("BENCH_DECODER", "msgspec"),
        FORGEBENCH_GATEWAY_MAX_ATTEMPTS="1",
    )
    FAMILIES["openai"] = replace(
        FAMILIES["openai"], api_base="http://127.0.0.1:8000/v1"
    )
    if limit := int(os.environ.get("BENCH_HIWATER", 0)):
        import uvicorn.protocols.http.httptools_impl as impl
        impl.HIGH_WATER_LIMIT = limit
    app = from_environment()
    if os.environ.get("BENCH_TRACE"):
        app = traced(app)
    if os.environ.get("BENCH_GC"):
        import gc
        gc.collect(); gc.freeze(); gc.set_threshold(50_000, 20, 100)
    return app


@contextmanager
def service(command, cores, *, stdout=subprocess.DEVNULL):
    # Children inherit CPU affinity, including the gateway's worker pool.
    original = os.sched_getaffinity(0)
    try:
        os.sched_setaffinity(0, cores)
        process = subprocess.Popen(command, stdout=stdout)
    finally:
        os.sched_setaffinity(0, original)
    try:
        yield process
    finally:
        process.terminate()
        try:
            process.wait(timeout=10)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()


@contextmanager
def valkey(command, cores):
    with service(command, cores, stdout=sys.stderr) as process:
        yield
    if process.returncode:
        raise SystemExit(f"Valkey exited with status {process.returncode}.")


def probe(token):
    conn = HTTPConnection("127.0.0.1", 8080, timeout=2)
    try:
        conn.request(
            "POST",
            "/v1/chat/completions",
            json.dumps(
                {
                    "model": MODEL,
                    "max_tokens": 256,
                    "messages": [{"role": "user", "content": "Hi"}],
                }
            ),
            {"Content-Type": "application/json", "Authorization": f"Bearer {token}"},
        )
        response = conn.getresponse()
        return response.status, response.read()
    finally:
        conn.close()


def ready(processes):
    deadline = time.monotonic() + 30
    while time.monotonic() < deadline:
        if any(p.poll() is not None for p in processes):
            raise SystemExit("A benchmark service exited during startup.")
        try:
            status, body = probe(os.environ["BENCH_TOKEN"])
        except OSError:
            time.sleep(0.2)
            continue
        if status == 200:
            content = json.loads(body)["choices"][0]["message"]["content"]
            if content != "This is a mocked response from the OpenAI mocker server.":
                raise SystemExit("Unexpected mock response.")
            if probe("wrong-key")[0] != 401:
                raise SystemExit("Expected HTTP 401 for an invalid key.")
            return
        time.sleep(0.2)
    raise SystemExit("Gateway failed the end-to-end readiness check.")


def measure(args, cpus, mock_cpus):
    # The driver's selector names a request template. Port 8080 belongs to ForgeBench.
    command = [
        "load",
        "-provider",
        "bifrost",
        "-host",
        "127.0.0.1",
        "-rate",
        str(args.rate),
        "-duration",
        str(args.duration),
        # The driver applies this timeout to the entire attack as well as each call.
        "-timeout",
        str(args.duration + 30),
        "-output",
        "results.json",
    ]
    if args.long_prompt:
        command.append("-big-payload")
    if args.policy:
        command.extend(["-max-output-tokens", "256"])
    os.sched_setaffinity(0, cpus[-2:])
    with TemporaryDirectory() as temp:
        root = Path(temp)
        (root / ".env").write_text("BIFROST_PORT=8080\n")
        try:
            subprocess.run(
                command,
                cwd=root,
                stdout=subprocess.DEVNULL,
                check=True,
                timeout=args.duration + 45,
            )
        except subprocess.TimeoutExpired:
            raise SystemExit(
                "Load generator stalled. No complete report available."
            ) from None
        data = json.loads((root / "results.json").read_bytes())["bifrost"]
    count = data["requests"]
    ok = data["status_code_counts"].get("200", 0)
    scheduled = args.rate * args.duration
    report = {
        "gateway": "ForgeBench Gateway",
        "workload": "long prompt" if args.long_prompt else "short chat",
        "timestamp": data["timestamp"],
        "architecture": platform.machine(),
        "python": platform.python_version(),
        "versions": {
            lib: version(lib)
            for lib in ("uvicorn", "uvloop", "httptools", "httpx", "aiohttp", "msgspec")
        },
        "workers": args.workers,
        "cpus": {
            "gateway": cpus[: args.workers],
            "driver": cpus[-2:],
            "mock": mock_cpus,
            "valkey": cpus[-3:-2] if args.policy == "budget" else [],
        },
        "policy": args.policy or "token (original workload)",
        "max_output_tokens": data["max_output_tokens"],
        "duration_s": args.duration,
        "target_rps": args.rate,
        "successful_rps": data["throughput_rps"],
        "scheduled": scheduled,
        "requests": count,
        "http_200": ok,
        "status_counts": data["status_code_counts"],
        "errors": data["drop_reasons"],
        "input_tokens_estimate": data["input_tokens"],
        "mean_request_bytes": round(data["request_bytes"], 1),
        "mean_reply_bytes": round(data["reply_bytes"], 1),
        "full_response_ms": {
            p: round(data[f"{p}_latency_ms"], 4) for p in ("p50", "p90", "p95", "p99")
        },
    }
    if args.policy == "budget":
        report["appendfsync"] = args.appendfsync or "off"
        report["policy_options"] = sorted(chosen(args))
    return report


def chosen(args):
    return {field: True for field in POLICY_OPTIONS if getattr(args, field)}


def check_traffic(report):
    if (
        not report["requests"]
        or report["requests"] != report["http_200"]
        or report["errors"]
        or report["http_200"] < 0.99 * report["scheduled"]
        or report["successful_rps"] < 0.99 * report["target_rps"]
    ):
        raise SystemExit(
            "Errors or insufficient traffic. Do not use this latency as a capacity result."
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rate", type=int, default=1000, help="requests per second")
    parser.add_argument(
        "--duration", type=int, default=60, help="measurement time in seconds"
    )
    parser.add_argument("--workers", type=int, default=4)
    parser.add_argument("--long-prompt", action="store_true")
    parser.add_argument(
        "--policy",
        choices=["token", "key", "budget"],
        help="Compare policies with the same output cap and fixed mock usage.",
    )
    parser.add_argument(
        "--appendfsync",
        choices=["off", "everysec", "always"],
        help="Valkey append-only log policy for --policy budget (default: off).",
    )
    for field in POLICY_OPTIONS:
        parser.add_argument(
            "--" + field.replace("_", "-"), action="store_true", help=f'Set "{field}": true for --policy budget.',
        )
    args = parser.parse_args()
    if any(getattr(args, field) for field in POLICY_OPTIONS) and args.policy != "budget":
        parser.error("Valkey client options require --policy budget.")
    if args.appendfsync and args.policy != "budget":
        parser.error("--appendfsync requires --policy budget.")
    if min(args.rate, args.duration, args.workers) <= 0:
        parser.error("Rate, duration and worker count must be positive.")
    require_loopback()
    cpus = sorted(os.sched_getaffinity(0))
    if len(cpus) < args.workers + 4:
        parser.error(
            "Allow one CPU per worker plus four for the driver, mock and policy store."
        )
    if args.policy == "budget" and args.rate * args.duration > 500_000:
        parser.error("The disposable Valkey ledger is sized for up to 500,000 calls.")
    persist = args.appendfsync in {"everysec", "always"}
    report = {"checks_passed": False}
    try:
        with TemporaryDirectory(dir="/var/tmp" if persist else None) as ledger:
            run(args, cpus, ledger, report)
        report["checks_passed"] = True
    finally:
        if "requests" in report:
            print(json.dumps(report, indent=2))


def run(args, cpus, ledger, report):
    os.environ["BENCH_TOKEN"] = secrets.token_hex(32)
    server = [
        sys.executable,
        "-m",
        "uvicorn",
        *(["floor:app"] if os.environ.get("BENCH_FLOOR") else ["chat:gateway", "--factory"]),
        "--port",
        "8080",
        "--workers",
        str(args.workers),
        "--loop",
        "uvloop",
        "--http",
        "httptools",
        "--no-access-log",
        "--log-level",
        "warning",
        *(["--no-proxy-headers"] if os.environ.get("BENCH_NOPROXY") else []),
        "--timeout-keep-alive",
        "75",
    ]
    mock = ["mock", "-port", "8000"]
    shared = args.policy == "budget"
    fsync = args.appendfsync or "off"
    input_tokens = 13082 if args.long_prompt else 72
    import policy

    with ExitStack() as stack:
        if args.policy:
            mock.extend(
                [
                    "-input-tokens",
                    str(input_tokens),
                    "-output-tokens",
                    str(policy.OUTPUT_TOKENS),
                ]
            )
        if shared:
            command = [
                "valkey-server",
                "--loglevel",
                "warning",
                "--bind",
                "127.0.0.1",
                "--dir",
                ledger,
                "--appendonly",
                "no" if fsync == "off" else "yes",
                "--save",
                "",
                "--maxmemory",
                "512mb",
                "--maxmemory-policy",
                "noeviction",
            ]
            if fsync != "off":
                command.extend(["--appendfsync", fsync])
            stack.enter_context(valkey(command, cpus[-3:-2]))
        if args.policy in {"key", "budget"}:
            root = stack.enter_context(TemporaryDirectory())
            policy.configure(Path(root), MODEL, os.environ["BENCH_TOKEN"], shared, **chosen(args))
        else:
            os.environ["FORGEBENCH_GATEWAY_TOKEN"] = os.environ["BENCH_TOKEN"]
        # In every matched run, reserve the second mock CPU for Valkey alone.
        mock_cpus = cpus[-4:-3] if args.policy else cpus[-4:-2]
        provider = stack.enter_context(service(mock, mock_cpus))
        app = stack.enter_context(service(server, cpus[: args.workers]))
        ready((app, provider))
        time.sleep(3)
        if shared:
            policy.check_storage(asyncio.run(policy.storage_info()), fsync)
            before = asyncio.run(policy.balances())
        report.update(measure(args, cpus, mock_cpus))
        if shared:
            report["storage"] = asyncio.run(policy.storage_info())
            policy.check_storage(report["storage"], fsync)
        check_traffic(report)
        if shared:
            report["settlement"] = policy.reconcile(
                before, report["http_200"], input_tokens
            )

    if shared and fsync != "off":
        # Reload the same ledger without provisioning balances or sending probes.
        with valkey(command, cpus[-3:-2]):
            policy.check_storage(asyncio.run(policy.storage_info()), fsync)
            policy.reconcile(before, report["http_200"], input_tokens)
        report["storage"]["clean_restart_verified"] = True


if __name__ == "__main__":
    main()
