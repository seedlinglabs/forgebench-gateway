"""The other checks of objects.py. See there."""
import base64, collections, ctypes, json, os, random, shutil, signal, socket, sqlite3, struct, subprocess, sys, threading, time
from contextlib import closing
from pathlib import Path

CHAT, EMBED = "/v1/chat/completions", "/v1/embeddings"


def run(mode, seed, count, objects):
    global O; O = objects
    {"caches": caches, "slow": slow, "poll": poll, "kill": kill, "lost": lost, "holds": holds}[mode](seed, count)


def rows(count, alias="chat"):
    from provider import line
    return b"".join(line(dict(custom_id=f"row-{n}", method="POST", url=CHAT, body=dict(model=alias, messages=[dict(role="user", content="hi")], max_tokens=9))) for n in range(count))


def upload(g, key, data):
    from common import multipart
    body, head = multipart(data); return g.http("POST", "/v1/files", key, body, headers=[head])


def create(g, key, file):
    return g.http("POST", "/v1/batches", key, json.dumps(dict(input_file_id=file, endpoint=CHAT, completion_window="24h")).encode(), headers=[("content-type", "application/json")])


def unresolved(g):
    out, after = [], 0
    while after is not None: page = g.reconcile("inspect", ledger_id=g.ledger, after=after)["ok"]; out += page["unresolved"]; after = page["next"]
    return out


def ok(reply):
    assert reply[0] == 200, reply; return json.loads(reply[2])


# ------------------------------------------------------------------------------------------------ caches
def caches(seed, count):
    """Random equal and almost equal requests. Same answers, cache headers, charges, minutes and provider calls."""
    seen = collections.Counter(); models = {"chat": "gpt-4.1-mini", "tools": "gpt-4o", "vec": "text-embedding-3-small"}
    for number in range(seed, seed + count):
        rng = random.Random(number); coalesce = number % 2 == 1; bounds = {"ttl_seconds": 2 if number % 3 == 0 else 60, "max_entries": 3 if number % 5 == 0 else 50, "coalesce": coalesce}
        def tweak(p):
            p.pop("managed_batches"); p.update(chat_cache=bounds, embedding_cache=bounds, tool_allowlists={"chat2": ["lookup"]}, cost_estimate_units_per_usd=1000, response_cost_header=True)
            p["client_limits"] = {c: {"rpm": 100_000, "tpm": 10_000_000} for c in "abc"}
        worlds = [O.World(n, [l], number, tweak=tweak) for n, l in (("a", "native"), ("b", "python"))]; asked = collections.Counter()
        extra = {"value": []}
        def play(w):
            def answer(method, path, raw):
                body = json.loads(raw); n = sum(1 for m, p, *_ in w.up.log)
                if extra["value"] == "fail": return 500, [("content-type", "application/json")], b'{"error":{"message":"no"}}', False
                headers = [("content-type", "application/json"), *extra["value"]]
                if path == EMBED:
                    items = body["input"] if isinstance(body["input"], list) else [body["input"]]; size = body.get("dimensions", 1536); vector = [0.25] * size
                    if body.get("encoding_format") == "base64": vector = base64.b64encode(struct.pack(f"<{size}f", *vector)).decode()
                    reply = dict(object="list", model=body["model"], data=[dict(object="embedding", index=i, embedding=vector) for i in range(len(items))], usage=dict(prompt_tokens=7 + n, total_tokens=7 + n))
                else:
                    reply = dict(id=f"chatcmpl-{n}", object="chat.completion", created=1_700_000_000 + n, model=body["model"], choices=[dict(index=0, message=dict(role="assistant", content=f"answer {n}", refusal=None), logprobs=None, finish_reason="stop")],
                        usage=dict(prompt_tokens=9, completion_tokens=3, total_tokens=12))
                return 200, headers, json.dumps(reply).encode(), False
            return answer
        for w in worlds: w.up.script = play(w)
        for at in range(60):
            alias = rng.choice(["chat"] * 4 + ["chat2"] + ["vec"] * 3); key = rng.choice(["ka", "ka", "ka2", "kb"])
            if alias == "vec":
                path, body = EMBED, {"model": alias, "input": rng.choice(["one", "two", ["one", "two"]]), **rng.choice([{}, {}, {"dimensions": 4}, {"encoding_format": "base64"}])}
            else: path, body = CHAT, {"model": alias, "messages": [{"role": "user", "content": rng.choice(["one", "two"])}], "max_tokens": rng.choice([9, 9, 20]), "temperature": rng.choice([0, 0, 0, 0, 1]), **rng.choice([{}] * 9 + [{"user": "u"}])}
            headers = [("authorization", "Bearer " + key), ("content-type", "application/json"), *rng.choice([[]] * 9 + [[("cache-control", "no-cache")], [("cache-control", "no-store")], [("x-other", "1")], [("x-stainless-lang", "python")], [("pragma", "no-cache")]])]
            raw = json.dumps(body).encode(); raw = raw if rng.random() > .05 else raw.replace(b'{"model"', b'{ "model"')
            query = "?a=1" if rng.random() < .03 else ""; extra["value"] = rng.choice([[]] * 12 + [[("cache-control", "no-store")], [("vary", "x")], "fail"])
            if rng.random() < .05: time.sleep(2.1)
            answers = []
            for w in worlds:
                s, h, b = w.sides[0].request("POST", path + query, headers, raw); b = b.decode()
                import re
                # The native gateway passes the provider's text on, so only spaces may differ. That is not about caches.
                b = json.loads(b); h = [x for x in h if x[0] != "content-length"]
                if dict(h).get("x-forgebench-cache") == "hit" and "created" in b: assert re.fullmatch("chatcmpl-local-[0-9a-f]{32}", b["id"]) and abs(b["created"] - time.time()) < 5; b["id"] = b["created"] = "LOCAL"
                answers.append((s, h, b, len(w.up.log)))
            if answers[0] != answers[1]:
                raise AssertionError((number, at, bounds, headers[2:], body, answers))
            seen[dict(answers[0][1]).get("x-forgebench-cache", "none") + f" {answers[0][0]}"] += 1
        # Equal requests at once.
        extra["value"] = []; body = json.dumps({"model": "chat", "messages": [{"role": "user", "content": "together"}], "max_tokens": 9, "temperature": 0}).encode(); sent = []
        for w in worlds:
            before = len(w.up.log); w.up.delay = lambda *_: time.sleep(.4); found = []
            go = [threading.Thread(target=lambda: found.append(w.sides[0].request("POST", CHAT, [("authorization", "Bearer ka"), ("content-type", "application/json")], body))) for _ in range(6)]
            [t.start() for t in go]; [t.join() for t in go]; w.up.delay = None
            sent.append((len(w.up.log) - before, sorted(dict(r[1]).get("x-forgebench-cache", "none") for r in found), {r[0] for r in found}))
        assert sent[0] == sent[1] and sent[0][0] == (1 if coalesce else 6), sent; seen["six at once"] += 1
        spent = [sorted(w.site.sql("SELECT scope, estimate, actual FROM budget_attempts"), key=str) for w in worlds]; assert spent[0] == spent[1], "charges"
        seen["ledger rows"] += len(spent[0]); [w.close() for w in worlds]
    print("caches", dict(seen))


