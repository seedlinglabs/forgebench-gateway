"""Random requests and replies, and what the Python gateway does with them.

    python3 oracle.py SEED COUNT

One JSON object per line: the inputs, and `want`. Everything runs through `native.invoke`, with
the network replaced and an admission hook that records the call and its outcome.
"""

import asyncio
import base64
import json
import random
import struct
import sys

import httpx

from forgebench_gateway.gateway_core import budget_evidence
from forgebench_gateway.gateway_core.embeddings_pricing import _verified_tokens
from forgebench_gateway.gateway_core.errors import GatewayError, standalone_error
from forgebench_gateway.providers import native, text_rerank, transport
from forgebench_gateway.providers.request_json import strict_json
from forgebench_gateway.standalone_response import _json_reply

EMBED, RERANK, MODERATE, OCR = "/v1/embeddings", "/v1/rerank", "/v1/moderations", "/v1/ocr"
CUSTOMER = "openai_compatible_embeddings"
MODELS = {
    "openai": ["text-embedding-3-small", "omni-moderation-latest", "gpt-5-search-api"], "openrouter": ["a/b"],
    "mistral": ["mistral-embed", "mistral-ocr-latest"], "azure": ["my-deployment", "bad name", "-x"],
    "cohere": ["embed-v4.0", "rerank-v3.5"], "voyage": ["voyage-3.5", "rerank-2.5"],
    "gemini": ["gemini-embedding-001", "gemini-2.5-pro", "text-embedding-004"],
    "vertex": ["gemini-embedding-001", "text-embedding-005", "textembedding-gecko@003", "embedding-/x"],
    "deepinfra": ["BAAI/bge-m3"], "fireworks_ai": ["nomic-ai/nomic-embed-text-v1.5", "fireworks/qwen3", "fireworks_ai/fireworks/x", "fireworks/ "],
    "jina_ai": ["jina-embeddings-v4", "jina-reranker-v3"], "together_ai": ["BAAI/bge", "a\u0378b"], CUSTOMER: ["my-model", "m\n"],
}
PAIRS = [(f, p) for f, p in native.HANDLERS if p in (EMBED, RERANK, MODERATE, OCR)]
assert len(PAIRS) == 20, PAIRS
DESTINATIONS = {
    "azure": [{"resource": "golden-resource"}] * 12 + [{"resource": "bad."}],
    "vertex": [{"project": "golden-project", "location": "us-central1"}] * 12
    + [{"project": "x", "location": "us-central1"}, {"project": "123", "location": "global"}],
    CUSTOMER: [{"host": "models.golden.example"}] * 12 + [{"host": "localhost"}, {"host": "a.b:80"}],
}
TEXTS = ["hello world", "a", "", " ", "\x1c", "日本語のテキスト", "é\n\"quoted\" \\ /", "\U0001f600 smile", "\u3000", "x" * 300, "\u0378", "\x7f"]
ODD = [None, True, False, 0, 1, -1, 2, 3, 1.0, 0.5, -0.0, 1e300, 10**30, 10**400, "", " ", "x", "float", [], {}, [1], [""], {"a": 1}, [[]], ["a"]]
PDF = "data:application/pdf;base64," + base64.b64encode(b"%PDF /Type /Page x /Type/Page>").decode()
FIELDS = {
    "input": lambda r: r.choice([
        text(r), [text(r) for _ in range(r.randint(0, 4))], ["one", "two"], ["one"], "one", [1, 2, 3], [[1, 2], [3]], [[1], []], [1, -2], [1, "a"], [0],
        ["data:image/png;base64,AAAA", "a"], "data:image/png;base64,QUI=", ["data:image/png;base64,QUJ=", "b"], "data:image/png,AAAA",
        ["data:image/png;base64,"], [["a"]], ["a", None],
    ]),
    "encoding_format": lambda r: r.choice(["float", "base64", "base64", "int8", "hex", None, ["base64"], ["int8"], ["float", "int8"], []]),
    "dimensions": lambda r: r.choice([1, 2, 3, 3, 0, -1, 2.0, "3", None, True, 10**25]),
    "output_dimension": lambda r: r.choice([3, 0, 2, None]),
    "user": lambda r: r.choice(["u", "", None, 1]),
    "input_type": lambda r: r.choice(["search_document", "search_query", "classification", "query", "document", "RETRIEVAL_QUERY", "RETRIEVAL_DOCUMENT", None, 1, ["query"]]),
    "task_type": lambda r: r.choice(["RETRIEVAL_DOCUMENT", "RETRIEVAL_DOCUMENT", "CLUSTERING", "x", None]),
    "title": lambda r: r.choice(["A title", "é\"\n", "", None, 3]),
    "truncate": lambda r: r.choice(["NONE", "START", "END", "x", None]),
    "truncation": lambda r: r.choice([True, False, None, 1]),
    "output_dtype": lambda r: r.choice(["float", "int8", "uint8", "binary", "ubinary", "base64", None]),
    "embedding_types": lambda r: r.choice([["float"], ["base64"], ["int8"], ["ubinary"], ["float", "int8"], [], "float", None, [["float"]]]),
    "query": lambda r: r.choice([text(r), "q", "q", "q", None, 1]),
    "documents": lambda r: r.choice([
        ["a", "b", "c"], ["a", "b"], [text(r) for _ in range(r.randint(0, 4))], [{"text": "a"}, "b"], [{"text": ""}], [{"title": "x"}], "a", None, [1],
        [{"text": "a", "extra": [1.50, {"z": None}]}],
    ]),
    "top_n": lambda r: r.choice([1, 2, 3, 0, 9, 1.0, None, True]),
    "return_documents": lambda r: r.choice([True, False, None, 1]),
    "max_tokens_per_doc": lambda r: r.choice([10, 0, None]),
    "rank_fields": lambda r: r.choice([["text"], [], [""], "text", None]),
    "document": lambda r: r.choice([
        {"type": "document_url", "document_url": "https://x.example/a.pdf"}, {"type": "document_url", "document_url": PDF},
        {"document_url": PDF.replace("application/pdf", "Application/PDF"), "type": "document_url"},
        {"type": "document_url", "document_url": PDF.replace("base64,", "x=1;BASE64,")}, {"type": "document_url", "document_url": "data:text/plain,abc"},
        {"type": "image_url", "image_url": "https://x.example/a.png"}, {"type": "image_url", "image_url": "http://x"},
        {"type": "image_url", "image_url": {"url": "https://x"}}, {"type": "image_url", "image_url": ""}, {"type": "file", "file": "x"},
        {"type": "image_url"}, {"type": "image_url", "image_url": "data:x", "document_url": "y"}, None, "x", [], {},
    ]),
    "pages": lambda r: r.choice([[0], [0, 1, 2], [], [-1], "1-3", None, [1.0]]),
    "image_limit": lambda r: r.choice([1, 0, None]),
    "image_min_size": lambda r: r.choice([10, "x"]),
    "include_image_base64": lambda r: r.choice([True, False, 0]),
    "stream": lambda r: r.choice([False, True, None, 0]),
    "normalized": lambda r: True,
}
COMMON = {
    EMBED: ["encoding_format", "dimensions", "user", "input_type"], RERANK: ["top_n", "return_documents"], MODERATE: [],
    OCR: ["pages", "image_limit", "image_min_size", "include_image_base64"],
}
OWN = {
    ("cohere", EMBED): ["output_dimension", "truncate", "embedding_types"], ("voyage", EMBED): ["output_dimension", "truncation", "output_dtype"],
    ("gemini", EMBED): ["task_type", "title"], ("vertex", EMBED): ["task_type", "title"], ("cohere", RERANK): ["max_tokens_per_doc", "rank_fields"],
}

