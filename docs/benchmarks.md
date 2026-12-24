# Gateway benchmarks

All measurements use synthetic requests and mock providers. At p90, 90% of
the measured requests reached the stated milestone within that time.
The local release measurements below were recorded on 24 December 2026.

- [Local Chat](#local-chat) times the **whole response** from the load generator.
- [Local policy comparison](#local-policy-comparison) keeps the payload and
  placement fixed to show what client permissions and budgets cost.
- [Streaming with shared budgets](#streaming-with-shared-budgets) times the
  **first response body** from the gateway on a distributed deployment.

## Local Chat

ForgeBench Gateway 1.0.0rc2 served **3,000,000 successful requests**
in a ten-minute run targeting 5,000 requests/s. These requests used one
shared bearer token and one model alias. Shared budgets were off.

The client timed each `POST /v1/chat/completions` from dispatch to the last
response byte, including two loopback connections and a zero-delay mock.
No time was subtracted. Each row is one run. Sizes are mean JSON body bytes,
excluding headers. Percentiles are in milliseconds.

| Workload | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Short Chat | 1,000 | 1000.01 | 60 s | 511.8 | 359.3 | 60,000 | 0.4104 | 0.5870 | 0.7136 | 0.9452 |
| Long prompt | 500 | 500.01 | 60 s | 66308.6 | 359.3 | 30,000 | 0.6226 | 0.9136 | 1.0783 | 1.9838 |
| Short Chat | 5,000 | 5000.00 | 120 s | 512.8 | 359.3 | 600,000 | 0.4078 | 0.6370 | 0.8021 | 1.5217 |
| Short Chat | 5,000 | 5000.00 | 600 s | 513.6 | 359.3 | 3,000,000 | 0.4075 | 0.6142 | 0.7553 | 1.3153 |

The short prompt contains a system instruction and a question with a changing
index and timestamp. The long prompt repeats a risk management scenario.
The generator estimates 72 and 13,082 input tokens respectively. Only the
long prompt specifies an output limit, 3,000 tokens. Both get a short reply.
The long prompt ran at a lower rate, so the two rows cannot isolate the
effect of request size.

At 5,000 requests/s, earlier 1.0.0rc1 tests on Python 3.11 measured
0.635–0.661 ms p90 over two minutes (two runs) and 4.652 ms over ten
minutes (one run). The cause of that slowdown is unknown. The runtime,
software versions and fixture changed, so these runs cannot establish
a speedup between releases.

## Local policy comparison

All budget measurements here use Valkey for spending. SQLite stores
the client key. The [single-host walkthrough](budgets.md) uses a SQLite
spending ledger, which these numbers do not cover.

Each mode ran twice for 30 seconds at each rate, first in the order shown,
then in reverse. Ranges show both runs' p90s. The driver issued
1,529,994 of 1,530,000 scheduled requests. All returned HTTP 200.

| Mode | Checks before dispatch | p90 at 1,000/s | p90 at 2,500/s | p90 at 5,000/s |
| --- | --- | ---: | ---: | ---: |
| `token` | One shared bearer token and a configured model alias | 0.5250–0.5901 ms | 0.6297–0.7252 ms | 0.6510–0.8323 ms |
| `key` | A client key in SQLite restricted to the model and Chat operation | 0.5699–0.5747 ms | 0.6762–0.8421 ms | 1.2728–2.2265 ms |
| `budget` | The same SQLite grant plus four shared spending limits in Valkey | 0.9129–0.9135 ms | 1.1485–1.3065 ms | 5.4386–12.1239 ms |

All three modes use one client, the same 529-byte short prompt on average,
a 256-token output cap and a 356-byte response. The mock reports 72 input
and 16 output tokens. The `budget` runs reserve estimated input and the full
output cap against client and team limits, each daily and monthly. Settlement
uses two units per input token and eight per output token. The runner checks
that each of the four balances increased by exactly 272 units per measured
call. Across 509,997 budgeted requests all four checks passed in
every run, with zero pending holds.

<details>
<summary>All matched runs in execution order, latency in milliseconds</summary>

| Workload | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `token` | 1,000 | 1000.00 | 30 s | 528.6 | 356.0 | 30,000 | 0.4110 | 0.5250 | 0.6032 | 0.7627 |
| `key` | 1,000 | 999.99 | 30 s | 528.6 | 356.0 | 30,000 | 0.4784 | 0.5747 | 0.6944 | 0.9344 |
| `budget` | 1,000 | 1000.00 | 30 s | 528.6 | 356.0 | 30,000 | 0.7420 | 0.9135 | 1.0609 | 1.2674 |
| `budget` | 1,000 | 999.98 | 30 s | 528.6 | 356.0 | 30,000 | 0.7330 | 0.9129 | 1.0980 | 1.1864 |
| `key` | 1,000 | 1000.01 | 30 s | 528.6 | 356.0 | 30,000 | 0.4727 | 0.5699 | 0.6576 | 0.9418 |
| `token` | 1,000 | 1000.02 | 30 s | 528.6 | 356.0 | 30,000 | 0.4343 | 0.5901 | 0.6489 | 0.7153 |
| `token` | 2,500 | 2500.00 | 30 s | 528.9 | 356.0 | 75,000 | 0.3942 | 0.7252 | 0.8460 | 1.1284 |
| `key` | 2,500 | 2500.00 | 30 s | 528.9 | 356.0 | 75,000 | 0.4971 | 0.8421 | 0.9076 | 1.1439 |
| `budget` | 2,500 | 2499.89 | 30 s | 528.9 | 356.0 | 74,999 | 0.8148 | 1.1485 | 1.3510 | 1.9379 |
| `budget` | 2,500 | 2499.95 | 30 s | 528.9 | 356.0 | 75,000 | 0.8231 | 1.3065 | 1.6121 | 4.6838 |
| `key` | 2,500 | 2499.97 | 30 s | 528.9 | 356.0 | 75,000 | 0.4894 | 0.6762 | 0.8694 | 1.0463 |
| `token` | 2,500 | 2500.00 | 30 s | 528.9 | 356.0 | 75,000 | 0.3935 | 0.6297 | 0.7428 | 0.8649 |
| `token` | 5,000 | 5000.00 | 30 s | 529.3 | 356.0 | 149,999 | 0.4087 | 0.6510 | 0.8131 | 1.6118 |
| `key` | 5,000 | 4999.96 | 30 s | 529.3 | 356.0 | 149,999 | 0.6511 | 1.2728 | 1.7030 | 3.9799 |
| `budget` | 5,000 | 4999.57 | 30 s | 529.3 | 356.0 | 150,000 | 2.3056 | 5.4386 | 6.9188 | 14.3275 |
| `budget` | 5,000 | 4998.65 | 30 s | 529.3 | 356.0 | 149,998 | 3.3716 | 12.1239 | 15.0040 | 23.3033 |
| `key` | 5,000 | 4999.75 | 30 s | 529.3 | 356.0 | 150,000 | 0.7476 | 2.2265 | 4.0776 | 8.6464 |
| `token` | 5,000 | 4999.99 | 30 s | 529.3 | 356.0 | 149,999 | 0.4100 | 0.8323 | 1.3899 | 3.4612 |

</details>

### Sustained load with four limits

The same short Chat workload ran for 90 seconds with SQLite permissions
and four Valkey limits. The driver issued 449,999 of 450,000
scheduled requests. All succeeded. Each balance increased by 122,399,728 units and no holds remained. The slower tail
matters when sizing a deployment.

| Mode | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 ms | p90 ms | p95 ms | p99 ms |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `budget` | 5,000 | 4999.67 | 90 s | 529.8 | 356.0 | 449,999 | 2.3944 | 6.2858 | 8.3178 | 17.1388 |

An earlier build in the same fixture measured 7.23 ms p90 and 55.35 ms p99
over 90 seconds. Performance varied between runs. In a separate diagnostic
fixture at the same rate, two 35-second runs with SQLite and shared
limits gave p90 values of 5.175 and 12.402 ms.
Replacing SQLite lookups with periodically refreshed grants gave 1.377 ms
in one run. The repeat returned 1,323 HTTP 503s out of 174,999 requests.
The failed run did not verify settlement. Treat 5,000 requests/s as a test
load. Size each deployment with its own key distribution, storage and
durability settings.

### Long prompts at 500 requests/s

With the same 256-token output cap, the long prompt averaged 66,308 bytes.
The mock reported 13,082 input and 16 output tokens. All 120,000 issued requests
succeeded. Both budget runs settled 26,292 units per call against each
of the four balances, with no pending holds.

| Mode | Target/s | HTTP 200/s | Time | In (B) | Out (B) | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `budget` | 500 | 500.00 | 60 s | 66307.6 | 362.0 | 30,000 | 0.8646 | 0.9874 | 1.2837 | 2.3595 |
| `token` | 500 | 500.01 | 60 s | 66307.6 | 362.0 | 30,000 | 0.7713 | 0.9210 | 1.1842 | 2.9939 |
| `token` | 500 | 500.01 | 60 s | 66307.6 | 362.0 | 30,000 | 0.7764 | 0.9101 | 1.2050 | 2.8154 |
| `budget` | 500 | 500.02 | 60 s | 66307.6 | 362.0 | 30,000 | 0.8869 | 0.9591 | 1.1516 | 2.5293 |

## Reproduce the local runs

Use a source checkout or the extracted source ZIP. Give Docker with BuildKit
at least eight CPUs for the default four gateway workers. The build downloads
the pinned images, packages, load generator and mock. During measurement
the container runs with networking disabled, using only loopback. No provider
key is needed.

```sh
sh benchmarks/run --rate 1000 --duration 60
sh benchmarks/run --rate 500 --duration 60 --long-prompt
sh benchmarks/run --rate 5000 --duration 120
sh benchmarks/run --rate 5000 --duration 600

for rate in 1000 2500 5000; do
  for mode in token key budget budget key token; do
    sh benchmarks/run --rate "$rate" --duration 30 --policy "$mode"
  done
done

for mode in budget token token budget; do
  sh benchmarks/run --rate 500 --duration 60 --long-prompt --policy "$mode"
done

sh benchmarks/run --rate 5000 --duration 90 --policy budget
```

Use `--policy token` as the control for the other policy modes. Omitting
`--policy` uses one shared token, the original prompt limits and mock usage
distribution. This skips client grants, SQLite lookups and Valkey.
Shared-budget runs are limited to 500,000 scheduled calls per process and
must finish within a single UTC day.

The [runner](../benchmarks/chat.py) validates a readiness reply before timing
and rejects an incorrect token. Its JSON reports the target, scheduled and
issued counts, successful requests/s including drain time, status codes,
errors and full-response percentiles. It exits unsuccessfully for any failed
request or less than 99% of the requested count or rate. A single successful
run does not establish a sustainable maximum.

### Test environment

The benchmark enables the optional aiohttp transport and msgspec decoder
and adds uvloop and httptools. The `forgebench-gateway` command starts a
single process with HTTPX and standard-library JSON by default. These
numbers apply to the four-worker configuration.

- One ARM64 Linux VM with eight vCPUs and 8 GiB configured. The benchmark
  [launcher](../benchmarks/run) sets a 5,200 MiB container limit shared
  by all processes, with swap disabled and a limit of 384 tasks.
- Four Uvicorn workers on CPUs 0–3, client on 6–7, mock on 4–5. The policy
  runs reserve CPU 5 for Valkey and use CPU 4 for the mock in every mode.
  Valkey 8.1.13 ran with 512 MiB, no eviction and persistence off for the
  disposable fixture. This excludes durability costs.
- CPython 3.12.14, Uvicorn 0.34.0, uvloop 0.24.0, httptools 0.9.0,
  aiohttp 3.14.5 and msgspec 0.23.0. One provider attempt, 75-second
  keep-alive and no access logging. Rate limits, concurrency caps, tool
  allowlists, PII scanning, trace redaction and telemetry export were off.
- [Maxim’s load generator and mock](https://github.com/maximhq/bifrost-benchmarking/tree/73e08b3d117807be10b6a825da53f9fe987ec3dc)
  with Go 1.25.14 and Vegeta 12.12.0. The [build](../benchmarks/Dockerfile)
  adds the bearer header and reports p90, p95 and body sizes. The upstream
  template name selects the Chat request format. The only gateway in these
  runs was ForgeBench Gateway.

## Streaming with shared budgets

This earlier test used the same 164-file runtime in both placements. It predates
the client registry and HTTP changes in 1.0.0rc2. The local runner above
does not reproduce this distributed streaming workload.

Eight workers on two ARM nodes served 300 clients in one AWS region
(Mumbai). The mock provider ran on another node, either in a different
availability zone or in the gateway's zone. The load generator stayed in
its original zone. Moving the mock changed its host as well as its zone.
The provider image stayed the same. The difference includes any variation in
provider scheduling and load. Each call reserved spend against four
shared limits in Valkey. Each SQLite key allowed two model aliases without
an endpoint restriction. Rate limits, concurrency caps and per-tool
allowlists were off. The 18 tool definitions contribute to request size.
These runs did not measure PII scanning or trace redaction.

The timer starts when the gateway receives the request and stops when it
emits the first response body. The last column subtracts only the fixed
mock delay. It includes reading the body, budget checks, network time,
mock processing and scheduling. It excludes time before the request reaches
the gateway and the rest of the stream.

| Mock placement | API | Requests/s | Measured requests | First body p90 | Fixed mock delay | p90 excluding delay |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Cross-zone | Messages | 34.55 | 20,383 | 415.681 ms | 403 ms | 12.681 ms |
| Cross-zone | Chat Completions | 14.75 | 8,703 | 414.171 ms | 402 ms | 12.171 ms |
| Same zone | Messages | 34.47 | 20,336 | 411.512 ms | 403 ms | 8.512 ms |
| Same zone | Chat Completions | 15.04 | 8,874 | 410.600 ms | 402 ms | 8.600 ms |

The load generator simulated 300 clients on one team. Each completed a
stream, waited a random one to five seconds, then sent another request.
The rate above is the throughput that traffic produced. We did not test
the maximum streaming rate.

| Request data | Messages | Chat Completions |
| --- | --- | --- |
| Median body size | 337,477 bytes | 337,684 bytes |
| History | 32 tool calls and results | 34 user and assistant exchanges |
| Tools declared | 18 | 18 |
| New text per call | ~24 KiB | ~24 KiB |
| Output streamed | 150 tokens | 150 tokens |

The conversations included code, Unicode punctuation and a changing request
ID. Messages also included a system prompt with a cache directive. Each
request reached the mock once.

### Shared budget checks

Every request reserved the estimated input and requested output against
daily and monthly limits for both the client and team. The gateway settled
against the usage returned by the mock. The mock reported more input tokens
for Messages than the initial estimate. Reservations can understate final cost.

All 30,719 cross-zone calls and 30,857 same-zone calls succeeded,
including ramp and drain. In each run, all 602 balances reconciled with
zero pending holds. The table includes the requests that arrived in the
590-second measurement window. The combined rates were 49.3 requests/s
across zones and 49.5 requests/s within a zone.

<details>
<summary>All streaming percentiles and the key refresh experiment</summary>

We also repeated the cross-zone test with a publisher refreshing short-lived
key grants in the background. All three runs used fixed budget settings
and disabled telemetry export. Each had a 30-second ramp and a ten-minute
plateau. We counted requests arriving from second 45 to second 635 of
each job.

All percentiles below are milliseconds **after subtracting the fixed
mock delay**. Each row is one run and API.

| Keys and placement | API | Measured requests | p50 | p90 | p95 | p99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| SQLite, cross-zone | Messages | 20,383 | 6.408 | 12.681 | 16.140 | 27.194 |
| SQLite, cross-zone | Chat | 8,703 | 6.451 | 12.171 | 15.998 | 25.190 |
| SQLite, same zone | Messages | 20,336 | 5.496 | 8.512 | 10.133 | 16.555 |
| SQLite, same zone | Chat | 8,874 | 5.600 | 8.600 | 10.110 | 16.720 |
| Refreshed grants, cross-zone | Messages | 20,396 | 6.287 | 12.144 | 15.550 | 25.092 |
| Refreshed grants, cross-zone | Chat | 8,720 | 6.308 | 11.734 | 15.020 | 23.453 |

With refreshed grants, all 30,760 calls succeeded, including ramp and drain.
All 602 balances reconciled with zero outstanding holds. Each configuration
ran once, so the small differences do not establish a performance advantage.

</details>