# ------------------------------------------------------------------------------------------------ slow customers
def slow(seed, count):
    """Slow uploads and slow provider calls of one customer. How long does another one wait?"""
    for language in ("native", "python"):
        w = O.World("a", [language], 1, limits=False, max_bytes=4 << 20, max_lines=1000); g = w.sides[0]; ready = ok(upload(g, "kc", rows(2)))["id"]
        def time_other():
            start = time.time()
            try: s = g.request("GET", f"/v1/files/{ready}", [("authorization", "Bearer kc")], timeout=6)[0]
            except (OSError, O.Broken): s = "timed out"
            return s, round(time.time() - start, 2)
        def drip(n, key):
            out = []
            for _ in range(n):
                s = socket.create_connection(("127.0.0.1", g.port)); s.sendall(f"POST /v1/files HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {key}\r\ncontent-type: multipart/form-data; boundary=B\r\ncontent-length: 1000000\r\n\r\n--B".encode()); out.append(s)
            return out
        held = drip(16, "ka") + drip(16, "kb"); time.sleep(1); print(language, "32 stalled uploads of a and b, then c reads:", time_other())
        if language == "native":
            start = time.time(); held[0].settimeout(60); alive = True
            def tickle():
                while alive:
                    for s in held[:1]:
                        try: s.sendall(b"x")
                        except OSError: return
                    time.sleep(2)
            threading.Thread(target=tickle, daemon=True).start(); first = held[0].recv(200).split(b"\r\n")[0]; alive = False
            print("  an upload that sends a byte every two seconds ends after", round(time.time() - start), "s with", first.decode())
        [s.close() for s in held]; time.sleep(.5)
        go = threading.Event(); w.up.delay = lambda m, p: go.wait(15) if threading.current_thread() and w.up.log[-1][1].endswith(tuple(slow_ids)) else None; slow_ids = ["x"]
        mine = ok(upload(g, "ka", rows(1)))["id"]; name = w.up.log[-1]; slow_ids[0] = list(w.provider.files)[-1]
        waiting = [threading.Thread(target=lambda: g.request("GET", f"/v1/files/{mine}", [("authorization", "Bearer ka")])) for _ in range(6)]; [t.start() for t in waiting]; time.sleep(1)
        print(language, "6 slow provider calls of a, then c reads:", time_other()); go.set(); [t.join() for t in waiting]; w.up.delay = None
        # A healthy large upload over a slow line: 1.5 MB at 40 kB/s.
        if language == "native":
            from common import multipart
            big = rows(600).replace(b'"hi"', b'"' + b"y" * 2300 + b'"'); body, head = multipart(big); start = time.time()
            with closing(socket.create_connection(("127.0.0.1", g.port))) as s:
                s.sendall(f"POST /v1/files HTTP/1.1\r\nhost: x\r\nauthorization: Bearer kb\r\n{head[0]}: {head[1]}\r\ncontent-length: {len(body)}\r\n\r\n".encode())
                for i in range(0, len(body), 4000): s.sendall(body[i:i + 4000]); time.sleep(.1)
                s.settimeout(30); print("  a healthy upload of", len(body), "bytes at 40 kB/s took", round(time.time() - start), "s:", g.read(s)[0])
        w.close()