# Around the 4 MiB limit for the copies of a title: by characters, bytes and escapes.
LONG_TITLES = ["x" * (2**21 - 2), "x" * (2**21 - 1), "é" * (2**20 - 1), "é" * 2**20, "\n" * (2**20 - 1), "\n" * 2**20, "x" * 2**22]


def text(r):
    return r.choice(TEXTS) if r.random() < 0.6 else r.choice(["alpha ", "Beta", "γ", "1 "]) * r.randint(1, 6)


def request(r, family, path):
    if path == EMBED:
        body = {"model": "public-alias", "input": r.choice(["one", ["one", "two"], ["a", "b", "c"], FIELDS["input"](r)])}
    elif path == RERANK:
        body = {"model": "public-alias", "query": "q", "documents": r.choice([["a", "b", "c"], ["é", "b"]])}
    elif path == MODERATE:
        body = {"model": "public-alias", "input": r.choice(["one", ["one", "two"], FIELDS["input"](r)])}
    else:
        body = {"model": "public-alias", "document": FIELDS["document"](r)}
    names = OWN.get((family, path), []) * 2 + COMMON[path]
    for name in r.sample(names, min(len(names), r.choice([0, 0, 0, 0, 1, 1, 2, 3]))):
        body[name] = FIELDS[name](r)
    if r.random() < 0.15:
        name = r.choice(list(FIELDS))
        body[name] = FIELDS[name](r)
    if r.random() < 0.05:
        mutate(r, body)
        body.setdefault("model", "public-alias")
    if r.random() < 0.3:
        items = list(body.items())
        r.shuffle(items)
        body = dict(items)
    if not isinstance(body.get("model"), str) or not body["model"]:
        body["model"] = "public-alias"
    return body


