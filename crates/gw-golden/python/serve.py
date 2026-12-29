"""Run recorded cases again, one JSON line per request, for src/python.rs.

Everything comes from the case file, never from cases.py. The caller may cut the provider's
bytes differently from the recording.
"""

import asyncio
import base64
import json
import sys
from pathlib import Path

from recorder import Case, Recorder, Reply, Writer

CORPUS = Path(__file__).resolve().parent.parent / "corpus"


def read(value):
    if isinstance(value, str):
        return value.encode()
    return base64.b64decode(value["base64"]) if "base64" in value else (CORPUS / value["file"]).read_bytes()


def pairs(headers):
    return [tuple(h) for h in headers]


def load(name, chunks):
    data = json.loads((CORPUS / f"{name}.json").read_text())
    replies = []
    for exchange, cut in zip(data["provider"], chunks, strict=True):
        reply = exchange["reply"]
        if "fail" in reply:
            replies.append(Reply(fail=reply["fail"]))
        else:
            replies.append(Reply([base64.b64decode(c) for c in cut], reply["status"], pairs(reply["headers"]), reply["end"]))
    clients, request = data["clients"], data["request"]
    grants = clients[0]["operations"] if clients else None
    return Case(
        data["id"], data["env"], request["path"], read(request["body"]), replies, pairs(request["headers"]),
        data["accounting"], data["policy"] or {}, None if grants is None else tuple(grants), request["method"],
    )


class Inline(Writer):
    """Keep bodies in the line, whatever their size."""

    def _bytes(self, data):
        return {"base64": base64.b64encode(data).decode()}


async def main():
    recorder, writer = Recorder(), Inline(CORPUS)
    loop = asyncio.get_running_loop()
    while line := await loop.run_in_executor(None, sys.stdin.readline):
        asked = json.loads(line)
        try:
            record = await recorder.record(load(asked["id"], asked["chunks"]), check_splits=False)
            print(writer.line(record), flush=True)
        except Exception as error:  # noqa: BLE001 - the caller reports it for this case
            print("error", type(error).__name__, str(error).replace("\n", " "), flush=True)
    await recorder.close()


asyncio.run(main())
