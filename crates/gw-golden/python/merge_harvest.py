"""Turn .harvest/raw.jsonl into hosted_inputs.json.

Keeps inputs only: a request and the provider's scripted answers. Each one is run through the
recorder once, and dropped if the gateway can't be configured for it or asks for more answers
than the test scripted. Responses always come from ../src, never from the hosted code.
"""

import asyncio
import base64
import collections
import json
import re
import sys
from pathlib import Path

import cases
from forgebench_gateway.providers import native
from recorder import Recorder
from routes import ALIAS, ROUTES, provider_key

HERE = Path(__file__).resolve().parent
LIMIT = 48 * 1024
KEYLIKE = re.compile(r"\b(sk-|sk_|AKIA|ASIA|AIza|gh[pos]_|github_pat_|glpat-|xox[bp]-|xai-|gsk_|hf_|nvapi-|pplx-|ya29\.)[A-Za-z0-9_-]{12,}|-----BEGIN ")
# The tests' own placeholder credentials. A reply that quotes one tests masking, so it has to quote ours.
PLACEHOLDER = re.compile(r"(?:synthetic|opaque-provider)[A-Za-z0-9_-]*(?:key|credential|secret|provider-token)")
DROPPED = {"content-length", "transfer-encoding", "date", "connection"}


def unpack(value):
    return base64.b64decode(value["base64"]) if isinstance(value, dict) and value.keys() == {"base64"} else value


def client_body(route, body):
    """The bytes a client would send for this adapter input."""
    if not route.multipart:
        return json.dumps({**body, "model": ALIAS}, ensure_ascii=False, separators=(",", ":")).encode()
    from routes import multipart

    parts = []
    if "file" in body:
        parts.append(("file", (body.get("filename") or "a.wav", unpack(body["file"]), body.get("content_type") or "audio/wav")))
    for name, value in body.items():
        if name in ("file", "filename", "content_type"):
            continue
        for item in value if isinstance(value, list) and value and isinstance(value[0], list) else [value]:
            if isinstance(item, list) and len(item) == 3 and isinstance(item[1], dict):
                parts.append((name, (item[0], unpack(item[1]), item[2])))
            else:
                parts.append((name, ALIAS if name == "model" else item if isinstance(item, str) else json.dumps(item)))
    return multipart(parts)


def with_our_key(chunks, key):
    """Swap the placeholder in a reply, also where a chunk ends inside it."""
    if not all(isinstance(c, str) for c in chunks):
        return chunks
    whole, ends = "".join(chunks), []
    for chunk in chunks:
        ends.append((ends[-1] if ends else 0) + len(chunk))
    for match in reversed(list(PLACEHOLDER.finditer(whole))):
        whole = whole[:match.start()] + key + whole[match.end():]
        grown = len(key) - len(match[0])
        ends = [e if e <= match.start() else e + grown if e >= match.end() else min(e, match.start() + len(key) - 1) for e in ends]
    return [whole[a:b] for a, b in zip([0, *ends], ends)]


def text(data):
    try:
        return data.decode()
    except UnicodeDecodeError:
        return {"base64": base64.b64encode(data).decode()}


def convert(entry):
    route = ROUTES.get((entry["family"], entry["path"]))
    if route is None or not isinstance(entry["body"], dict) or not isinstance(entry["model"], str):
        return "no route"
    if not native.supports_target(entry["family"], entry["model"]):
        return "model"
    key, replies = provider_key(entry["family"]), []
    for seen in entry["exchanges"]:
        headers = [[name, PLACEHOLDER.sub(key, value)] for name, value in seen["headers"] if name not in DROPPED]
        if any(h[0] == "content-encoding" for h in headers):
            return "encoded"
        replies.append({**{k: v for k, v in seen.items() if k != "chunks"}, "headers": headers, "chunks": with_our_key(seen["chunks"], key)})
    try:
        body = client_body(route, entry["body"])
    except (AttributeError, TypeError, ValueError):
        return "body"
    whole = body.decode("latin-1") + json.dumps(replies)
    if len(whole) > LIMIT:
        return "size"
    if KEYLIKE.search(whole):
        return "looks like a key"
    return {"family": entry["family"], "path": entry["path"], "model": entry["model"], "body": text(body), "headers": entry.get("headers", []),
            "replies": replies, "accounting": route.accounting, "origin": entry["node"].partition("[")[0]}


async def main():
    dropped, unique = collections.Counter(), {}
    for line in Path(sys.argv[1]).read_text().splitlines():
        item = convert(json.loads(line))
        if isinstance(item, str):
            dropped[item] += 1
            continue
        key = json.dumps({k: v for k, v in item.items() if k != "origin"}, sort_keys=True)
        dropped["repeat"] += key in unique
        unique.setdefault(key, item)
    recorder, kept, numbers = Recorder(), [], collections.Counter()
    for item in unique.values():
        file, _, test = item["origin"].removeprefix("tests/test_").partition(".py::")
        stem = re.sub(r"[^a-z0-9]+", "-", f"{file}-{test.split('::')[-1].removeprefix('test_')}".lower()).strip("-")[:80]
        for accounting in dict.fromkeys((item["accounting"], "hooks")):
            trial = {**item, "accounting": accounting, "name": "trial"}
            try:
                record = await recorder.record(cases.hosted_case(trial))
            except Exception as error:  # noqa: BLE001 - counted, and the input is left out
                dropped[type(error).__name__] += 1
                break
            refused = record["response"]["status"] == 503 and b"pricing unavailable" in record["response"].get("body", b"")
            if refused and accounting == "policy":
                continue  # Media has no text price. Observe the call without one.
            numbers[item["family"], item["path"], stem] += 1
            # Answers the gateway never asked for would only confuse a reader.
            used = item["replies"][: len(record["provider"])]
            kept.append({"name": f"{stem}.{numbers[item['family'], item['path'], stem]}", **item, "replies": used, "accounting": accounting})
            break
    await recorder.close()
    # Cutting unused answers can make two inputs equal.
    final = {json.dumps({k: v for k, v in i.items() if k not in ("name", "origin")}, sort_keys=True): i for i in reversed(kept)}
    result = sorted(final.values(), key=lambda i: (i["family"], i["path"], i["name"]))
    (HERE / "hosted_inputs.json").write_text("[\n" + ",\n".join(json.dumps(i, ensure_ascii=False) for i in result) + "\n]\n")
    print(len(result), "inputs kept.", dict(dropped))


asyncio.run(main())
