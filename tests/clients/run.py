from __future__ import annotations

import argparse
import json
import os
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from shutil import which

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT))

from tests.clients.agents import run_claude, run_codex, run_cursor
from tests.clients.cells import Cell, as_rows, blocked, failed
from tests.clients.library import run_langchain, run_openai_js, run_openai_python

TOKEN = "offline-only-gateway-token"
MODELS = {"chat": "openai/gpt-4o-mini", "writer": "anthropic/claude-sonnet-4-5"}
SCENARIOS = ("chat", "stream", "tools", "errors")


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def wait_ready(base: str, timeout: float = 15) -> None:
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(base.rstrip("/") + "/health/readiness", timeout=1) as response:
                if response.status == 200:
                    return
        except (urllib.error.URLError, TimeoutError) as exc:
            last = exc
        time.sleep(0.1)
    raise RuntimeError(f"gateway did not become ready: {last}")


def versions() -> dict[str, str]:
    found = {}
    for name, command in (
        ("claude", ["claude", "--version"]),
        ("codex", ["codex", "--version"]),
        ("cursor-agent", ["cursor-agent", "--version"]),
        ("node", ["node", "--version"]),
        ("python", [sys.executable, "--version"]),
    ):
        if which(command[0]) is None and command[0] != sys.executable:
            found[name] = "missing"
            continue
        try:
            found[name] = subprocess.check_output(command, text=True, stderr=subprocess.STDOUT).strip()
        except (OSError, subprocess.CalledProcessError):
            found[name] = "missing"
    try:
        from importlib.metadata import version

        for package in ("openai", "anthropic", "langchain-openai"):
            found[package] = version(package)
    except Exception:
        pass
    return found


def start_python(mode: str, port: int) -> subprocess.Popen[str]:
    env = os.environ.copy()
    env["FORGEBENCH_CLIENT_PORT"] = str(port)
    env["FORGEBENCH_GATEWAY_TOKEN"] = os.environ.get("FORGEBENCH_GATEWAY_TOKEN", TOKEN)
    env.pop("FORGEBENCH_CLIENT_MOCK", None)
    if mode == "mock":
        env["FORGEBENCH_GATEWAY_MODELS"] = json.dumps(MODELS)
        env["FORGEBENCH_CLIENT_MOCK"] = "1"
        env["OPENAI_API_KEY"] = env.get("OPENAI_API_KEY") or "offline-only-provider-placeholder"
        env["ANTHROPIC_API_KEY"] = env.get("ANTHROPIC_API_KEY") or "offline-messages-provider"
    else:
        env["FORGEBENCH_GATEWAY_MODELS"] = os.environ["FORGEBENCH_GATEWAY_MODELS"]
    return subprocess.Popen(
        [sys.executable, str(Path(__file__).with_name("serve.py"))],
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )


def rust_binary() -> str | None:
    configured = os.environ.get("FORGEBENCH_RUST_GATEWAY")
    if configured and Path(configured).exists():
        return configured
    return which("forgebench-gateway-rs")


def rust_cells(mode: str) -> list[Cell]:
    binary = rust_binary()
    reason = (
        "No runnable Rust gateway is in this workspace. gateway_accel is a CPython extension. "
        "Set FORGEBENCH_RUST_GATEWAY to a binary to run this column."
        if binary is None
        else f"Rust binary found at {binary}, but this suite has no Rust serve contract yet."
    )
    clients = ("openai-python", "openai-js", "langchain", "claude-code", "codex", "cursor")
    return [blocked(client, "matrix", "rust", mode, reason) for client in clients]


def run_matrix(base: str, token: str, build: str, mode: str) -> list[Cell]:
    cells: list[Cell] = []
    cells.extend(run_openai_python(base, token, build, mode))
    cells.extend(run_openai_js(base, token, build, mode))
    cells.extend(run_langchain(base, token, build, mode))
    cells.extend(run_claude(base, token, build, mode))
    cells.extend(run_codex(base, token, build, mode))
    cells.extend(run_cursor(build, mode))
    return cells


def write_report(path: Path, payload: dict) -> None:
    path.mkdir(parents=True, exist_ok=True)
    (path / "report.json").write_text(json.dumps(payload, indent=2) + "\n")
    lines = [
        "# Client end-to-end report",
        "",
        f"Mode: {payload['mode']}",
        f"Host: {payload['host']}",
        f"Commit: {payload['commit']}",
        "",
        "| Client | Scenario | Build | Status | Detail |",
        "| --- | --- | --- | --- | --- |",
    ]
    for cell in payload["cells"]:
        detail = cell["detail"].replace("|", "/").replace("\n", " ")[:160]
        lines.append(
            f"| {cell['client']} | {cell['scenario']} | {cell['build']} | {cell['status']} | {detail} |"
        )
    counts = payload["summary"]
    lines.extend(
        [
            "",
            f"Pass {counts['pass']}. Fail {counts['fail']}. Blocked {counts['blocked']}.",
            "",
        ]
    )
    (path / "report.md").write_text("\n".join(lines))


def git_commit() -> str:
    try:
        return subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip()
    except (OSError, subprocess.CalledProcessError):
        return "unknown"


def live_ready() -> str | None:
    missing = [
        name
        for name in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "FORGEBENCH_GATEWAY_MODELS")
        if not os.environ.get(name)
    ]
    if missing:
        return "live mode needs " + ", ".join(missing)
    return None


def main() -> int:
    parser = argparse.ArgumentParser(description="Drive named clients through the gateway and write a report.")
    parser.add_argument("--mode", choices=("mock", "live"), default="mock")
    parser.add_argument("--out", default=str(ROOT / "client-e2e-out"))
    args = parser.parse_args()
    mode = args.mode
    token = os.environ.get("FORGEBENCH_GATEWAY_TOKEN", TOKEN)
    external = os.environ.get("FORGEBENCH_GATEWAY_URL")
    process = None
    cells: list[Cell] = []
    host = external or ""
    try:
        live_block = live_ready() if mode == "live" and not external else None
        if live_block:
            cells = [
                blocked(client, scenario, "python", mode, live_block)
                for client in ("openai-python", "openai-js", "langchain", "claude-code", "codex", "cursor")
                for scenario in SCENARIOS
            ]
        else:
            if external:
                host = external.rstrip("/")
                wait_ready(host)
            else:
                port = free_port()
                host = f"http://127.0.0.1:{port}"
                process = start_python(mode, port)
                wait_ready(host)
            try:
                cells = run_matrix(host, token, "python", mode)
            except Exception as exc:
                cells = [failed("suite", "run", "python", mode, f"{type(exc).__name__}: {exc}")]
        cells.extend(rust_cells(mode))
    finally:
        if process is not None:
            process.terminate()
            try:
                process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                process.kill()
    summary = {status: sum(cell.status == status for cell in cells) for status in ("pass", "fail", "blocked")}
    payload = {
        "mode": mode,
        "host": host,
        "commit": git_commit(),
        "versions": versions(),
        "summary": summary,
        "cells": as_rows(cells),
    }
    out = Path(args.out)
    write_report(out, payload)
    print((out / "report.md").read_text())
    return 1 if summary["fail"] else 0


if __name__ == "__main__":
    raise SystemExit(main())
