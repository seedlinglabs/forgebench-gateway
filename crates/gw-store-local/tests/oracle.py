"""The Python gateway's own limits, driven one JSON line at a time by the Rust tests."""

import asyncio
import json
import sqlite3
import struct
import sys
from functools import partial
from pathlib import Path

from fastapi.responses import Response

from forgebench_gateway import standalone_minute_limits as minutes
from forgebench_gateway.gateway_core.errors import GatewayError
from forgebench_gateway.gateway_core.idempotency import Conflict, Replay
from forgebench_gateway.gateway_core.rate_limit import MinuteLimiter, MinuteUsage
from forgebench_gateway.gateway_core.sqlite_idempotency import SQLiteIdempotencyStore, StorageError
from forgebench_gateway.gateway_core.sqlite_rate_limit import SQLiteMinutes
from forgebench_gateway.providers import execution
from forgebench_gateway.standalone_concurrency import ConcurrencyLimits

now = {"mono": 0.0, "wall": 0.0}
stores, holds, finishes, claims = {}, {}, {}, {}


def mono():
    return now["mono"]


def wall():
    return now["wall"]


class Released(Exception):
    pass


def limiter(rpm, tpm):
    return MinuteLimiter(rpm=rpm, tpm=tpm, clock=mono)


def windows_of(headers):
    # Native reports use in 64 bits. Beyond that no room is left in any window.
    return [[w.rpm, w.tpm, w.requests, min(w.tokens, 2**64 - 1)] for w in headers.windows]


def rendered(headers, status):
    response = Response(status_code=status)
    headers.apply(response)
    return {k: v for k, v in response.headers.items() if k.startswith("x-ratelimit")}


def owners(rows):
    return None if rows is None else {name: limiter(*bounds) for name, *bounds in rows}


def models(rows):
    return {(owner, alias): limiter(*bounds) for owner, alias, *bounds in rows} or None


async def op_minutes(c):
    try:
        store = minutes.ClientMinutes.configure(
            clients=owners(c["clients"]), client_models=models(c["client_models"]),
            teams=owners(c["teams"]), team_models=models(c["team_models"]),
            membership=dict(c["membership"]),
        )
        if c["path"] is not None:
            store.connect(partial(SQLiteMinutes, c["path"], clock=wall))
    except (ValueError, GatewayError) as error:
        return {"error": type(error).__name__}
    stores[c["store"]] = store
    return {}


async def op_app(c):
    stores[c["store"]] = limiter(*c["bounds"])
    return {}


async def op_time(c):
    now.update(mono=c["mono"], wall=c["wall"])
    return {}


async def op_reserve(c):
    call = execution.Call("/v1/chat/completions", c["alias"], "openai", "m", False, c["tokens"], 0, None, None)
    loop = asyncio.get_running_loop()
    entered, gate = loop.create_future(), loop.create_future()
    headers = minutes.MinuteHeaders()

    async def hook(client, call):
        entered.set_result(None)
        await gate

        async def finish(outcome):
            pass

        return finish

    async def run():
        minutes._minute_headers.set(headers)
        store = stores[c["store"]]
        if isinstance(store, MinuteLimiter):
            return await minutes.reserve(store, call)
        return await store.reserve(hook if c["hold"] else None, c["client"], call)

    task = asyncio.create_task(run())
    await asyncio.wait({task, entered}, return_when=asyncio.FIRST_COMPLETED)
    status, retry = 200, None
    if not task.done():
        holds[c["id"]] = (task, gate)
    else:
        try:
            finishes[c["id"]] = task.result()
        except KeyError:
            return {"status": 403}  # A client without a team. Python answers 500.
        except minutes.MinuteLimitExceeded as error:
            status, retry = 429, error.retry_after
        except GatewayError as error:
            return {"status": error.status_code}
    return {
        "status": status, "retry": retry, "windows": windows_of(headers), "headers": rendered(headers, status),
    }


async def op_commit(c):
    task, gate = holds.pop(c["id"])
    gate.set_result(None)
    try:
        finishes[c["id"]] = await task
    except GatewayError as error:
        return {"status": error.status_code}
    return {"status": 200}


async def op_release(c):
    task, gate = holds.pop(c["id"])
    if c["cancel"]:
        task.cancel()
    else:
        gate.set_exception(Released())
    try:
        await task
    except (Released, asyncio.CancelledError):
        return {"status": 200}
    except GatewayError as error:
        return {"status": error.status_code}


async def op_settle(c):
    usage = {"prompt_tokens": c["actual"], "completion_tokens": 0}
    try:
        await finishes[c["id"]](execution.Outcome("complete", usage, 200))
    except GatewayError as error:
        return {"status": error.status_code}
    return {"status": 200}


