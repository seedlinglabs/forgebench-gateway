"""Break the code on purpose, one fault at a time, in a private copy. Each has to be noticed.

    ../../system.sh faults-1 ... faults-6      a sixth of the list each. `faults` runs all. Exit 1 if one goes unnoticed or no longer fits the code.
    ../../system.sh faults NAME...             these only. `none` must pass everything.

An entry is the file, the text, what it becomes, and the tests that should notice, the quick ones first. Everything comes from the committed
sources with the working tree's tests. A fault that a change of the code has made meaningless has to be replaced here, not dropped.
"""
import os, subprocess, sys, time
from pathlib import Path

S, B, A, K, V = "gw-server/src/", "gw-batches/src/", "gw-attempts/src/", "gw-store-sqlite/src/", "gw-store-valkey-money/src/"
SUITES = {
    "server": ("gw-server", "cargo test --no-fail-fast --lib --test access --test memory --test whole"), "service": ("gw-batches", "cargo test --test service"),
    "attempts": ("gw-attempts", "cargo test --no-fail-fast --lib --test cancel --test flow --test late --test unproven --test review --test model"), "release": ("gw-attempts", "cargo test --test release"),
    "admission": ("gw-attempts", "cargo test --test admission"), "http": ("gw-http-server", "cargo test --test server"), "keys": ("gw-store-sqlite", "cargo test --lib keys"), "stale": ("gw-store-sqlite", "STALE_SECONDS=8 cargo test --test stale"), "money": ("gw-store-valkey-money", "cargo test --lib"),
    **{n: ("gw-server", "cargo build && cp $CARGO_TARGET_DIR/debug/forgebench-gateway /tmp/gw-$$ && BINARY=/tmp/gw-$$ python3 tests/py/" + c) for n, c in dict(guards="review.py guards", stored="objects.py stored 0 6", caches="objects.py caches 0 2", poll="objects.py poll 0 1").items()}}
