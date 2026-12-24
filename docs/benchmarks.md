# Gateway benchmarks

Request size, response size and the work the gateway does all affect
latency. We tested synthetic Chat and Messages traffic against mock
providers. The results below use two different clocks.

| Workload | JSON sent | Reply | Load | p90 |
| --- | ---: | --- | --- | ---: |
| Short Chat | ~513 B | ~359 B | 5,000 requests/s | 0.635–0.661 ms to complete |
| Long Chat prompt | ~66 kB | ~359 B | 500 requests/s | 0.930–0.964 ms to complete |
| Long Chat reply | ~513 B | ~10.5 kB | 5,000 requests/s | 1.153–1.380 ms to complete |
| Agent conversation | ~338 kB | 150 streamed tokens | 300 active clients | 12.17–12.68 ms to first body, adjusted |

The first three rows use a local provider with zero added delay. The agent
test uses a provider in another availability zone and includes four shared
spending limits. Its p90 subtracts only the provider’s fixed wait. The range
in that row covers the two APIs with local keys. The other ranges span
two runs of each workload. All sizes are JSON body bytes before HTTP headers,
using decimal kB.

## Streaming agent conversations

The load generator simulated 300 developers on one team. Each client sent
a long conversation, waited for the stream to finish, then paused for a
random one to five seconds. About 70% of calls used `/v1/messages` and 30%
used `/v1/chat/completions`. Together they averaged about 49 requests/s
during the measured window. This scenario measures latency under a fixed
number of active clients. It does not measure maximum throughput.

| Input to the mock | Messages | Chat Completions |
| --- | --- | --- |
| Median request body | 337,477 bytes | 337,684 bytes |
| Conversation | 32 tool calls and results | 34 user and assistant exchanges |
| Tools declared | 18 | 18 |
| New text on each call | ~24 KiB | ~24 KiB |
| Output requested and returned | 150 tokens | 150 tokens |
| Fixed delay to first body | 403 ms | 402 ms |

The synthetic conversations included code, Unicode punctuation and a
changing request ID. The Messages body included a system prompt with a
cache directive. Each request reached the mock once. The model names
selected the API format. No live model or customer data was used.

Eight single-process workers on two ARM nodes shared one Valkey primary.
Each call reserved estimated input plus the requested output limit against
the client’s daily and monthly budgets and the team’s daily and monthly
budgets. The gateway settled against the mock’s final usage. The mock
reported more input tokens for Messages than the estimator predicted.
An estimate can understate the final cost.

We ran the same gateway twice. The first run checked local SQLite keys.
In the second, a test publisher refreshed short-lived key grants in the
background. The budget settings were fixed in both runs. Telemetry export
was off. Each run used a 30-second ramp and a ten-minute plateau with a
five-second allowance for startup. We measured calls that arrived from
second 45 up to, but excluding, second 635 of the job.

| Key source | API | Measured calls | Raw p90 | Adjusted p50 | Adjusted p90 | Adjusted p95 | Adjusted p99 |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| SQLite | Messages | 20,383 | 415.681 | 6.408 | 12.681 | 16.140 | 27.194 |
| SQLite | Chat | 8,703 | 414.171 | 6.451 | 12.171 | 15.998 | 25.190 |
| Refreshed grants | Messages | 20,396 | 415.144 | 6.287 | 12.144 | 15.550 | 25.092 |
| Refreshed grants | Chat | 8,720 | 413.734 | 6.308 | 11.734 | 15.020 | 23.453 |

All times are in milliseconds. The timer starts when the ASGI application
receives a request and stops when it emits the first response body. For
example, the SQLite Messages p90 is 415.681 ms. Subtracting the 403 ms
mock delay leaves 12.681 ms. Body upload, gateway work, network transit,
scheduling and mock processing remain in that number. It excludes the trip
from the client to the application and the rest of the stream.

Including ramp and drain, 30,719 local-key calls and 30,760 calls with
refreshed grants succeeded. All 602 daily and monthly balances reconciled
in each run, with zero pending holds. Each key source was tested once in
this pair. The difference is too small to conclude either is faster.

## Buffered Chat on one machine

One gateway with four worker processes handled 5,000 requests per second in
two two-minute short Chat runs. At 1,000 requests per second, the median of
four one-minute p90 measurements was 0.486 ms. In a separate 30-minute
run at 1,000 requests per second, all 1.8 million requests returned HTTP
200 and p90 was 0.529 ms. The client measured the entire exchange. We
used one shared client token. Shared budgets and streaming were off.

### Short requests

All latency columns are in milliseconds. Each row is a separate run on
24 December 2026. HTTP 200 counts exclude setup probes.

| Target requests/s | Run | Time | HTTP 200 | p50 | p90 | p95 | p99 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 1 | 60 s | 60,000 | 0.4410 | 0.4941 | 0.5537 | 0.6762 |
| 1,000 | 2 | 60 s | 60,000 | 0.4405 | 0.4857 | 0.5465 | 0.6356 |
| 1,000 | 3 | 60 s | 60,000 | 0.4352 | 0.4763 | 0.5313 | 0.5938 |
| 1,000 | 4 | 60 s | 60,000 | 0.4371 | 0.4867 | 0.5419 | 0.6264 |
| 1,000 | Endurance | 1,800 s | 1,800,000 | 0.4274 | 0.5293 | 0.5989 | 0.8247 |
| 5,000 | 1 | 120 s | 599,999 | 0.4396 | 0.6610 | 0.7693 | 1.1278 |
| 5,000 | 2 | 120 s | 599,999 | 0.4437 | 0.6349 | 0.7230 | 0.9749 |