# ------------------------------------------------------------------------------------------------ polling and stopping
def poll(seed, count):
    """Settled in the background by either language, also after a switch. SIGTERM during a poll and a submission."""
    for first, second in (("native", "python"), ("python", "native")):
        w = O.World("a", [first], seed, poll="10"); g = w.sides[0]; ids = [ok(create(g, "ka", ok(upload(g, "ka", rows(3)))["id"]))["id"] for _ in range(3)]
        for job in list(w.provider.jobs)[:2]: w.provider.advance(job, random.Random(1), "completed")
        for _ in range(60):
            if w.site.sql("SELECT count(*) FROM batch_jobs WHERE phase='done'")[0][0] == 2: break
            time.sleep(.5)
        else: raise AssertionError(first + " did not settle")
        start = time.time(); code = g.stop(); took = round(time.time() - start, 1); w.provider.advance(list(w.provider.jobs)[2], random.Random(1), "completed"); h = w.gate(second); w.sides = [h]
        for _ in range(60):
            if w.site.sql("SELECT count(*) FROM batch_jobs WHERE phase='done'")[0][0] == 3: break
            time.sleep(.5)
        else: raise AssertionError(second + " did not settle after the switch")
        assert all(ok(h.http("GET", "/v1/batches/" + i, "ka"))["status"] == "completed" for i in ids); O.steps.recompute(w)
        print("poll", first, "settled 2, stopped in", took, "s with", code, "then", second, "settled the third"); w.close()
    # Stop while the provider takes three seconds over a poll.
    w = O.World("a", ["native"], seed, poll="10"); g = w.sides[0]; ok(create(g, "ka", ok(upload(g, "ka", rows(1)))["id"])); w.provider.advance(list(w.provider.jobs)[0], random.Random(1), "completed")
    hit = threading.Event(); w.up.delay = lambda m, p: (hit.set(), time.sleep(3)) if p.startswith("/v1/batches/") else None
    assert hit.wait(20); start = time.time(); code = g.stop(); done = w.site.sql("SELECT phase FROM batch_jobs"); print("stop during a poll:", code, round(time.time() - start, 1), "s, job", done); assert code == 0 and done == [("done",)]; O.steps.recompute(w); w.sides = []; w.close()


# ------------------------------------------------------------------------------------------------ a lost answer
def lost(seed, count):
    """The provider takes the batch and the answer never arrives. Held, logged without private text, found, bound."""
    for language in ("native", "python"):
        w = O.World("a", [language], seed); g = w.sides[0]; file = ok(upload(g, "ka", rows(2)))["id"]; real = w.provider.serve
        def serve(method, path, headers, body): status, data = real(method, path, headers, body); return (status, b'{"broken') if (method, path) == ("POST", "/v1/batches") else (status, data)
        w.provider.serve = serve; reply = O.show(create(g, "ka", file)); w.provider.serve = real; again = create(g, "ka", file)[0]; text = g.text()
        [record] = g.reconcile("inspect", ledger_id=g.ledger)["ok"]["unresolved"]; bad = [s for s in (file, "ka\"", "hi", "batch_R", "file-R", g.environ["OPENAI_API_KEY"], "client:") if s in text]
        print(language, "client", reply[0], "again", again, "record", record["stage"], "held", w.site.sql("SELECT DISTINCT actual FROM budget_attempts"), "logged", record["attempt"] in text, "private text in the log", bad)
        print("   ", [l for l in text.splitlines() if "submission" in l])
        early = g.reconcile("abandon", ledger_id=g.ledger, attempt=record["attempt"], evidence="confirmed_non_submission")
        assert "error" in early and "error" in g.reconcile("release", ledger_id=g.ledger, attempt=record["attempt"]); w.sides[0] = g
        print("    bind", g.reconcile("bind", ledger_id=g.ledger, attempt=record["attempt"], provider_id=list(w.provider.jobs)[0])); w.provider.advance(list(w.provider.jobs)[0], random.Random(1), "completed"); print("    refresh", g.reconcile("refresh", ledger_id=g.ledger, attempt=record["attempt"])); O.steps.recompute(w); w.close()


