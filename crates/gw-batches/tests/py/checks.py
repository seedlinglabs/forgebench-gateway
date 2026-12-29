"""The checks on their own, with random and damaged input. Much faster than routes.py.

usage: checks.py SEED SECONDS
Accepted or refused must agree for every case, and so must the text of every accepted result.
"""
import copy
import json
import random
import sys
import time
from collections import Counter
from tempfile import TemporaryDirectory
from types import SimpleNamespace

from common import ROUTES, Names, Native, Site
from provider import BASE, CHAT, Provider, line
from routes import file_data, mangle

from forgebench_gateway.gateway_core.batch_store import Job
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.providers import batch_contract, batch_output, batch_pricing
from forgebench_gateway.providers import standalone_batch_jobs as jobs
from forgebench_gateway.providers.batch_limits import BatchLimits
from forgebench_gateway.providers.batch_transport import strict_json
from forgebench_gateway.providers.standalone_batches import _public_input

MODELS = {r["alias"]: r for r in ROUTES}
NAMES = {alias: r["model"] for alias, r in MODELS.items()}
EMBEDDINGS = frozenset(alias for alias, r in MODELS.items() if r["kind"] != "chat")
NATIVE_MODELS = {alias: [r["model"], r["kind"]] for alias, r in MODELS.items()}
ODD = [None, True, False, 0, 1, -1, 2, 3, 1.0, 2.5, 5000, 2**31 - 1, 2**31, 2**63, 2**64, 10**400, "", " ", "a", "0", "batch",
       "stop", "assistant", "completed", "in_progress", "file-abc", "file--", "gpt-4o", "gpt-4.1-mini-2026-01-02", "float",
       "gpt-4.1-mini-2026-01-0\u0662", "AAAA", "AAAAAA==", "AAAAAB==", "AACAfw==", [], {}, [1], [0.5], ["a"], [[]], {"a": 1}, {"message": "m"}]


def paths(value, path=()):
    yield path
    if isinstance(value, dict):
        for key, item in value.items():
            yield from paths(item, (*path, key))
    elif isinstance(value, list):
        for index, item in enumerate(value[:20]):
            yield from paths(item, (*path, index))


def mutate(value, rng):
    """One change somewhere in a copy."""
    value = copy.deepcopy(value)
    path = rng.choice([p for p in paths(value) if p])
    parent = value
    for key in path[:-1]:
        parent = parent[key]
    key, roll = path[-1], rng.random()
    if roll < 0.55:
        parent[key] = copy.deepcopy(rng.choice(ODD))
    elif roll < 0.7:
        del parent[key]
    elif roll < 0.8 and isinstance(parent[key], int):
        parent[key] += rng.choice([1, -1])
    elif roll < 0.9 and isinstance(parent, dict):
        parent[rng.choice(["error", "usage", "extra", "object", "choices", "data", "method", "url", "endpoint", "refusal",
                           "tool_calls", "function_call", "input_tokens", "completion_tokens", "caps", "vectors",
                           "client_ids", "id", "status", "model", "prompt_tokens_details"])] = copy.deepcopy(rng.choice(ODD))
    elif isinstance(parent, list):
        parent.append(copy.deepcopy(parent[key]))
    return value


def compact(value):
    return json.dumps(value, separators=(",", ":"))


class Compare:
    def __init__(self, native):
        self.native, self.seen = native, Counter()

    def __call__(self, name, python, data, *, status=True, **fields):
        """Run both. `python` returns the value that the native check returns."""
        try:
            json.dumps(fields).encode()
        except ValueError:
            return None
        try:
            mine = python()
        except GatewayError as error:
            mine = error.status_code
        except (KeyError, TypeError, ValueError, AttributeError, OverflowError, RecursionError):
            mine = 503
        answer = self.native.check(name, data, **fields)
        theirs = answer.get("ok", answer.get("error"))
        refused = [not isinstance(v, (dict, list, str)) for v in (mine, theirs)]
        texts = [Names()(compact(v)) for v in (mine, theirs)]
        same = refused[0] == refused[1] and (texts[0] == texts[1] or refused[0] and not status)
        if not same:
            print(name, "python", texts[0][:1500], "native", texts[1][:1500], "data", data[:1500], str(fields)[:3000], sep="\n")
            raise SystemExit(1)
        self.seen[name, "refused" if refused[0] else "accepted"] += 1
        return None if refused[0] else mine