Every issued request returned HTTP 200. The driver issued one fewer than
600,000 requests in each 5,000/s run. The achieved rates rounded to 5,000/s.

### Larger requests and responses

| Changed input | Target requests/s | Run | Time | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Long prompt | 500 | 1 | 60 s | 30,000 | 0.7845 | 0.9301 | 1.0525 | 1.7040 |
| Long prompt | 500 | 2 | 60 s | 30,000 | 0.8285 | 0.9639 | 1.0931 | 1.6795 |
| Long reply | 5,000 | 1 | 120 s | 600,000 | 0.6663 | 1.1526 | 1.4487 | 2.3519 |
| Long reply | 5,000 | 2 | 120 s | 599,998 | 0.6728 | 1.3795 | 1.9979 | 3.4887 |

The short request contains a system instruction, a short question, an index
and a timestamp. The driver estimated 72 input tokens. The long prompt uses
the driver’s repeated risk management scenario, estimated at 13,082 tokens.
It requests up to 3,000 output tokens. The mock still returns the short reply.

For the long reply we kept the short prompt and used an
[earlier version of the mock](https://github.com/maximhq/bifrost-benchmarking/blob/41ac4939cb6548c3c5457420f8c6ae8463392618/mocker/main.go)
that repeats the reply text 182 times. The response averaged 10,495 bytes.
All issued requests succeeded. Each workload changes one body size. The
long prompt ran at a lower rate, so its latency difference cannot be
attributed to bytes alone.

### What the buffered timer includes

The load generator measures the time from starting the HTTP request to
reading the complete response. That includes both loopback connections,
gateway authentication, model selection, request processing, the mock
provider and the return path. No baseline was subtracted.

### Local setup

- **Gateway** — [source used for this run](https://github.com/seedlinglabs/forgebench-gateway/tree/9dd37da5a7f64cefd35d181150fbf0eb2cc51ccd/forgebench_gateway)
  from 1.0.0rc1. The benchmark loaded the source directly on CPython 3.11.18.
  Install the package with Python 3.12 or 3.13 as described in the
  [quickstart](../README.md#try-it-offline).
- **Machine** — one ARM64 Linux VM with eight virtual CPUs and 8 GiB of
  configured memory. Four CPUs and 3,300 MiB were assigned to the gateway.
  The generator and provider each had two separate CPUs. The three containers
  shared an isolated loopback interface.
- **Server** — Uvicorn 0.34.0, four workers, uvloop 0.24.0, httptools 0.9.0,
  access log off, 75-second keep-alive, aiohttp 3.14.5 and msgspec 0.23.0.
  One provider attempt. The alias `gpt-4o-mini` routed to OpenAI Chat.
- **Workload** — [Maxim's benchmark and mock provider](https://github.com/maximhq/bifrost-benchmarking/tree/73e08b3d117807be10b6a825da53f9fe987ec3dc)
  using Go 1.25.14 and Vegeta 12.12.0. The `bifrost` driver profile selects
  the request format and destination. The service under test was ForgeBench
  Gateway on port 8080. The mock provider listened on 8000.

### Repeat the buffered measurements

Use an isolated machine with no real credentials or outbound connectivity.
Build the generator and mock from the linked revision. Keep the default
small Chat request. Start the mock with `-port 8000` and zero added delay.
For these runs, a loopback-only test fixture pointed the OpenAI endpoint
at `http://127.0.0.1:8000/v1` and supplied a synthetic bearer header for
the generator's unauthenticated requests. The gateway checked the token.
An explicitly wrong token returned 401. Keep this fixture isolated from
any exposed service.

The generator prints p50 and p99 by default. To obtain p90 and p95 from
the same samples, add this statement next to the **Requests** line in
[the reporting block](https://github.com/maximhq/bifrost-benchmarking/blob/73e08b3d117807be10b6a825da53f9fe987ec3dc/benchmark.go#L500)
and rebuild. It runs after collection.

```go
fmt.Printf("p90 %v, p95 %v\n", metrics.Latencies.P90, metrics.Latencies.P95)
```

After validating a Chat response, run one load generator at a time.

```sh
export BIFROST_PORT=8080
./benchmark -provider bifrost -rate 1000 -duration 60 -output chat-1000.json
./benchmark -provider bifrost -rate 1000 -duration 1800 -timeout 2100 -output endurance.json
./benchmark -provider bifrost -rate 5000 -duration 120 -output chat-5000.json
./benchmark -provider bifrost -rate 500 -duration 60 -big-payload -output long-prompt.json
```

For the long reply, build the earlier mock linked above, start it with
`-port 8000 -big-payload`, and use the short-request command at 5,000/s.
The flag on the generator changes the request. The flag on that version
of the mock changes the reply.

Keep a distinct output file for each repetition. Report the achieved
throughput, response codes, dropped requests and percentiles together.