# ------------------------------------------------------------------------------------------------ holds
def holds(seed, count):
    """An error status never releases a hold. A connection that was never made does, in the native gateway only (exception 9.4)."""
    lib, plays = O.load_stored(); ledger_id, _ = lib.template(O.TOP / "template"); ask = {"model": "mini", "input": "hi", "store": True, "max_output_tokens": 100}
    calm = type("Calm", (), {"changes": {}})
    for language in ("native", "python"):
        w = O.World("a", [language], seed); g = w.sides[0]; real = w.provider.serve; found = {}
        s = O.Stored(O.TOP / f"s-{language}", [language], O.TOP / "template", ledger_id, calm, lib, lib.PROVIDER_KEY)
        def held(site): return [a is None for (a,) in site("SELECT max(actual) FROM budget_attempts GROUP BY attempt ORDER BY min(rowid)")]
        def stored_sql(text):
            with closing(sqlite3.connect(s.path)) as db: return db.execute(text).fetchall()
        def both(name, file):
            before = len(held(w.site.sql)), len(held(stored_sql)); a = create(g, "ka", file)[0]
            b = s.sides[0].request("POST", "/v1/responses", [("authorization", "Bearer client-key-one"), ("content-type", "application/json")], json.dumps(ask).encode())[0]
            found[name] = (a, held(w.site.sql)[before[0]:], b, held(stored_sql)[before[1]:])
        for status in (302, 400, 401, 404, 429, 500, 503):
            file = ok(upload(g, "ka", rows(1)))["id"]; s.reply = {"status": status, "headers": [["content-type", "application/json"]], "body": '{"error":{"message":"no"}}'}
            w.provider.serve = lambda m, p, h, b, status=status: (status, b'{"error":{"message":"no"}}') if (m, p) == ("POST", "/v1/batches") else real(m, p, h, b)
            both(status, file); w.provider.serve = real
        assert all(v[1] == [True] and v[3] == [True] for v in found.values()), found
        s.reply = {"fail": "connect"}; old = s.sides[0]; env = {k: v for k, v in old.environ.items()}; old.stop(); s.sides = [O.Gate(language, env)]  # No kept connection.
        # Read the file, then take the provider away before the submission.
        file = ok(upload(g, "ka", rows(1)))["id"]
        def leave(m, p):
            if p.endswith("/content"): O.PROVIDER.offline = True
        w.up.delay = leave; both("no connection", file); O.PROVIDER.offline = False; w.up.delay = None
        print(language, {k: v for k, v in found.items()}); w.close(); [x.stop() for x in s.sides]