def round_of(rng, compare, provider):
    limits = BatchLimits(20_000, 6)
    strict = rng.random() < 0.5
    sizes = dict(max_bytes=20_000, max_lines=6, strict=strict)
    ceilings = frozenset(NAMES) if strict else frozenset()
    data = file_data(rng)

    def upload():
        wire, _, binding = batch_contract.prepare(
            data, NAMES, limits=limits, embedding_models=EMBEDDINGS, bind_vectors=True, private_rows=True, strict=ceilings)
        return dict(wire=wire.decode(), binding=binding, public=_public_input(wire, binding, 1 << 30).decode())

    made = compare("upload", upload, data, models=NATIVE_MODELS, **sizes)
    if made is None:
        return
    wire, binding = made["wire"].encode(), made["binding"]
    alias = binding["model"]
    route = MODELS[alias]
    rates = batch_pricing.BatchRates(route["input"], route["output"])

    def freeze(binding, wire=wire):
        def run():
            _, summary, again = batch_contract.prepare(
                wire, NAMES, expected=binding, limits=limits, embedding_models=EMBEDDINGS, bind_vectors=True, strict=ceilings)
            return batch_pricing.freeze(summary, again, route["model"], rates)
        return run

    common = dict(models=NATIVE_MODELS, alias=alias, input=route["input"], output=route["output"], **sizes)
    quote = compare("freeze", freeze(binding), wire, binding=binding, **common)
    assert quote is not None
    compare("freeze", freeze(binding, wire + b" "), wire + b" ", binding=binding, **common)

    # The provider works on it.
    name = provider.add_file(wire, "batch")
    marker, metadata = "0" * 63 + "f", rng.choice([None, {}, {"a": "\u00e9"}])
    job = Job("batch_fb_", "", "", "file-fb-", name, "", quote, marker, metadata, phase="live", revision=1)
    status, answer = provider.route("POST", "/v1/batches", {"content-type": "application/json"}, json.dumps(dict(
        input_file_id=name, endpoint=binding["endpoint"], completion_window="24h", metadata=jobs._metadata(job))).encode())
    remote, previous = answer["id"], None
    key = rng.choice(["sk-provider", "sk-provider", "R", "batch"])

    def look(answer, previous, expected):
        raw = json.dumps(answer).encode() if not isinstance(answer, bytes) else answer

        def run():
            import dataclasses
            body = strict_json(raw)
            response = SimpleNamespace(status_code=200, json_body=body)
            before = dataclasses.replace(job, snapshot=previous)
            try:
                seen, terminal = jobs._snapshot(before, response, key, expected)
            except KeyError:
                raise GatewayError(502, "") from None
            now = dataclasses.replace(before, snapshot=seen)
            return [seen, terminal, jobs.public(now), jobs.public(dataclasses.replace(now, phase="done" if terminal else "live"))]

        return compare("snapshot", run, raw, status=False, quote=quote, input_remote=name, marker=marker, metadata=metadata,
                       previous=previous, expected=expected, key=key)

    terminal = False
    while not terminal:
        for _ in range(4):
            bad = mutate(provider.jobs[remote], rng) if rng.random() < 0.7 else mangle(rng)(200, provider.jobs[remote])[1]
            look(bad, previous, rng.choice([None, remote, "batch_X"]))
        found = look(provider.jobs[remote], previous, rng.choice([None, remote]))
        if found is None:
            break
        previous, terminal = found[0], found[1]
        if not terminal:
            provider.advance(remote, rng)
    final = provider.jobs[remote]
    if not terminal:
        provider.advance(remote, rng, "completed")

    def project(raw, kind, quote):
        def run():
            shown, ids = batch_output.project_with_ids(raw, kind=kind, quote=quote)
            return dict(data=shown.decode(), ids=sorted(ids))
        return compare("project", run, raw, kind=kind, quote=quote)

    def settle(raw, snapshot, quote):
        def run():
            tally = batch_pricing.settle(quote, snapshot, raw)
            return [tally["prompt_tokens"], tally["completion_tokens"], tally["total_cost"]]
        compare("settle", run, raw or b"", quote=quote, snapshot=snapshot, output=raw is not None)

    for kind in ("output", "error"):
        file = provider.files.get(final.get(kind + "_file_id"))
        if file is None:
            continue
        raw = file["data"]
        fine = project(raw, kind, quote)
        project(raw, "error" if kind == "output" else rng.choice(["output", "input"]), quote)
        for _ in range(12):
            rows = [json.loads(row) for row in raw.splitlines()]
            at = rng.randrange(len(rows))
            # Mostly below the body, where the interesting members are.
            rows[at] = mutate(rows[at], rng)
            changed = b"".join(map(line, rows))
            if rng.random() < 0.1:
                changed = rng.choice([changed[:-1], changed + b"\n", changed + changed, changed[:-3], b"\n" + changed,
                                      changed.replace(b'"index"', b'"index":0,"index"', 1), changed.replace(b"0.25", b"1e999", 1),
                                      changed.replace(b"0.25", b"NaN", 1), changed.replace(b"hello", b"\\ud800", 1)])
            accepted = project(changed, kind, quote)
            if accepted is not None and kind == "output" and previous is not None:
                settle(changed, {**previous, "request_counts": {**previous.get("request_counts", {}), "completed": len(rows)}}, quote)
        project(raw, kind, mutate(quote, rng))
        if kind == "output" and fine is not None and terminal:
            settle(raw, previous, quote)
            settle(None, previous, quote)
            settle(raw, mutate(previous, rng), quote)
    if terminal and final.get("output_file_id") is None:
        settle(None, previous, quote)