def mutate(r, value):
    """Change one place anywhere in a tree."""
    places = []

    def visit(node):
        if isinstance(node, dict):
            places.extend((node, k) for k in node)
            for v in node.values():
                visit(v)
        elif isinstance(node, list):
            places.extend((node, i) for i in range(len(node)))
            for v in node:
                visit(v)

    visit(value)
    if not places:
        return
    node, at = r.choice(places)
    action = r.random()
    if action < 0.3:
        del node[at]
    elif action < 0.8 or not isinstance(node, list):
        node[at] = r.choice(ODD)
    elif action < 0.9:
        node.append(node[at])
    else:
        r.shuffle(node)


def number(r):
    return r.choice([r.uniform(-1, 1), r.uniform(-1, 1) * 10 ** r.randint(-40, 40), 0, 1, -0.0, -2, 1e-7, 0.1, 16777217, 3.4028235677973366e38, 5e-324])


def vector(r, width, kind):
    if kind == "base64":
        raw = struct.pack(f"<{width}f", *(r.uniform(-1, 1) for _ in range(width)))
        if r.random() < 0.05:
            raw = r.choice([raw + b"x", struct.pack("<f", float("inf")), b""])
        coded = base64.b64encode(raw).decode()
        return r.choice([coded] * 12 + [coded.rstrip("="), coded + "=", coded[:-1], coded.replace("A", "-"), coded + "\n"])
    if kind in ("int8", "uint8", "binary", "ubinary"):
        low = -128 if kind in ("int8", "binary") else 0
        return [r.randint(low, low + 255) if r.random() < 0.99 else r.choice([low - 1, low + 256, 1.0]) for _ in range(width)]
    return [number(r) for _ in range(width)]


