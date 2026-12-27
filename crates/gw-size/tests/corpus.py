"""Size every recorded fixture of gw-golden and compare with its Call.

    ./run.sh corpus python3 tests/corpus.py PART PARTS

Runs each fixture through the Python gateway again, hands Rust exactly what Python sized, and holds
Rust's numbers against the recorded `call`. Reads ../gw-golden, writes nothing.
"""
import base64, collections, io, json, os, sys
from decimal import Decimal
from pathlib import Path
PART, PARTS = int(sys.argv[1]), int(sys.argv[2])
GOLDEN = Path(os.environ.get("GW_GOLDEN", Path(__file__).resolve().parents[2] / "gw-golden"))
sys.path.insert(0, str(GOLDEN / "python")); sys.stdin = io.StringIO("")
import serve  # fixes the clock first, then loads the gateway
from recorder import Recorder
sys.argv = ["x", "0", "0"]
from differential import *
from forgebench_gateway.providers import unit_execution as ue
from forgebench_gateway.providers.gemini import routes as gemini

found = collections.Counter(); problems = []
sized, leaves = [], []
def token_sizes(messages, extra=None, *, opaque=(), pdf_estimate=None):
    out = ps.token_sizes(messages, extra, opaque=opaque, pdf_estimate=pdf_estimate)
    sized.append([json.loads(json.dumps([messages, extra or {}, list(opaque)])), pdf_estimate is not None, None, out]); return out
def claude_media_sizes(sizes, extra, messages):
    out = ps.claude_media_sizes(sizes, extra, messages)
    sized[-1][2:] = ["chat" if messages is None else [json.loads(json.dumps(messages))], out]; return out
execution.token_sizes = gemini.token_sizes = token_sizes; execution.claude_media_sizes = claude_media_sizes
def leaf(op, f, payload):
    def run(*a, **k):
        try: out = f(*a, **k)
        except Exception as e: leaves.append((op, payload(*a, **k), str(e))); raise
        leaves.append((op, payload(*a, **k), out)); return out
    return run
ue.estimate_tokens = leaf("T", tk.estimate_tokens, lambda t: t.encode())
ue.pdf_pages = leaf("P", dp.pdf_pages, lambda raw: raw)
ue.probe_seconds = leaf("A", ad.probe_seconds, lambda data, filename=None, limit=0: struct.pack("<IBH", limit, filename is not None, len((filename or "").encode())) + (filename or "").encode() + data)

def depth(v):
    level, now = 0, [v]
    while now: level += 1; now = [c for x in now if isinstance(x, (dict, list)) for c in (x.values() if isinstance(x, dict) else x)]
    return level - 1
def too_deep(messages, extra):
    """The questions put two levels around a request, and the parser stops at 512. PORT_MAP.md section 5 accepts that."""
    d = max(depth(messages), depth(extra))
    if d > 510: found["deeper than 510: %d" % d] += 1
    return d > 510
def check(name, call):
    """CALL is the recorded one. The last thing Python sized for it must give its numbers, from Rust."""
    if call.get("units") is None:
        if not sized: problems.append((name, "no sizes seen")); return
        (messages, extra, opaque), pdfs, native, out = sized[-1]
        if too_deep(messages, extra): return
        def want(got, call=call, name=name):
            f = got.split(" "); b = call["bound"]; found["text calls"] += 1
            if len(f) < 60: problems.append((name, "Rust answers", got, json.dumps([messages, extra])[:300])); return
            media = f[3] != "0" or f[8] != "[]" or f[9] != "[]" or f[10] != "0" or f[11] == "true"
            completion = 0 if call["op"] in ("count_tokens", "input_tokens") else int(f[1])
            mine = [int(f[0]), completion, int(f[2]), f[5] == "true", f[6] == "true", media]
            theirs = [call["prompt_tokens"], call["completion_tokens"], b["text"], b["unbounded"], b["cache_writes"], b["has_media"]]
            if mine != theirs: problems.append((name, mine, theirs))
            found["with media"] += media
        case = {"messages": messages, "extra": {k: v for k, v in extra.items() if k != "messages"}, "opaque": opaque, "pdfs": pdfs}
        if native == "chat": case["claude"] = True
        elif native: case["claude"] = native[0]
        batch.ask("S", json.dumps(case).encode(), want)
    else: found["unit calls: " + call["units"][0]] += 1
    everything()
def everything():
    """All other questions Python asked itself on the way, such as max_input_tokens and refused calls."""
    for (messages, extra, opaque), pdfs, native, out in sized:
        if not too_deep(messages, extra): ask_sizes(messages, extra, opaque, pdfs, native)
    for op, payload, out in leaves:
        found["texts, clips and PDFs"] += 1
        batch.ask(op, payload, lambda got, out=out, op=op, n=payload: f"({out}, {len(n)})" if op == "T" else str(out or "-") if op == "P" else f"ok {out}" if isinstance(out, Decimal) else out)
async def main():
    recorder = Recorder()
    names = sorted(p.relative_to(serve.CORPUS).with_suffix("").as_posix() for p in serve.CORPUS.rglob("*.json"))
    for name in names[PART::PARTS]:
        data = json.loads((serve.CORPUS / f"{name}.json").read_text()); found["fixtures"] += 1
        chunks = [[base64.b64encode(serve.read(c)).decode() for c in x["reply"].get("chunks", [])] for x in data["provider"]]
        sized.clear(); leaves.clear()
        try: record = await recorder.record(serve.load(name, chunks))
        except Exception as e: found["not replayed"] += 1; problems.append((name, repr(e)[:200])); continue
        if data["call"] is None: found["no Call"] += 1; everything()
        else:
            if json.loads(json.dumps(record["call"])) != data["call"]: problems.append((name, "Python now gives", record["call"]))
            check(name, data["call"])
        if len(batch.asked) > 3000: batch.run()
    batch.run(); await recorder.close()
import asyncio; asyncio.run(main())
print(dict(found), "questions", dict(batch.stats), "problems", len(problems)); [print(" ", p) for p in problems[:12]]
sys.exit(bool(problems))
