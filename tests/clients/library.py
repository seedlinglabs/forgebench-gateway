from __future__ import annotations

import json
import os
import subprocess
from pathlib import Path
from shutil import which

from .cells import Cell, blocked, failed, passed

ROOT = Path(__file__).resolve().parent
CHAT = "Reply with exactly: hello gateway"
TOOL = "USE_TOOL lookup"
LOOKUP = {
    "type": "function",
    "function": {
        "name": "lookup",
        "parameters": {"type": "object", "properties": {"term": {"type": "string"}}},
    },
}


def _openai():
    try:
        import openai
    except ImportError:
        return None
    return openai


def run_openai_python(base: str, token: str, build: str, mode: str) -> list[Cell]:
    openai = _openai()
    if openai is None:
        return [
            blocked("openai-python", scenario, build, mode, "openai package is not installed")
            for scenario in ("chat", "stream", "tools", "errors", "responses")
        ]
    cells = []
    client = openai.OpenAI(api_key=token, base_url=base.rstrip("/") + "/v1", max_retries=0)
    try:
        reply = client.chat.completions.create(
            model="chat", messages=[{"role": "user", "content": CHAT}], max_tokens=32
        )
        text = reply.choices[0].message.content or ""
        cells.append(
            passed("openai-python", "chat", build, mode, text)
            if "hello gateway" in text
            else failed("openai-python", "chat", build, mode, text)
        )
        stream = client.chat.completions.create(
            model="chat",
            messages=[{"role": "user", "content": CHAT}],
            max_tokens=32,
            stream=True,
        )
        streamed = "".join(chunk.choices[0].delta.content or "" for chunk in stream)
        cells.append(
            passed("openai-python", "stream", build, mode, streamed)
            if "hello gateway" in streamed
            else failed("openai-python", "stream", build, mode, streamed)
        )
        first = client.chat.completions.create(
            model="chat",
            messages=[{"role": "user", "content": TOOL}],
            tools=[LOOKUP],
            max_tokens=32,
        )
        call = first.choices[0].message.tool_calls[0]
        second = client.chat.completions.create(
            model="chat",
            messages=[
                {"role": "user", "content": TOOL},
                first.choices[0].message.model_dump(),
                {"role": "tool", "tool_call_id": call.id, "content": "lookup-ok"},
            ],
            tools=[LOOKUP],
            max_tokens=32,
        )
        tool_text = second.choices[0].message.content or ""
        cells.append(
            passed("openai-python", "tools", build, mode, f"{call.function.name}:{tool_text}")
            if call.function.name == "lookup" and "hello gateway" in tool_text
            else failed("openai-python", "tools", build, mode, tool_text)
        )
        try:
            client.chat.completions.create(
                model="missing-alias",
                messages=[{"role": "user", "content": CHAT}],
                max_tokens=8,
            )
            cells.append(failed("openai-python", "errors", build, mode, "unknown alias succeeded"))
        except openai.NotFoundError as exc:
            cells.append(passed("openai-python", "errors", build, mode, type(exc).__name__))
        response = client.responses.create(model="chat", input=CHAT, store=False)
        cells.append(
            passed("openai-python", "responses", build, mode, response.output_text)
            if "hello gateway" in (response.output_text or "")
            else failed("openai-python", "responses", build, mode, str(response.output_text))
        )
    except Exception as exc:
        cells.append(failed("openai-python", "suite", build, mode, f"{type(exc).__name__}: {exc}"))
    finally:
        client.close()
    return cells


def run_openai_js(base: str, token: str, build: str, mode: str) -> list[Cell]:
    node = which("node")
    pkg = ROOT / "node_modules" / "openai"
    scenarios = ("chat", "stream", "tools", "errors", "responses")
    if node is None:
        return [blocked("openai-js", scenario, build, mode, "node is not installed") for scenario in scenarios]
    if not pkg.exists():
        return [
            blocked("openai-js", scenario, build, mode, "run npm install in tests/clients")
            for scenario in scenarios
        ]
    cells = []
    env = os.environ.copy()
    env["FORGEBENCH_GATEWAY_TOKEN"] = token
    env["FORGEBENCH_OPENAI_BASE"] = base.rstrip("/") + "/v1"
    env["FORGEBENCH_CHAT_MODEL"] = "chat"
    for scenario in scenarios:
        result = subprocess.run(
            [node, str(ROOT / "js" / "openai_chat.mjs"), scenario],
            cwd=ROOT,
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )
        detail = (result.stdout or result.stderr).strip()
        if result.returncode != 0:
            cells.append(failed("openai-js", scenario, build, mode, detail or f"exit {result.returncode}"))
            continue
        try:
            payload = json.loads(result.stdout)
        except json.JSONDecodeError:
            cells.append(failed("openai-js", scenario, build, mode, detail))
            continue
        if scenario == "errors":
            ok = payload.get("ok") and payload.get("status") in (404, 400)
        elif scenario == "tools":
            ok = payload.get("ok") and payload.get("name") == "lookup" and "hello gateway" in (payload.get("text") or "")
        else:
            ok = payload.get("ok") and "hello gateway" in (payload.get("text") or "")
        cells.append(
            passed("openai-js", scenario, build, mode, detail)
            if ok
            else failed("openai-js", scenario, build, mode, detail)
        )
    return cells


def run_langchain(base: str, token: str, build: str, mode: str) -> list[Cell]:
    try:
        from langchain_openai import ChatOpenAI
        from langchain_core.tools import tool
    except ImportError:
        return [
            blocked("langchain", scenario, build, mode, "langchain-openai is not installed")
            for scenario in ("chat", "stream", "tools", "errors")
        ]
    llm = ChatOpenAI(
        model="chat",
        api_key=token,
        base_url=base.rstrip("/") + "/v1",
        max_retries=0,
        temperature=0,
    )
    cells = []
    try:
        text = llm.invoke(CHAT).content
        cells.append(
            passed("langchain", "chat", build, mode, str(text))
            if "hello gateway" in str(text)
            else failed("langchain", "chat", build, mode, str(text))
        )
        streamed = "".join(str(chunk.content or "") for chunk in llm.stream(CHAT))
        cells.append(
            passed("langchain", "stream", build, mode, streamed)
            if "hello gateway" in streamed
            else failed("langchain", "stream", build, mode, streamed)
        )

        @tool
        def lookup(term: str) -> str:
            """Look up a term."""
            return f"found {term}"

        bound = llm.bind_tools([lookup])
        first = bound.invoke(TOOL)
        calls = first.tool_calls or []
        if not calls:
            cells.append(failed("langchain", "tools", build, mode, str(first)))
        else:
            from langchain_core.messages import ToolMessage

            second = bound.invoke(
                [
                    ("user", TOOL),
                    first,
                    ToolMessage(content="lookup-ok", tool_call_id=calls[0]["id"]),
                ]
            )
            text = str(second.content)
            cells.append(
                passed("langchain", "tools", build, mode, f"{calls[0]['name']}:{text}")
                if calls[0]["name"] == "lookup" and "hello gateway" in text
                else failed("langchain", "tools", build, mode, text)
            )
        try:
            ChatOpenAI(
                model="missing-alias",
                api_key=token,
                base_url=base.rstrip("/") + "/v1",
                max_retries=0,
            ).invoke(CHAT)
            cells.append(failed("langchain", "errors", build, mode, "unknown alias succeeded"))
        except Exception as exc:
            cells.append(passed("langchain", "errors", build, mode, type(exc).__name__))
    except Exception as exc:
        cells.append(failed("langchain", "suite", build, mode, f"{type(exc).__name__}: {exc}"))
    return cells