def reply(r, family, path, body, model):
    given = body.get("input")
    flat = not isinstance(given, list) or (given and type(given[0]) is int)
    count = 1 if flat else len(given)
    if r.random() < 0.03:
        count += r.choice([-1, 1])
    n = r.choice([0, 3, 7, 7, 7, 2**31 - 1, 2**31, 10**20])
    if path == EMBED:
        types = body.get("embedding_types", body.get("encoding_format"))
        kind = types[0] if isinstance(types, list) and types else types
        kind = body.get("output_dtype", kind) if family == "voyage" and kind != "base64" else kind
        size = body.get("dimensions", 3)
        width = size if type(size) is int and 0 < size < 9 and r.random() < 0.95 else r.randint(0, 5)
        if family in ("gemini", "vertex"):
            kind = "float"
        vectors = [vector(r, width if r.random() < 0.99 else 2, kind if isinstance(kind, str) else "float") for _ in range(max(count, 0))]
        if family == "cohere":
            value = {"id": "x", "texts": ["t"], "embeddings": r.choice([{kind if isinstance(kind, str) else "float": vectors}, vectors]),
                     "meta": {"api_version": {"version": "2"}, "billed_units": {"input_tokens": n}}}
        elif family == "gemini":
            rows = [{"values": v} for v in vectors]
            value = {"embedding": rows[0]} if count == 1 else {"embeddings": rows}
            usage = r.choice([None, {"promptTokenCount": n}, {"totalTokenCount": n}, {"promptTokenCount": n, "totalTokenCount": n + r.choice([0, 1, -1])}, {"promptTokenCount": float(min(n, 10**15))}, {}])
            if usage is not None:
                value["usageMetadata"] = usage
        elif family == "vertex":
            value = {"predictions": [{"embeddings": {"values": v, "statistics": r.choice([{"token_count": n, "truncated": False}, {"token_count": 3.0}, {"token_count": 2}, {"token_count": 2}, {}])}} for v in vectors]}
        else:
            rows = [{"object": "embedding", "index": i, "embedding": v} for i, v in enumerate(vectors)]
            if r.random() < 0.2:
                r.shuffle(rows)
            usage = {"prompt_tokens": n, "total_tokens": n}
            if r.random() < 0.3:
                usage[r.choice(["completion_tokens", "input_tokens", "output_tokens", "prompt_tokens", "total_tokens"])] = r.choice([0, 0, 1, n, None, -1, 0.0])
            if r.random() < 0.15:
                usage.pop("prompt_tokens")
            value = {"object": "list", "model": r.choice([model, "other"]), "data": rows, "usage": usage}
            if r.random() < 0.05:
                value["meta"] = {"billed_units": {r.choice(["search_units", "input_tokens", "total_tokens"]): r.choice([1, n])}, "tokens": {"input_tokens": n}}
    elif path == RERANK:
        docs = body.get("documents")
        docs = docs if isinstance(docs, list) else []
        limit = body.get("top_n", len(docs))
        limit = limit if type(limit) is int and 0 <= limit <= len(docs) else len(docs)
        rows = [{"index": i, "relevance_score": r.choice([r.random(), 1, 0.0, 1e-9])} for i in r.sample(range(len(docs)), limit)]
        for row in rows:
            if r.random() < 0.3:
                row["document"] = r.choice(["a", {"text": "cut"}, {"text": "cut"}, {"text": ""}, {}, None, 1])
        name = "data" if family == "voyage" else "results"
        if family == "fireworks_ai" and r.random() < 0.7:
            name = "data"
        value = {"id": "rr-1", "model": model, name: rows}
        if name == "results" and family == "fireworks_ai" and r.random() < 0.5:
            value["data"] = r.choice([[], None, 0, "", {}, 0.0, "x"])
        if family == "cohere":
            value["meta"] = {"billed_units": {"search_units": 1}, "tokens": {"input_tokens": n}}
        else:
            value["usage"] = {"total_tokens": n}
            if r.random() < 0.4:
                value["usage"].update(prompt_tokens=r.choice([n, None, -1, 1.5]), completion_tokens=0)
        if r.random() < 0.3:
            value.pop("id")
    elif path == MODERATE:
        items = []
        for _ in range(max(count, 0)):
            flags = {"hate": r.random() < 0.3, "sexual": False}
            if r.random() < 0.1:
                flags[r.choice(["illicit", "illicit/violent", "new", " ", "a\n"])] = r.choice([None, True, 1])
            item = {"categories": flags, "category_scores": {"hate": r.choice([0.1] * 9 + [1, 0, 1.5, 1e-9, -0.0, True]), "sexual": 0.2}}
            if family == "openai" or r.random() < 0.3:
                item["flagged"] = r.choice([any(v is True for v in flags.values())] * 30 + [True, False, None, 1])
            if r.random() < 0.3:
                item["category_applied_input_types"] = {"hate": r.choice([["text"]] * 5 + [["image"], [], "text"]), "violence": ["text", "image"]}
            if r.random() < 0.1:
                item.pop("categories")
            items.append(item)
        value = {"id": r.choice(["modr-1"] * 12 + ["é", "", "\n"]), "model": model, "results": items}
        if family == "mistral" and r.random() < 0.7:
            value["usage"] = r.choice([
                {"prompt_tokens": 3, "total_tokens": 3}, {"prompt_tokens": 3, "completion_tokens": 0, "total_tokens": 9}, {"total_tokens": 3}, {"prompt_tokens": 3},
                {"prompt_tokens": 3, "input_tokens": 3}, {"prompt_tokens": 3, "input_tokens": 4}, {"completion_tokens": 3}, {"prompt_tokens": 3, "total_tokens": 2}, {}, None,
                {"completion_tokens": 3, "total_tokens": 2}, {"prompt_tokens": 10**40, "total_tokens": 10**40},
            ])
    else:
        value = {"pages": [{"index": 0, "markdown": "# é", "images": [], "dimensions": {"dpi": 200, "x": 1.5}}] * r.randint(0, 3), "model": model,
                 "usage_info": r.choice([{"pages_processed": 2, "doc_size_bytes": 10}, {"pages_processed": None}, {}, None])}
        if r.random() < 0.2:
            value["usage"] = {"pages_processed": r.choice([4, -1])}
    if r.random() < 0.15:
        mutate(r, value)
    if r.random() < 0.02:
        value["error"] = r.choice([None, {"message": "no"}])
    return value


def encode(r, value):
    seps = r.choice([(",", ":"), (", ", ": "), (" ,\n", " :\t")])
    return json.dumps(value, ensure_ascii=r.random() < 0.5, separators=seps)


