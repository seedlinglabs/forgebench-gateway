from __future__ import annotations

import json
import os
import subprocess
import tempfile
from pathlib import Path
from shutil import which

from .cells import Cell, blocked, failed, passed


CHAT = "Reply with exactly: hello gateway"
TOOL = "USE_TOOL run echo lookup"


def _run(command: list[str], env: dict[str, str], timeout: int = 90) -> subprocess.CompletedProcess[str]:
    try:
        return subprocess.run(
            command,
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            stdin=subprocess.DEVNULL,
        )
    except subprocess.TimeoutExpired as exc:
        stdout = exc.stdout.decode() if isinstance(exc.stdout, bytes) else (exc.stdout or "")
        stderr = exc.stderr.decode() if isinstance(exc.stderr, bytes) else (exc.stderr or "")
        return subprocess.CompletedProcess(command, 124, stdout, stderr + f"\ntimeout after {timeout}s")


def probe_checked_messages(build: str, mode: str) -> Cell:
    import asyncio

    import httpx

    from forgebench_gateway.standalone import create_app
    from tests.clients.mock_provider import reply

    async def once() -> tuple[int, str]:
        app = create_app(
            mock_provider=reply,
            checked_messages=["writer"],
            tool_allowlists={"writer": ["Bash"]},
            environ={
                "FORGEBENCH_GATEWAY_MODELS": json.dumps({"writer": "anthropic/claude-sonnet-4-5"}),
                "FORGEBENCH_GATEWAY_TOKEN": "offline-only-gateway-token",
                "ANTHROPIC_API_KEY": "offline-messages-provider",
            },
        )
        async with app.router.lifespan_context(app):
            transport = httpx.ASGITransport(app=app)
            async with httpx.AsyncClient(transport=transport, base_url="http://gateway") as client:
                response = await client.post(
                    "/v1/messages?beta=true",
                    headers={
                        "Authorization": "Bearer offline-only-gateway-token",
                        "anthropic-version": "2023-06-01",
                        "anthropic-beta": "claude-code-20250219",
                    },
                    json={"model": "writer", "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]},
                )
                return response.status_code, response.text

    status, text = asyncio.run(once())
    detail = f"checked_messages stayed strict: HTTP {status} {text[:160]}"
    if status == 400:
        return blocked("claude-code", "checked_messages", build, mode, detail)
    return failed("claude-code", "checked_messages", build, mode, detail)


def run_claude(base: str, token: str, build: str, mode: str) -> list[Cell]:
    binary = which("claude")
    scenarios = ("chat", "stream", "tools", "errors", "messages", "checked_messages")
    if binary is None:
        return [blocked("claude-code", scenario, build, mode, "claude is not installed") for scenario in scenarios]
    cells = []
    with tempfile.TemporaryDirectory(prefix="claude-e2e-") as config:
        env = os.environ.copy()
        env.update(
            {
                "CLAUDE_CONFIG_DIR": config,
                "ANTHROPIC_BASE_URL": base.rstrip("/"),
                "ANTHROPIC_AUTH_TOKEN": token,
                "ANTHROPIC_API_KEY": "",
                "ANTHROPIC_MODEL": "writer",
                "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
                "CLAUDE_CODE_MAX_RETRIES": "0",
            }
        )
        chat = _run(
            [binary, "--bare", "-p", CHAT, "--model", "writer", "--output-format", "json", "--max-turns", "3"],
            env,
        )
        cells.append(_claude_text("chat", chat, build, mode))
        stream = _run(
            [
                binary,
                "--bare",
                "-p",
                CHAT,
                "--model",
                "writer",
                "--output-format",
                "stream-json",
                "--verbose",
                "--max-turns",
                "3",
            ],
            env,
        )
        cells.append(_claude_text("stream", stream, build, mode, streamed=True))
        tools = _run(
            [
                binary,
                "--bare",
                "-p",
                TOOL,
                "--model",
                "writer",
                "--output-format",
                "json",
                "--max-turns",
                "4",
                "--allowedTools",
                "Bash",
                "--dangerously-skip-permissions",
            ],
            env,
        )
        cells.append(_claude_text("tools", tools, build, mode))
        bad = env.copy()
        bad["ANTHROPIC_AUTH_TOKEN"] = "wrong-token"
        error = _run(
            [binary, "--bare", "-p", CHAT, "--model", "writer", "--output-format", "json", "--max-turns", "1"],
            bad,
            timeout=25,
        )
        failed_auth = error.returncode != 0 or _claude_error(error)
        cells.append(
            passed("claude-code", "errors", build, mode, (error.stdout or error.stderr)[-400:])
            if failed_auth
            else failed("claude-code", "errors", build, mode, error.stdout[-400:])
        )
        cells.append(_claude_text("messages", chat, build, mode))
        cells.append(probe_checked_messages(build, mode))
    return cells


def _claude_error(result: subprocess.CompletedProcess[str]) -> bool:
    try:
        payload = json.loads(result.stdout)
    except json.JSONDecodeError:
        return result.returncode != 0
    return bool(payload.get("is_error"))


def _claude_text(
    scenario: str,
    result: subprocess.CompletedProcess[str],
    build: str,
    mode: str,
    *,
    streamed: bool = False,
) -> Cell:
    detail = (result.stdout or result.stderr)[-500:]
    if result.returncode != 0:
        return failed("claude-code", scenario, build, mode, detail)
    text = result.stdout
    if streamed:
        text = "".join(
            json.loads(line).get("result") or json.loads(line).get("text") or ""
            for line in result.stdout.splitlines()
            if line.startswith("{")
        ) or result.stdout
    else:
        try:
            text = json.loads(result.stdout).get("result") or result.stdout
        except json.JSONDecodeError:
            text = result.stdout
    if scenario == "tools":
        ok = result.returncode == 0 and ("lookup" in text or "hello gateway" in text)
    else:
        ok = "hello gateway" in text
    return passed("claude-code", scenario, build, mode, text[-300:]) if ok else failed(
        "claude-code", scenario, build, mode, detail
    )


def run_codex(base: str, token: str, build: str, mode: str) -> list[Cell]:
    binary = which("codex")
    scenarios = ("chat", "stream", "tools", "errors", "responses", "store_true")
    if binary is None:
        return [blocked("codex", scenario, build, mode, "codex is not installed") for scenario in scenarios]
    cells = []
    with tempfile.TemporaryDirectory(prefix="codex-e2e-") as home:
        config = Path(home) / "config.toml"
        config.write_text(
            "\n".join(
                [
                    'model = "chat"',
                    'model_provider = "forgebench"',
                    "",
                    "[model_providers.forgebench]",
                    'name = "ForgeBench"',
                    f'base_url = "{base.rstrip("/")}/v1"',
                    'env_key = "FORGEBENCH_GATEWAY_TOKEN"',
                    'wire_api = "responses"',
                    "",
                ]
            )
        )
        env = os.environ.copy()
        env["CODEX_HOME"] = home
        env["FORGEBENCH_GATEWAY_TOKEN"] = token
        command = [
            binary,
            "exec",
            "--skip-git-repo-check",
            "--ephemeral",
            "--ignore-rules",
            "--ignore-user-config",
            "-c",
            'approval_policy="never"',
            "-c",
            'model="chat"',
            "-c",
            'model_provider="forgebench"',
            "-c",
            'model_providers.forgebench.name="ForgeBench"',
            "-c",
            f'model_providers.forgebench.base_url="{base.rstrip("/")}/v1"',
            "-c",
            'model_providers.forgebench.env_key="FORGEBENCH_GATEWAY_TOKEN"',
            "-c",
            'model_providers.forgebench.wire_api="responses"',
            "-C",
            home,
        ]
        chat = _run(command + [CHAT], env)
        cells.append(_codex_text("chat", chat, build, mode))
        cells.append(_codex_text("stream", chat, build, mode))
        cells.append(_codex_text("responses", chat, build, mode))
        tools = _run(command + [TOOL], env)
        tool_out = (tools.stdout or "") + (tools.stderr or "")
        cells.append(
            passed("codex", "tools", build, mode, tool_out[-400:])
            if tools.returncode == 0 and ("lookup" in tool_out or "hello gateway" in tool_out)
            else failed("codex", "tools", build, mode, tool_out[-400:])
        )
        bad = env.copy()
        bad["FORGEBENCH_GATEWAY_TOKEN"] = "wrong-token"
        error = _run(command + [CHAT], bad)
        cells.append(
            passed("codex", "errors", build, mode, ((error.stdout or "") + (error.stderr or ""))[-400:])
            if error.returncode != 0
            else failed("codex", "errors", build, mode, error.stdout[-400:])
        )
        cells.append(
            blocked(
                "codex",
                "store_true",
                build,
                mode,
                "Codex 0.179 sends store=false. Stored Responses stays an extra cell and needs the SQLite key registry.",
            )
        )
    return cells


def _codex_text(scenario: str, result: subprocess.CompletedProcess[str], build: str, mode: str) -> Cell:
    detail = ((result.stdout or "") + "\n" + (result.stderr or "")).strip()[-500:]
    ok = result.returncode == 0 and "hello gateway" in detail
    return passed("codex", scenario, build, mode, detail) if ok else failed("codex", scenario, build, mode, detail)


def run_cursor(build: str, mode: str) -> list[Cell]:
    evidence = os.environ.get("CURSOR_MANUAL_EVIDENCE")
    scenarios = ("chat", "stream", "tools", "errors")
    if evidence and Path(evidence).is_file():
        text = Path(evidence).read_text()
        return [
            passed("cursor", scenario, build, mode, f"manual evidence recorded in {evidence}")
            if scenario in text
            else blocked("cursor", scenario, build, mode, f"{evidence} does not record {scenario}")
            for scenario in scenarios
        ]
    return [
        blocked(
            "cursor",
            scenario,
            build,
            mode,
            "Cursor IDE override is manual. Fill tests/clients/cursor-manual.md and set CURSOR_MANUAL_EVIDENCE. cursor-agent --endpoint still talks to Cursor auth, and the mock gateway received no request.",
        )
        for scenario in scenarios
    ]