def submission(rng, compare):
    body = dict(input_file_id=rng.choice(["file-a", "file-fb-" + "a" * 64, "file--a", "file-" + "a" * 129]), endpoint=CHAT,
                completion_window="24h", metadata={"a": "b"})
    if rng.random() < 0.8:
        body = mutate(body, rng)
    if rng.random() < 0.2:
        body["metadata"] = {str(i) * rng.choice([1, 32, 33]): "\u00e9" * rng.choice([1, 512, 513]) for i in range(rng.choice([1, 15, 16]))}
    raw = json.dumps(body).encode()
    if rng.random() < 0.1:
        raw = rng.choice([raw[:-1], raw + b" ", raw.replace(b"{", b'{"endpoint":1,', 1), raw.replace(b'"b"', b'"\\ud800"'), b"\xff"])

    def run():
        read = jobs.submission(raw)
        return dict(file=read["input_file_id"], endpoint=read["endpoint"], metadata=read.get("metadata"))

    compare("submission", run, raw)


def main():
    seed, seconds = int(sys.argv[1]), float(sys.argv[2])
    with TemporaryDirectory() as root:
        provider = Provider()
        native = Native(Site(root), provider)
        compare, end, rounds = Compare(native), time.time() + seconds, 0
        while time.time() < end:
            rng = random.Random(f"{seed}-{rounds}")
            round_of(rng, compare, provider)
            for _ in range(3):
                submission(rng, compare)
            if rounds % 200 == 0:
                provider.files.clear()
                provider.jobs.clear()
            rounds += 1
        native.close()
        provider.close()
    print("checks seed", seed, "rounds", rounds, "cases", sum(compare.seen.values()))
    print({f"{name} {how}": n for (name, how), n in sorted(compare.seen.items())})


main()