# ------------------------------------------------------------------------------------------------ kills
def kill(seed, count):
    """Kill the running gateway at a random file, lock or network operation, start the other language, recover."""
    shim = "/tmp/kill.so"; subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-o", shim, str(O.CRATES / "gw-batches/tests/py/kill.c"), "-ldl"], check=True); seen = collections.Counter()
    for number in range(seed, seed + count):
        rng = random.Random(number); victim = "native" if number % 4 else "python"; other = "python" if number % 2 else "native"
        w = O.World("a", [], number, poll="10"); g = None; done = []
        # The first start creates the tables, so that a kill mostly hits requests.
        w.gate(victim).stop()
        env = {"LD_PRELOAD": shim, "KILL_AT": str(rng.choice([rng.randint(60, 900), rng.randint(900, 9000)]))}
        if number % 5 == 0: env["KILL_TORN"] = "1"
        stop = threading.Event(); answers = []
        try:
            g = w.gate(victim, env)
            def client(key, n):
                r = random.Random(n)
                while not stop.is_set():
                    try:
                        s = upload(g, key, rows(r.randint(1, 3)));
                        if s[0] != 200: answers.append(("upload", s[0], None)); continue
                        file = json.loads(s[2])["id"]; s = create(g, key, file); answers.append(("create", s[0], json.loads(s[2]).get("id") if s[0] == 200 else None))
                        if s[0] == 200 and r.random() < .5:
                            with w.up.batches.lock: w.provider.advance(r.choice(list(w.provider.jobs)), r, "completed")
                            g.http("GET", "/v1/batches/" + json.loads(s[2])["id"], key)
                        if s[0] == 200 and r.random() < .3: g.http("POST", "/v1/batches/" + json.loads(s[2])["id"] + "/cancel", key)
                        if r.random() < .2: g.http("DELETE", "/v1/files/" + file, key)
                    except (O.Broken, OSError, ValueError): return
            threads = [threading.Thread(target=client, args=(k, number * 10 + i)) for i, k in enumerate(("ka", "kb", "kc"))]; [t.start() for t in threads]
            for _ in range(80):
                if g.process.poll() is not None: break
                time.sleep(.1)
            stop.set()
        except SystemExit: seen["killed at start"] += 1
        if g is not None and g.process.poll() is None: g.process.kill(); seen["killed from outside"] += 1
        if g is not None: g.process.wait(); [t.join() for t in threads]
        seen[victim] += 1; seen[f"recovered by {other}"] += 1
        h = w.gate(other); w.sides = [h]; tool = w.gate("native") if other == "python" else h; O.steps.recompute(w)
        for what, status, handle in answers:
            seen[f"{what} {status}"] += 1
            if handle: assert any(h.http("GET", "/v1/batches/" + handle, k)[0] == 200 for k in ("ka", "kb", "kc")), "a confirmed batch is gone"
        ledger = dict(ledger_id=h.ledger)
        while True:
            page = unresolved(h); moved = False
            for r in page:
                of = dict(ledger, attempt=r["attempt"]); seen["found " + r["stage"]] += 1
                if r["stage"] == "pending": assert h.reconcile("release", **of) == {"ok": {"stage": "released"}}; moved = True
                elif r["stage"] == "dispatched":
                    [(blob,)] = w.site.sql("SELECT envelope FROM batch_jobs WHERE attempt=?", r["attempt"]); marker = json.loads(O.Fernet(O.STORAGE_KEY).decrypt(blob))[2]["marker"]
                    match = [n for n, j in w.provider.jobs.items() if j["metadata"]["forgebench_batch_intent"] == marker]; assert "error" in h.reconcile("release", **of), "refunded a claim"
                    if match: assert h.reconcile("bind", **of, provider_id=match[0]).get("ok"), "bind"; seen["bound"] += 1
                    else:
                        assert "error" in tool.reconcile("abandon", **of, evidence="confirmed_non_submission"), "a young claim was refunded"
                        w.site.sql("UPDATE batch_jobs SET poll_after=poll_after-600 WHERE phase='dispatched'"); assert tool.reconcile("abandon", **of, evidence="confirmed_non_submission") == {"ok": {"stage": "released"}}; seen["abandoned"] += 1
                    moved = True
            if not moved: break
        for name, job in list(w.provider.jobs.items()):
            if job["input_file_id"] in w.provider.files: w.provider.advance(name, random.Random(7), "cancelled" if job["status"] == "cancelling" else "completed")
        for _ in range(4):
            for r in unresolved(h): h.reconcile("refresh", **ledger, attempt=r["attempt"])
        assert tool.reconcile("deletes", **ledger)["ok"]["unknown"] == 0; left = unresolved(h); orphans = {j["input_file_id"] for j in w.provider.jobs.values()} - set(w.provider.files)
        if len(left) > len(orphans):
            why = []
            for r in left:
                [(blob,)] = w.site.sql("SELECT envelope FROM batch_jobs WHERE attempt=?", r["attempt"]); job = json.loads(O.Fernet(O.STORAGE_KEY).decrypt(blob))[2]
                py = w.gate("python"); w.up.log.clear(); why.append((py.cli("refresh", dict(ledger, attempt=r["attempt"])), list(w.up.log), {f: {k: v for k, v in w.provider.files[f].items()} for f in [(job["snapshot"] or {}).get("error_file_id")] if f in w.provider.files}, h.cli("refresh", dict(ledger, attempt=r["attempt"])), {k: job[k] for k in ("remote", "phase", "cancel_sent", "snapshot")}, w.provider.jobs.get(job["remote"]), h.text()[-600:]))
            raise AssertionError((number, victim, other, env, len(orphans), why))
        O.steps.recompute(w); seen["submissions"] += len(w.provider.jobs); w.sides += [tool] if tool is not h else []; w.close()
        if number % 10 == 0: print(number, dict(seen), flush=True)
    print("kill", dict(seen))
