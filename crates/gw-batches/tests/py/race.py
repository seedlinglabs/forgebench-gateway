"""Three processes on one database, two native and one Python, doing the same thing at once.

usage: race.py SEED SECONDS
"""
import json
import random
import sys
import time
from collections import Counter
from tempfile import TemporaryDirectory

from common import Native, PythonProcess, Site, create, upload
from provider import CHAT, Provider
from kill import rows
from routes import World, recompute


def main():
    seed, seconds = int(sys.argv[1]), float(sys.argv[2])
    rng, seen = random.Random(seed), Counter()
    with TemporaryDirectory() as root:
        site, provider = Site(root, daily=2_000_000_000), Provider()
        site.register("ka", "a")
        sides = [Native(site, provider), Native(site, provider), PythonProcess(site, provider)]
        world = World.__new__(World)
        world.site, world.provider = site, provider

        def together(*messages):
            """Start one message on each side at the same moment. None polls."""
            order = list(zip(sides, messages))
            rng.shuffle(order)
            for side, message in order:
                time.sleep(rng.choice([0, 0, 0.001, 0.004]))
                side.start("poll") if message is None else side.start("http", **message)
            return [side.finish() if message is None else side.reply(side.finish()) for side, message in zip(sides, messages)]

        def codes(name, replies):
            found = sorted(r[0] if isinstance(r, tuple) else 0 for r in replies)
            seen[f"{name} {found}"] += 1
            return found

        ask, end, rounds = Native.message, time.time() + seconds, 0
        while time.time() < end:
            rounds += 1
            file = json.loads(upload(rng.choice(sides), "ka", rows(CHAT, 3))[2])["id"]
            body = json.dumps(dict(input_file_id=file, endpoint=CHAT, completion_window="24h")).encode()
            submit = ask("POST", "/v1/batches", "ka", body, headers=[("content-type", "application/json")])
            before, erased = len(provider.jobs), sum(m == "DELETE" for m, _ in provider.calls)
            if rng.random() < 0.3:
                # Deleting and using a file exclude each other.
                messages = [submit, ask("DELETE", "/v1/files/" + file, "ka"), submit]
                rng.shuffle(messages)
                found = codes("create or delete", together(*messages))
                assert found.count(200) == 1, found
                erased = sum(m == "DELETE" for m, _ in provider.calls) - erased
                assert len(provider.jobs) - before == 1 - erased, found
                if len(provider.jobs) == before:
                    continue
            else:
                found = codes("create", together(submit, submit, submit))
                assert found == [200, 409, 409], found
                assert len(provider.jobs) == before + 1
            batch = json.loads(sides[0].http("GET", "/v1/batches", "ka", query="limit=1")[2])["data"][0]["id"]
            remote = list(provider.jobs)[-1]
            look = ask("GET", "/v1/batches/" + batch, "ka")
            cancel = ask("POST", f"/v1/batches/{batch}/cancel", "ka")
            if rng.random() < 0.4:
                found = codes("cancel", together(cancel, rng.choice([look, cancel]), cancel))
                assert provider.calls.count(("POST", f"/v1/batches/{remote}/cancel")) <= 1, found
            provider.advance(remote, rng, "cancelled" if provider.jobs[remote]["status"] == "cancelling" else "completed")
            site.make_due()
            for _ in range(20):
                replies = together(*(rng.choice([look, look, None]) for _ in sides))
                codes("settle", replies)
                if site.sql("SELECT phase FROM batch_jobs ORDER BY ordinal DESC LIMIT 1") == [("done",)]:
                    break
                site.make_due()
            else:
                raise AssertionError("not settled")
            final = [side.http("GET", "/v1/batches/" + batch, "ka") for side in sides]
            assert len({(f[0], f[2]) for f in final}) == 1 and final[0][0] == 200, final
        recompute(world)
        assert site.sql("SELECT count(*) FROM budget_attempts WHERE actual IS NULL") == [(0,)]
        for side in sides:
            side.close()
        provider.close()
    print("race seed", seed, "rounds", rounds, "jobs", len(provider.jobs))
    for name, count in sorted(seen.items()):
        print(" ", name, count)


if __name__ == "__main__":
    main()