FAULTS = {
    # Who may do what
    "expired-key-accepted": (S + "auth.rs", "found.filter(live).ok_or_else(refused)", "{ let _ = live; found.ok_or_else(refused) }", "server"),
    "reserved-secret-as-key": (S + "auth.rs", "if reserved.contains(&digest) {", "if reserved.contains(&digest) && false {", "server"),
    "two-credentials-accepted": (S + "auth.rs", "let (Some((name, value)), None) = (found.next(), found.next()) else", "let (Some((name, value)), _) = (found.next(), found.next()) else", "server"),
    "no-recheck-of-leased-key": (S + "app.rs", "if self.keys.recheck() && self.authenticate", "if false && self.keys.recheck() && self.authenticate", "server"),
    "changed-grant-accepted": (S + "app.rs", "if self.keys.recheck() && self.authenticate(req, accept, grant).await? != *caller {", "if self.keys.recheck() && self.authenticate(req, accept, grant).await? != *caller && false {", "server"),
    "python-serves-a-revoked-key": (S + "app.rs", "&& let Err(refused) = self.known_here(&mut req, route, out).await", "&& let Err(refused) = Ok::<(), Stop>(())", "server"),
    "stored-without-team-check": (S + "managed.rs", "if self.config.access.lacks_team(&caller) {", "if self.config.access.lacks_team(&caller) && false {", "server"),
    "invoke-without-team-check": (S + "app.rs", "// 3. A replayed reply would bypass every later check of the team.\n        if self.config.access.lacks_team(&caller) {", "if self.config.access.lacks_team(&caller) && false {", "server"),
    "google-lists-without-team": (S + "app.rs", "        if access.lacks_team(caller) {\n            return Err(no_team().into());", "        if access.lacks_team(caller) && false {\n            return Err(no_team().into());", "server"),
    "managed-model-grant-ignored": (S + "managed.rs", "&& access.model_allowed(caller, alias)", "&& (access.model_allowed(caller, alias) || true)", "server"),
    "managed-tool-rules-ignored": (S + "managed.rs", "&& !tools.contains_key(alias)", "&& (!tools.contains_key(alias) || true)", "server"),
    "batch-team-grant-ignored": (S + "managed.rs", "access.member_refusal(caller, endpoint.path()).is_none()", "(access.member_refusal(caller, endpoint.path()).is_none() || true)", "server"),
    "batches-take-storage-key": (B + "service.rs", "if caller.digest == key_digest(self.settings.storage_key.expose()) {", "if false && caller.digest == key_digest(self.settings.storage_key.expose()) {", "service"),
    "stale-remember": (K + "keys.rs", ".filter(|_| self.turn == turn)", ".filter(|_| self.turn == turn || true)", "keys"),
    "key-version-ignored": (K + "keys.rs", "        let changed = self.version != version;", "        let changed = self.version == 0;", "stale"),
    "stored-reaches-stateless": (S + "app.rs", "self.create_stored(req, &caller, &request.text.value()).await?;", "", "stored"),
    "cache-ignores-tool-rules": (S + "app.rs", "self.caches.bind(op, route, &caller, req, tools.allowed.contains_key(&*alias))", "self.caches.bind(op, route, &caller, req, false)", "caches"),
    # Who counts
    "objects-open-beside-python": (S + "build.rs", "(Some(providers), Some(file), Some(keys), Some(budget)) if owner.whole().is_none() =>", "(Some(providers), Some(file), Some(keys), Some(budget)) =>", "server"),
    "limits-split-ignored": (S + "owner.rs", "} else if in_memory && split {", "} else if in_memory && split && false {", "server"),
    "batch-slot-not-taken": (S + "managed.rs", "let slot = match &self.slots {\n            None => Ok(None),", "let slot = match &self.slots {\n            None => Ok(None),\n            Some(_) if true => Ok(None),", "server"),
    "batch-slot-leaks": (S + "managed.rs", "if let Some(slot) = slot {\n                    slot.release().await;\n                }", "std::mem::forget(slot);", "server"),
    # Files have a second rule of their own in managed.rs, which this one hides.
    "endless-upload": ("gw-http-server/src/conn.rs", "        if config.body_rate > 0 {", "        if config.body_rate > 0 && false {", "http"),
    "download-memory-not-counted": (B + "service.rs", "reply.memory = Some(memory);", "drop(memory);", "service"),
    "result-memory-not-waited": (B + "batches/exchange.rs", "let _memory = match room {", "let _memory = match room.filter(|_| false) {", "service"),
    "work-place-not-taken": (B + "service.rs", "let _slot = room.enter(Kind::Work).await?;", "", "service"),
    "upload-place-not-taken": (B + "service.rs", "let place = if upload {", "let place = if upload && false {", "service"),
    "tree-not-counted": (S + "app.rs", "room.hold(length as u64, text.values())?;", "let _ = length;", "server"),
    "stream-keeps-body": (S + "app.rs", "        req.body = Bytes::new();\n", "", "server"),
    "chunked-not-counted": (S + "app.rs", "            room.hold(size, 0)?;", "", "server"),
    "client-count-leaks": (S + "memory.rs", "*own = own.saturating_sub(bytes);", "*own = own.saturating_sub(bytes / 2);", "server"),
    # Money
    "caps-without-team": (S + "build.rs", "own.into_iter().chain(team).collect()", "{ drop(team); own.into_iter().collect() }", "caches"),
    "unknown-usage-released": (A + "admission.rs", "(Proof::Unknown, _) | (_, None) => Charge::Pending,", "(Proof::Unknown, _) => Charge::Exact(Units::ZERO),\n            (_, None) => Charge::Pending,", "attempts"),
    "unsent-stays-held": (A + "admission.rs", "(Proof::Unsent, _) => Charge::Exact(Units::ZERO),", "(Proof::Unsent, _) => Charge::Pending,", "attempts"),
    "sent-without-a-hold": (A + "admission.rs", "            Err(StoreError::Exceeded) => {\n                Err(GatewayError::limit(\"insufficient_quota\", \"Gateway budget exceeded\"))\n            }", "            Err(StoreError::Exceeded) => Ok(None),", "attempts"),
    "replayed-attempt-is-sent": (A + "admission.rs", "            Ok(true) => Ok(Some(Money { store: store.clone(), hold })),\n            Ok(false) | Err(StoreError::Conflict) =>", "            Ok(_) => Ok(Some(Money { store: store.clone(), hold })),\n            Err(StoreError::Conflict) =>", "admission"),
    "late-settlement-forgotten": (A + "late.rs", "Err(SettleFailure::Retry) => settling.late(),", "Err(SettleFailure::Retry) => return Ok(()),", "attempts"),
    "minute-refusal-ignored": (A + "admission.rs", "return (Some(refused), Err(too_fast(retry_after)));", "return (Some(refused), Ok(self.held(call, None, None)));", "admission"),
    "error-forgets-known-job": (B + "batches/exchange.rs", "Failure { observed: true, ..error.into() }", "Failure { observed: false, ..error.into() }", "service"),
    "unconfirmed-not-logged": (B + "service.rs", "unconfirmed.open = !known;", "unconfirmed.open = false && known;", "service"),
    "stop-ignores-objects": (S + "managed.rs", "timeout(limit, idle).await.is_ok()", "{ drop(idle); let _ = limit; true }", "poll"),
    "polling-never-starts": (S + "serve.rs", "app.start();", "", "poll"),
}
# Only with native-review/system/02 and 03.
if "give_back" in Path(os.environ["SOURCE"], A + "late.rs").read_text(): FAULTS |= {
    "lost-hold-stays": (A + "admission.rs", "late::release(&self.tasks, &self.log, budget.store.clone(), hold);", "let _ = &budget.store;", "release"),
    "latecomer-forgotten": (A + "late.rs", "Err(SettleFailure::Refused(StoreError::Missing)) => match store.reserve(hold).await", "Err(SettleFailure::Refused(StoreError::Missing)) if true => return true,\n                Err(SettleFailure::Refused(StoreError::Missing)) => match store.reserve(hold).await", "release")}
