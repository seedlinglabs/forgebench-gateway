"""Writes the inputs of examples/speed.rs into a directory and times the Python gateway on them.

Request time: decode, size, check and encode. Reply time: decode, check and encode.
"""

import asyncio
import base64
import json
import pathlib
import random
import statistics
import struct
import sys
import time

import httpx

from forgebench_gateway.providers import native, transport
from forgebench_gateway.providers.request_json import strict_json
from forgebench_gateway.standalone_response import _json_reply

r = random.Random(1)
folder = pathlib.Path(sys.argv[1])
folder.mkdir(parents=True, exist_ok=True)
TEXT = "The quick brown fox jumps over the lazy dog near the river bank. "


def inputs(name, size):
    texts = [TEXT * 15 for _ in range(max(1, size // 1000))]
    body = {"model": "alias", "input": texts}
    floats = lambda width: [r.uniform(-1, 1) for _ in range(width)]  # noqa: E731
    count, usage = len(texts), {"prompt_tokens": 9, "total_tokens": 9}
    if name == "jina-rerank":
        body = {"model": "alias", "query": "q", "documents": texts, "return_documents": True}
        return body, {"results": [{"index": i, "relevance_score": r.random()} for i in range(count)], "usage": usage}
    if name.endswith("base64"):
        body["encoding_format"] = "base64"
    if name == "gemini-base64":
        rows = [{"values": floats(50)} for _ in range(count)]
        return body, {"embeddings": rows}
    if name == "azure-base64":
        vectors = [base64.b64encode(struct.pack("<188f", *floats(188))).decode() for _ in range(count)]
    else:
        vectors = [floats(50) for _ in range(count)]
    return body, {"object": "list", "data": [{"object": "embedding", "index": i, "embedding": v} for i, v in enumerate(vectors)],
                  "model": "model", "usage": usage}


async def main():
    for name, family, path in [
        ("openai", "openai", "/v1/embeddings"), ("azure", "azure", "/v1/embeddings"), ("azure-base64", "azure", "/v1/embeddings"),
        ("gemini-base64", "gemini", "/v1/embeddings"), ("jina-rerank", "jina_ai", "/v1/rerank"),
    ]:
        for label, size in (("66k", 66_000), ("1m", 1_000_000)):
            body, reply = inputs(name, size)
            raw, answer = (json.dumps(v, separators=(",", ":")).encode() for v in (body, reply))
            (folder / f"{name}-{label}-request").write_bytes(raw)
            (folder / f"{name}-{label}-reply").write_bytes(answer)
            model = "gemini-embedding-001" if family == "gemini" else "model"
            destination = (("resource", "golden"),) if family == "azure" else ()
            target = native.Target(family, model, "key", destination)
            marks = {}

            async def send(url, **_):
                marks["sent"] = time.perf_counter()
                return httpx.Response(200, content=answer)

            async def admit(call):
                async def finish(outcome):
                    pass

                return finish

            transport.send = send
            sending, answering = [], []
            for _ in range(60 if size < 100_000 else 20):
                start = time.perf_counter()
                result = await native.invoke(target, path, strict_json(raw), {}, None, admit)
                _json_reply(result.json_body)
                sending.append(marks["sent"] - start)
                answering.append(time.perf_counter() - marks["sent"])
            print(f"{name:14} {label:>4} request {statistics.median(sending) * 1e6:8.0f} us  reply {statistics.median(answering) * 1e6:8.0f} us")


asyncio.run(main())