def damage(r, raw, value):
    """Forms that json.dumps never writes. Leaves out NaN and lone surrogates, see the notes."""
    kind = r.randrange(8)
    if kind == 0:
        return b"\xef\xbb\xbf" + raw
    if kind == 1:
        return raw[: r.randrange(len(raw) + 1)]
    if kind == 2 and isinstance(value, dict) and value:
        name = r.choice(list(value))
        other = r.choice([value[name], *ODD[:16]])
        return raw.rstrip()[:-1] + b"," + json.dumps({name: other}).encode()[1:]
    if kind == 3:
        return raw.replace(b"0.", b"0.0000000000000000000001", 1)
    if kind == 4:
        return raw.replace(b":3", b":1e999", 1)
    if kind == 5:
        return b" \n" + raw + b"\r\n "
    if kind == 6:
        return raw.replace(b":0", b":-0")
    return r.choice([b"", b"null", b"[]", b"\xff", b"{}", b"{} x", b'"a"', b"3"])


class Wire:
    def __init__(self):
        self.sent = None

    async def send(self, url, *, headers, content, timeout, secrets=(), **_):
        budget_evidence.sent()
        self.sent = {"url": url, "headers": sorted(headers.items()), "body": content.decode()}
        return httpx.Response(self.status, content=self.reply, headers={"content-type": "application/json"})


wire = Wire()
transport.send = wire.send
text_rerank.uuid4 = lambda: "UUID"


def number_text(value):
    return None if value is None else str(value)


async def run(target, path, body, metered):
    seen = {"call": None, "outcome": None}
    wire.sent = None

    async def admit(call):
        seen["call"] = [call.unit, str(call.estimated_quantity)]

        async def finish(outcome):
            if outcome.unsent:
                return
            tokens = _verified_tokens(outcome) if path == EMBED else None
            seen["outcome"] = {
                "state": outcome.state, "status": outcome.status, "proof": number_text(tokens),
                "actual": number_text(outcome.actual_quantity), "prompt": number_text(outcome.prompt_tokens),
                "completion": number_text(outcome.completion_tokens), "total": number_text(outcome.total_tokens),
                "search_units": number_text(outcome.search_units), "unverified": outcome.usage_unverified,
            }

        return finish

    with budget_evidence.capture():
        try:
            result = await native.invoke(target, path, body, {}, None, admit if metered else None)
            rendered = _json_reply(result.json_body, result.status_code)
            answer = {"status": rendered.status_code, "body": rendered.body.decode()}
        except GatewayError as exc:
            shown, headers = standalone_error(exc)
            answer = {"status": exc.status_code, "error": json.dumps(shown), "retry": headers.get("x-should-retry")}
    return {**seen, "sent": wire.sent, "answer": answer}


async def main(seed, count):
    r = random.Random(seed)
    out = sys.stdout
    done = 0
    while done < count:
        family, path = r.choice(PAIRS)
        choices = MODELS[family]
        model = r.choice(choices) if r.random() < 0.3 else choices[0]
        body = request(r, family, path)
        if done < len(LONG_TITLES):
            family, path, model = "gemini", EMBED, "gemini-embedding-001"
            body = {"model": "public-alias", "input": ["a"] * 3, "task_type": "RETRIEVAL_DOCUMENT", "title": LONG_TITLES[done]}
        sent = encode(r, body).encode()
        try:
            body = strict_json(sent)
        except (ValueError, RecursionError):
            continue
        value = reply(r, family, path, body, model)
        try:
            raw = encode(r, value).encode()
            if r.random() < 0.15:
                raw = damage(r, raw, value)
        except ValueError:
            continue
        key = r.choice(["golden-key"] * 150 + ["", "a b", "é", "a=b"])
        destination = r.choice(DESTINATIONS[family]) if family in DESTINATIONS else {}
        metered = r.random() < 0.8
        wire.reply, wire.status = raw, r.choice([200] * 9 + [201])
        target = native.Target(family, model, key, tuple(destination.items()))
        want = await run(target, path, body, metered)
        json.dump({
            "family": family, "path": path, "model": model, "key": key, "destination": destination, "metered": metered,
            "request": sent.decode(), "status": wire.status, "reply": base64.b64encode(raw).decode(), "want": want,
        }, out)
        out.write("\n")
        done += 1


asyncio.run(main(int(sys.argv[1]), int(sys.argv[2])))
