# Gateway benchmarks

Choose the measurement that matches your workload. All requests are
synthetic. A p90 of 4 ms means 90% of requests took 4 ms or less.

- [Local Chat with spending limits](#local-policy-comparison) compares
  authentication, authorization and shared budgets on the same inputs.
- [Valkey persistence](#valkey-persistence) shows how
  writing budget changes to disk affects full-response latency.
- [Local Chat with a shared token](#local-chat) includes a ten-minute run.
- [Streaming across hosts](#streaming-with-shared-budgets) measures time
  to first body with 338 kB conversations and 300 clients.

## Local policy comparison

With four spending limits and Valkey persistence off, short Chat at
**5,000 requests/s** measured **3.44–4.04 ms p90** and **5.97–9.04 ms p99**
across three 90-second runs. At **1,000 requests/s**, p90 was
**0.904–0.943 ms**. The long prompt at **500 requests/s** measured
**0.966–0.987 ms p90**.

At the same short Chat rate of **5,000 requests/s**, [syncing the budget
log on every write](#valkey-persistence) measured **8.72–9.91 ms p90**.

The local tests ran on 24 December 2026 with ForgeBench Gateway 1.0.0rc3.
The client timed each `POST /v1/chat/completions` from dispatch through
the **last response byte**, including both loopback connections and a
zero-delay mock. No time was subtracted. The tables below list individual runs except
where we group them by Valkey persistence setting.
Latency is in milliseconds. Sizes are mean JSON body bytes without headers.
HTTP 200/s includes the time to drain outstanding requests.

| Policy | Checks before the provider call |
| --- | --- |
| `token` | One shared bearer token and a configured model alias |
| `key` | A SQLite client key restricted to that model and the Chat operation |
| `budget` | The same SQLite grant plus daily and monthly Valkey limits for both client and team |

Every policy used one identity and one alias. The short prompt contained
a system instruction and a question with a changing index and timestamp.
The long prompt repeated a risk management scenario. The mock reported
72 or 13,082 input tokens, respectively, and 16 output tokens. Each request
had a 256-token output cap. This is a many-requests-per-key test. Different
key distributions, storage and durability settings can change the results.

### Short Chat at 1,000 and 5,000 requests/s

Short Chat ran in the order below. The driver issued 3,269,998 of
3,270,000 scheduled calls. Every issued call returned HTTP 200.
The two unissued calls were in the `token` and `key` runs.

These 60- and 90-second runs measure latency at a fixed rate. Each budget
run uses a fresh ledger. Valkey retains settled attempts. See how to
[size storage for the full month](budgets.md#size-and-close-a-valkey-month).

| Policy | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `budget` | 5,000 | 4999.89 | 90 s | 529.8 | 356.0 | 450,000 | 1.7410 | 3.6893 | 4.3922 | 5.9747 |
| `key` | 5,000 | 4999.99 | 90 s | 529.8 | 356.0 | 450,000 | 0.7083 | 1.6585 | 2.4744 | 6.5941 |
| `token` | 5,000 | 5000.00 | 90 s | 529.8 | 356.0 | 450,000 | 0.3938 | 0.5734 | 0.6670 | 1.2691 |
| `budget` | 1,000 | 999.99 | 60 s | 528.8 | 356.0 | 60,000 | 0.7484 | 0.9431 | 1.0984 | 1.3324 |
| `budget` | 1,000 | 1000.00 | 60 s | 528.8 | 356.0 | 60,000 | 0.7554 | 0.9042 | 1.0247 | 1.3222 |
| `token` | 5,000 | 4999.99 | 90 s | 529.8 | 356.0 | 449,999 | 0.3959 | 0.6211 | 0.8019 | 1.5289 |
| `key` | 5,000 | 4999.95 | 90 s | 529.8 | 356.0 | 449,999 | 0.7167 | 2.4482 | 3.8206 | 6.6003 |
| `budget` | 5,000 | 4999.94 | 90 s | 529.8 | 356.0 | 450,000 | 1.6188 | 3.4428 | 4.3951 | 7.2274 |
| `budget` | 5,000 | 4999.91 | 90 s | 529.8 | 356.0 | 450,000 | 1.8683 | 4.0433 | 4.9882 | 9.0433 |

### Long prompts at 500 requests/s

The same policy test used a 66 kB prompt at a lower rate. The control
used the same CPU placement and prompt settings as the budget runs.

| Policy | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `budget` | 500 | 500.00 | 60 s | 66307.6 | 362.0 | 30,000 | 0.8590 | 0.9869 | 1.2714 | 2.3865 |
| `token` | 500 | 500.01 | 60 s | 66307.6 | 362.0 | 30,000 | 0.7579 | 0.9067 | 1.1685 | 2.8921 |
| `token` | 500 | 500.01 | 60 s | 66307.6 | 362.0 | 30,000 | 0.7498 | 0.9127 | 1.1532 | 2.8828 |
| `budget` | 500 | 500.00 | 60 s | 66307.6 | 362.0 | 30,000 | 0.8890 | 0.9655 | 1.1071 | 2.4658 |

### What the budget test verifies

Before dispatch, the gateway reserved estimated input and the full
output cap. Settlement charged two units per input token and eight
per output token. The runner verified each of the four balances after
every budget run. Each increased by exactly 272 units per short call
or 26,292 per long call. All **1,530,000** budgeted calls succeeded
with no pending holds at the end of each run.

Valkey persistence was off for the runs above. SQLite stored client
permissions. The [single-host budget example](budgets.md) uses SQLite
for spending too, which these measurements do not cover.

### Valkey persistence

We repeated the short Chat test at **5,000 requests/s** with the same
SQLite permissions, four limits and 256-token output cap. Only Valkey's
append-only file (AOF) setting changed. The mock reported 72 input and
16 output tokens. The request and response bodies averaged 529.8 and
356 bytes.

Each row covers three separate 90-second runs. Latencies are the median
of each run's percentile, in milliseconds. The last column lists all three
p90 values in ascending order. All issued requests returned HTTP 200.

| AOF sync policy | Issued of 1,350,000 | p50 | p90 | p99 | Individual p90s |
| --- | ---: | ---: | ---: | ---: | --- |
| Off | 1,349,998 | 1.55 | 3.16 | 5.70 | 3.03, 3.16, 3.92 |
| Sync every second | 1,349,997 | 1.68 | 3.58 | 6.92 | 3.14, 3.58, 3.90 |
| Sync every write | 1,349,996 | 4.98 | 9.41 | 19.12 | 8.72, 9.41, 9.91 |

The first two p90 ranges overlap. Waiting for each write was slower in
all three rounds. Each run used a new Docker volume on the Linux VM's
disk and one Valkey instance without replicas. Disk performance matters.

All four balances reconciled after every run, with zero pending holds.
The six AOF runs also passed the balance check after a clean Valkey
restart. Startup and restart time are outside the measurement. This
check does not test a crash, power loss or failover.

To repeat the nine runs in order, use the current source checkout.
The RC3 ZIP predates the `--appendfsync` option. The gateway code was
identical to RC3. See [test environment](#test-environment) for CPU and
memory requirements.

```sh
for mode in off everysec always everysec always off always off everysec; do
  sh benchmarks/run --policy budget --rate 5000 --duration 90 --appendfsync "$mode"
done
```

## Local Chat

This workload uses a shared bearer token with no SQLite or Valkey.
It keeps the original load generator's prompt limits and mock usage
distribution. Only the long prompt sets an output cap (3,000 tokens).
Use the `token` rows in the [policy comparison](#local-policy-comparison)
to isolate the cost of checking permissions and budgets.

| Workload | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Short Chat | 1,000 | 999.99 | 60 s | 511.8 | 359.3 | 60,000 | 0.4331 | 0.4658 | 0.4828 | 0.6107 |
| Long prompt | 500 | 500.01 | 60 s | 66308.6 | 359.3 | 30,000 | 0.7643 | 0.9345 | 1.0395 | 2.0453 |
| Short Chat | 5,000 | 5000.01 | 120 s | 512.8 | 359.3 | 600,000 | 0.3929 | 0.5396 | 0.6044 | 0.8426 |
| Short Chat | 5,000 | 4999.99 | 600 s | 513.6 | 359.3 | 3,000,000 | 0.3944 | 0.5832 | 0.6939 | 1.1545 |

The ten-minute run issued 3,000,000 of 3,000,000 scheduled
requests. All returned HTTP 200. These tests measure the chosen rates.
They do not establish the maximum sustainable rate for a deployment.

## Reproduce the local runs

Use a source checkout or the extracted source ZIP. Give Docker with BuildKit
at least eight CPUs for the default four gateway workers. The build downloads
the pinned images, packages, load generator and mock. During measurement
the container runs with networking disabled, using only loopback. No provider
key is needed.

```sh
for mode in budget key token; do
  sh benchmarks/run --rate 5000 --duration 90 --policy "$mode"
done
sh benchmarks/run --rate 1000 --duration 60 --policy budget
sh benchmarks/run --rate 1000 --duration 60 --policy budget
for mode in token key budget budget; do
  sh benchmarks/run --rate 5000 --duration 90 --policy "$mode"
done
for mode in budget token token budget; do
  sh benchmarks/run --rate 500 --duration 60 --long-prompt --policy "$mode"
done
```

For the shared-token runs with the original prompt settings, omit
`--policy`.

```sh
sh benchmarks/run --rate 1000 --duration 60
sh benchmarks/run --rate 500 --duration 60 --long-prompt
sh benchmarks/run --rate 5000 --duration 120
sh benchmarks/run --rate 5000 --duration 600
```

The published runs reserve each call and use the default connection pool.
To measure the [optional settings](budgets.md#reduce-valkey-round-trips), add
`--valkey-budget-allowances` or `--valkey-pipeline` to a `--policy budget` run.

The [runner](../benchmarks/chat.py) validates a readiness reply before timing
and rejects an incorrect token. It reports the target, scheduled and issued
counts, successful requests/s, status codes, errors and full-response
percentiles. Require a zero exit status and `checks_passed: true`. A failed
request, an incorrect balance or less than 99% of the requested count or
rate fails the run. Each disposable budget run supports up to
500,000 scheduled calls and must finish within a single UTC day.

### Test environment

The benchmark enables the optional aiohttp transport and msgspec decoder
and adds uvloop and httptools. The `forgebench-gateway` command starts a
single process with HTTPX and standard-library JSON by default. These
numbers apply to the four-worker configuration.

- One ARM64 Linux VM on an Apple M4 Pro with eight vCPUs and 8 GiB
  assigned to the VM. The benchmark [launcher](../benchmarks/run) sets a
  5,200 MiB container limit shared by all processes, with swap disabled
  and a limit of 384 tasks.
- Four Uvicorn workers on CPUs 0–3, client on 6–7, mock on 4–5. The policy
  runs reserve CPU 5 for Valkey and use CPU 4 for the mock in every mode.
  Valkey 8.1.13 ran with 512 MiB and no eviction. Persistence was disabled
  except in the [six AOF runs](#valkey-persistence).
- CPython 3.12.14, Uvicorn 0.34.0, uvloop 0.24.0, httptools 0.9.0,
  aiohttp 3.14.5 and msgspec 0.23.0. One provider attempt, 75-second
  keep-alive and no access logging. Rate limits, concurrency caps, tool
  allowlists, PII scanning, trace redaction and telemetry export were off.
  These standalone runs exclude hosted audit writes and control-plane sync.
- [Maxim’s load generator and mock](https://github.com/maximhq/bifrost-benchmarking/tree/73e08b3d117807be10b6a825da53f9fe987ec3dc)
  with Go 1.25.14 and Vegeta 12.12.0. The [build](../benchmarks/Dockerfile)
  adds the bearer header and reports p90, p95 and body sizes. The upstream
  template name selects the Chat request format. The only gateway in these
  runs was ForgeBench Gateway.

## Streaming with shared budgets

These 1.0.0rc2 runs timed **the first nonempty response body**. The timer
starts as the gateway receives the request and stops at the first body it
sends. It includes reading the request, authorizing the client, reserving
spend, the provider round trip and scheduling. It excludes the trip to
the gateway before ingress, delivery to the client and the rest of the
stream. The local runner above measures a different workload.

The mock waited **400 ms** on both APIs. The final column subtracts only
that programmed delay. Network and mock processing time remain. Both
columns are in milliseconds.

| Run and mock placement | API | Requests/s | Measured calls | First body p90 | p90 minus 400 ms |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 · cross-zone | Messages | 34.50 | 20,008 | 414.973 | **14.973** |
| 1 · cross-zone | Chat | 14.79 | 8,577 | 413.408 | **13.408** |
| 2 · same-zone | Messages | 34.87 | 20,224 | 410.992 | **10.992** |
| 2 · same-zone | Chat | 14.79 | 8,576 | 409.876 | **9.876** |
| 3 · cross-zone | Messages | 34.38 | 19,940 | 414.956 | **14.956** |
| 3 · cross-zone | Chat | 14.97 | 8,680 | 413.411 | **13.411** |

All nodes were in one AWS region (Mumbai). Eight workers on two ARM nodes
used aiohttp and msgspec. The load generator stayed put. We moved the mock
to another host in the gateway's availability zone for run 2, then back
across zones for run 3. Host scheduling and load may also contribute to
the difference.

Valkey ran on a separate node with a 250 MiB memory limit and persistence
off. The run summaries omit the instance types and Valkey's availability
zone. No hosted audit writer or control-plane synchronization ran.

Each run used 300 clients on one team. Each client finished a stream,
waited a random one to five seconds and sent the next request. Combined
throughput was **49.28, 49.66 and 49.34 requests/s** in run order. These
are observed rates. The test did not seek maximum streaming capacity.

| Request data | Messages | Chat Completions |
| --- | --- | --- |
| Median JSON bytes sent to provider | 337,477 | 337,684 |
| History | 32 tool calls and results | 34 user and assistant exchanges |
| Tools declared | 18 | 18 |
| New text per call | ~24 KiB | ~24 KiB |
| Median mock-reported input tokens | 90,638 | 76,589 |
| Streamed output tokens | 150 | 150 |

Each conversation included code, Unicode punctuation and a changing request
ID. Messages included a system prompt with a cache directive. The mock
reported synthetic usage. No paid model ran.

### Shared budget checks

SQLite keys restricted access to two model aliases. Before dispatch, the
gateway reserved estimated input and requested output against four limits
in Valkey, daily and monthly for both client and team. The gateway settled
against reported usage, which could exceed the reservation. Endpoint
restrictions, rate and concurrency limits, per-tool allowlists, content
scanning and telemetry export were off. The 18 tools affected payload size.

All **92,399 calls** succeeded, including ramp and drain (30,703, 30,942
and 30,754). Each reached the mock once. Each run ended with all 602
balances reconciled and no pending holds.

<details>
<summary>Sampling windows and all first-body percentiles</summary>

Each run had a 30-second ramp and a ten-minute plateau. We grouped calls
by gateway arrival at seconds 45 through 625, sorted their timings, and
took the zero-based value at `floor(p × count)`. The final column extends
that window through second 635 for comparison with earlier runs. All
numbers below are milliseconds after subtracting 400 ms.

| Run and mock placement | API | p50 | p90 | p95 | p99 | 590-second p90 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 · cross-zone | Messages | 9.155 | 14.973 | 18.521 | 27.670 | 14.986 |
| 1 · cross-zone | Chat | 8.155 | 13.408 | 16.776 | 27.398 | 13.382 |
| 2 · same-zone | Messages | 8.127 | 10.992 | 12.409 | 19.410 | 10.991 |
| 2 · same-zone | Chat | 7.262 | 9.876 | 11.202 | 15.628 | 9.881 |
| 3 · cross-zone | Messages | 9.161 | 14.956 | 18.377 | 28.451 | 14.932 |
| 3 · cross-zone | Chat | 8.141 | 13.411 | 16.907 | 25.188 | 13.413 |

Earlier reports subtracted reference times of 403 ms for Messages and
402 ms for Chat. Those times included more than the configured wait and
made the residual appear 3 ms and 2 ms lower, respectively.

</details>