if "LATECOMER" in Path(os.environ["SOURCE"], V + "allowance.rs").read_text(): FAULTS |= {
    "late-allowance-stays": (V + "allowance.rs", "&& marks < LATECOMER", "&& marks < LATECOMER * 0", "money")}


def main():
    part, names = sys.argv[1], sys.argv[2:]; own = Path("/target/faults", part); crates = own / "crates"; own.mkdir(parents=True, exist_ok=True); env = os.environ | {"CARGO_TARGET_DIR": str(own / "target"), "STALE_SECONDS": "8"}; bad = []
    subprocess.run(["rsync", "-a", "--checksum", "--delete", "--exclude", "corpus", os.environ["SOURCE"] + "/", f"{crates}/"], check=True) if Path("/usr/bin/rsync").exists() else subprocess.run(f"rm -rf {crates}; cp -r {os.environ['SOURCE']} {crates}", shell=True, check=True)
    subprocess.run(f"rm -rf {crates}/gw-golden/corpus; ln -s {os.environ['SOURCE']}/gw-golden/corpus {crates}/gw-golden/corpus; ln -sfn /p/wt-rc5 {own}/wt-rc5; ln -sfn /p/wt-rc5 /target/faults/wt-rc5; find {crates} -name '*.rs' -exec touch {{}} +", shell=True, check=True)
    # The registry's crates don't have to be compiled again for each part.
    if not (own / "target").exists() and (ready := [p.parent / "target" for p in Path("/target/faults").glob("*/ready")]): subprocess.run(["cp", "-a", str(ready[0]), str(own / "target")], check=True)
    def run(suite, limit=280):
        crate, command = SUITES[suite]; began = time.time()
        try: r = subprocess.run(["sh", "-c", command], cwd=crates / crate, env=env, capture_output=True, text=True, timeout=limit)
        except subprocess.TimeoutExpired: return 1, f"no end in {limit} s", limit
        out = r.stdout + r.stderr; lines = out.splitlines(); hits = [l for l in lines if l.startswith("test ") and l.endswith("FAILED") or l.startswith("FAIL ")] or [l for l in lines if "Error" in l][-1:]
        if "could not compile" in out: return 2, "\n".join(l for l in lines if l.startswith("error"))[:300], 0
        return r.returncode, "; ".join(hits)[:200], round(time.time() - began)
    order = sorted(FAULTS, key=lambda n: list(SUITES).index(FAULTS[n][3])); size = -(-len(order) // 6)
    todo = names or (order if part == "all" else order[size * (int(part) - 1):size * int(part)])
    for suite in dict.fromkeys(FAULTS[n][3] for n in todo if n in FAULTS):
        code, what, took = run(suite, 1500); print("ok  " if code == 0 else "FAIL", f"unchanged code passes {suite}", f"{took} s", what, flush=True); code and bad.append("unchanged " + suite)
    (own / "ready").touch()
    for n in todo:
        if n == "none": continue
        file, old, new, suite = FAULTS[n]; path = crates / file; text = path.read_text()
        if text.count(old) != 1: print("FAIL", n, "doesn't fit the code any more", flush=True); bad.append(n); continue
        path.write_text(text.replace(old, new)); code, what, took = run(suite); path.write_text(text)
        good = code == 1 or code == 101; print("ok  " if good else "FAIL", n, "is noticed by" if good else "GOES UNNOTICED or doesn't build:", suite, f"{took} s", what, flush=True); good or bad.append(n)
    print(len(todo), "faults,", len(bad), "failed", *bad); sys.exit(bool(bad))
if __name__ == "__main__": main()