async def op_headers(c):
    """Several attempts of one client request, as a failover makes them."""
    headers = minutes.MinuteHeaders()
    for accepted, tokens, windows in c["attempts"]:
        headers.windows.extend(MinuteUsage(*window) for window in windows)
        try:
            headers.check(minutes.Admission(accepted), tokens)
        except minutes.MinuteLimitExceeded:
            pass
    return rendered(headers, c["status"])


async def op_replay(c):
    try:
        stores[c["store"]] = SQLiteIdempotencyStore(
            c["path"], max_entries=c["entries"], max_replay_bytes=c["bytes"], clock=wall,
        )
    except ValueError:
        return {"error": "ValueError"}
    return {}


async def op_claim(c):
    try:
        result = await stores[c["store"]].claim(c["scope"], c["key"], c["fingerprint"])
    except Conflict as error:
        return {"refused": [error.status, error.code, error.message]}
    except StorageError:
        return {"error": "unavailable"}
    if isinstance(result, Replay):
        return {"replay": [result.status, result.body.hex(), result.media_type]}
    claims[c["id"]] = result
    return {"claimed": True}


async def op_claim_floats(c):
    """Claim one key per float, with the fingerprint that standalone_replay.py builds."""
    values = [struct.unpack("<d", struct.pack("<Q", bits))[0] for bits in c["bits"]]
    for index, value in enumerate(values):
        text = json.dumps(["/v1", {"x": value}], allow_nan=False, sort_keys=True, separators=(",", ":"))
        await stores[c["store"]].claim("single", f"key-{index}", text)
    return {}


async def op_end(c):
    claim = claims.pop(c["id"]) if not c["again"] else claims[c["id"]]
    try:
        if c["how"] == "complete":
            await claim.complete(c["status"], bytes([c["byte"]]) * c["size"], c["mime"])
        else:
            await getattr(claim, c["how"])()
    except StorageError:
        return {"error": "unavailable"}
    return {}


async def op_slots(c):
    try:
        limits = ConcurrencyLimits(
            clients=c["clients"], teams=c["teams"], membership=c["membership"],
            directory=c["directory"], store=None,
        )
        limits.bind_policy()
    except ValueError:
        return {"error": "ValueError"}
    return {}


async def op_dump(c):
    """Everything in a database but the random names, to compare two files."""
    db = sqlite3.connect(Path(c["path"]).as_uri() + "?mode=ro", uri=True)
    try:
        schema = db.execute("SELECT type, name, tbl_name, sql FROM sqlite_master ORDER BY name").fetchall()
        result = {"schema": schema, "version": db.execute("PRAGMA user_version").fetchone()}
        for table in [row[1] for row in schema if row[0] == "table"]:
            columns = [row[1] for row in db.execute(f"PRAGMA table_info({table})")]
            names = [
                "owner IS NULL, length(owner)" if name == "owner" else f"length({name})" if name == "id" and
                table == "minute_calls" else f"typeof({name}), quote({name})" for name in columns
            ]
            result[table] = sorted(map(repr, db.execute(f"SELECT {', '.join(names)} FROM {table}")))
        return result
    finally:
        db.close()


async def op_race(c):
    """Ask as fast as possible with real clocks. The caller checks the totals."""
    accepted = 0
    if c["what"] == "minutes":
        limits = {"c": MinuteLimiter(rpm=c["rpm"], tpm=c["tpm"])}
        store = SQLiteMinutes(c["path"], limits, {})

        async def one(index):
            async with store.reserve("c", "m", c["tokens"], pending=index % 2 == 0) as (decision, _):
                return decision.accepted
    else:
        store = SQLiteIdempotencyStore(c["path"])

        async def one(index):
            for _ in range(200):
                try:
                    claim = await store.claim("client:c", f"key-{index}", "same")
                except Conflict as error:
                    if error.code != "idempotency_key_in_flight":
                        raise
                    await asyncio.sleep(0.005)
                    continue
                if isinstance(claim, Replay):
                    assert claim.body == f"answer-{index}".encode()
                    return False
                await claim.complete(200, f"answer-{index}".encode(), "application/json")
                return True
            raise AssertionError("claim never ended")

    for start in range(0, c["count"], 8):
        accepted += sum(await asyncio.gather(*map(one, range(start, min(start + 8, c["count"])))))
    return {"accepted": accepted}


async def main():
    for line in sys.stdin:
        command = json.loads(line)
        answer = await globals()["op_" + command.pop("op")](command)
        sys.stdout.write(json.dumps(answer) + "\n")
        sys.stdout.flush()


asyncio.run(main())
