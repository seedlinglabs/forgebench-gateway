# After the grant feed: rules in, records out

A design, not built. It covers limits, budgets, aliases, prices and provider credentials on the way in, and usage and audit records on the way out. Facts about the hosted side come from `../../../controlplane/MAP.md` (sections named below).

**The standalone gateway stays as it is.** Its rules come from its policy file, and its ledger is its own. Everything here sits behind the switch of the grant feed.

## 1. Rules in

### Format

`PUT /v2/rules` and `PATCH /v2/rules` on the same listener, with the mechanism of today: a state to name, rising revisions, a lease, all or nothing. One revision covers everything, because a grant for an alias that doesn't exist yet would be a gap between two feeds.

| Part | Fields |
| --- | --- |
| `grants` | As today, plus the names of a workspace, limits and a budget |
| `workspaces` | On or off, both generations read before the database (MAP 6.1), simple operations |
| `aliases` | Public name, provider, model, address, fixed fields, value for `user`, names of a credential and a price |
| `prices` | Upper price per token, only for the hold |
| `limits` | Requests and tokens per minute, calls at once |
| `budgets` | Counter name, limit, period |
| `credentials` | Name, version, secret |

Parts refer to each other by name. A message with a name that leads nowhere is refused whole. A change lists added, changed and removed entries per part.

### In the gateway

- **One `Rules` value behind the pointer that grants use today.** A request takes what it needs once, after its upload, and keeps it to its end. So a request never sees an old price with a new alias. `gw-policy-config::Config` splits into `Process`, fixed at start, and `Rules`, which the policy file fills once in standalone mode. That split is most of the work.
- **Limits keep their counts.** Counters are keyed by name, not by revision. A new limit applies to the current minute's count. A removed one is forgotten after a minute.
- **Budgets stay where the money is.** Rules bring the limit, never a balance. In hosted mode the hold is one script on the control plane's Valkey counters, and Python settles (MAP 7). The gateway's own ledger is off there: two ledgers could each spend the full amount. A script that finds another generation holds nothing, and the call goes to Python (MAP 5.2).
- **A price change never touches an open hold.** The hold stores its units.
- **Credentials need more care than grants.** Whoever reads this process can spend with them.
  - Accept them only over the Unix socket or TLS, never over plain loopback.
  - Memory only: never in `status`, a log, an error or a core dump (`PR_SET_DUMPABLE` off).
  - The masking list of `gw-http-client` and the `reserved` set of `auth.rs` follow each change. Today both are fixed at start.
  - Rotation: new calls use the new version. The old secret stays masked until its last call has ended.

### Order of work

1. Split `Config`, with no change in behaviour. Golden and conformance suites prove it.
2. Aliases and prices. 3. Limits. 4. Credentials. 5. Hosted budgets, only after decisions 1 and 2 of MAP 9.3.

## 2. Records out

### What is written

Two records per call, with a call ID that this gateway makes (MAP 6.2):

- **Start**, before the provider can get a byte: who, what, rule revision, estimate, hold.
- **End**: state, raw usage, provider status and request ID, times, bytes, whether the client left. It repeats the start's fields, so that one of the two is enough to bill. Reply text only if usage is missing and the workspace allows it.
- **Refusals** are a third kind and carry no money.

### The queue

A directory with mode 0700 and one writer thread. Files of 64 MiB, only appended, named by their first sequence number.

```text
record = length u32 | CRC-32C u32 | sequence u64 | kind u8 | body (JSON)
```

| Promise | How |
| --- | --- |
| **Never lost** | A call goes to the provider only after its start is on disk. The writer joins all waiting records into one `fdatasync`, so the cost is one sync per group and not per call. The end is synced before the last bytes of the reply |
| **Safe after a crash** | On start, read to the first bad checksum of the *last* file and cut there. A bad record anywhere else stops the start, because it is damage and not a torn write. Starts without an end are sent as "unknown", never as free |
| **Safe if sent twice** | Delivery is at least once. The receiver keeps `(gateway, sequence)` and takes a call ID once. MAP 6.2 found no unique rule on `metering_events.audit_id`: add one before this is switched on |
| **In order** | One batch at a time per gateway. The receiver answers with the highest sequence that is committed. Only then are whole files deleted |
| **Bounded** | A fixed budget, 2 GiB by default, reserved with `fallocate`, so that another program can't take the space |
| **Full** | At 80% log and show it in `status`. At 95% refuse new calls with 503, because a call without a record is a call that nobody pays. The last 5% belongs to the ends of running calls, reserved at their start |
| **Disk error** | A failed sync is final for that file: the kernel may have dropped the pages. Open a new file, write again what was not confirmed, and refuse new calls until that works |

**Sending.** The gateway connects to the control plane, with its own secret, and posts batches of up to 1 MiB, compressed. Failure means waiting with growing pauses up to 30 seconds. Nothing on the request path waits for it. A record that the receiver refuses moves to `refused/` and is reported, so it can't block the others.

**Age matters.** The hold in Valkey ends after 1 hour, and hosted billing drops reports after 24 hours (MAP 6.2). `status` shows the age of the oldest record that was not delivered. The control plane should alert after 5 minutes and stop giving leases after 30. The 24-hour rule must go before this is switched on.

**What this does not cover.** A host that loses its disk loses the records that were not sent. Today's audit row is in Postgres before the send, which is stronger. With a gateway whose disk is ephemeral, the choices are a network volume, a second copy in Valkey before the send, or accepting the loss. That is the owner's decision (MAP 9.3).

### Tests that must exist first

- Kill at every write and sync, with torn pages. Every call that reached the fake provider is billed exactly once.
- The same batch twice, half committed, reversed, with lost answers. A disk that fills at each record.
- Each part of the rules changes under load. No request mixes two revisions, and no secret appears in any output.
- The added time at 2,000 calls a second on a real cloud disk. Above 2 ms for 90% of calls, look at the choice again.

## 3. Open questions

1. Is a local synced queue durable enough, or must a second host have the start before the send?
2. Who enforces the daily cap: a hold in Valkey for both sides, or no fast path for those workspaces?
3. May plain provider credentials live in this process?
4. At 95% full: refuse, as proposed, or serve without billing?
