# Gateway benchmarks

Choose the test that matches your traffic. Both use synthetic requests
and mock providers. All results are from 24 December 2026. At p90, 90%
of requests finished the measured step in that time or less.

- [Local Chat](#local-chat) measures a **complete HTTP exchange** at a fixed request rate.
- [Streaming with shared budgets](#streaming-with-shared-budgets) measures **time to the first response body** with shared budgets and 300 clients.

## What the gateway checked

| Policy | Local Chat | Streaming with SQLite keys |
| --- | --- | --- |
| Authentication | One shared bearer token | Separate key for each of 300 clients |
| Model access | Resolve one configured alias | Check the requested alias against each key’s two allowed models |
| Endpoint restrictions | Off | Off |
| Shared budgets | Off | Reserve estimated input and requested output, then settle reported usage |
| Limit periods | None | Client daily, client monthly, team daily and team monthly |
| Rate and concurrency caps | Off | Off |
| Per-tool allowlists | Off | Off |
| PII scanning, trace redaction and telemetry export | Off | Off |

Declaring 18 tools adds request data. It does not exercise a tool-specific
access policy. The local and streaming tests differ in payload, network,
arrival rate and timing boundaries, so subtracting their p90s would give
a misleading estimate of the cost of budgeting.

## Local Chat

**5,000 requests/s for ten minutes on four vCPUs.** All 3,000,000 requests
succeeded. The ten-minute p90 was 4.65 ms. Both two-minute runs had lower
p90s. The cause of that difference is still under investigation.

Our client timed each `POST /v1/chat/completions` through
the last byte of the reply. This includes the mock provider and both
loopback connections. We subtracted nothing.

| Observed requests/s | Workload | Request | Reply | Duration per run | Runs | Full response p90 |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 5,000 | Short Chat | 514 B | 359 B | 10 min | 1 | 4.652 ms |
| 5,000 | Short Chat | 513 B | 359 B | 2 min | 2 | 0.635–0.661 ms |
| 5,000 | Long reply | 513 B | 10.5 kB | 2 min | 2 | 1.153–1.380 ms |
| 500 | Long prompt | 66.3 kB | 359 B | 1 min | 2 | 0.930–0.964 ms |
| 1,000 | Short Chat | 512 B | 359 B | 1 min | 4 | 0.476–0.494 ms |
| 1,000 | Endurance | 513 B | 359 B | 30 min | 1 | 0.529 ms |

Rates are rounded to the nearest request per second. Sizes are average
JSON body sizes before headers, rounded in decimal units. The ranges show
the lowest and highest p90 across runs. Every issued request returned HTTP 200.
The long prompt ran at a lower rate, so the difference cannot be attributed
to request size alone.

| Setup | Local Chat |
| --- | --- |
| Placement | Client, gateway and mock on one ARM64 Linux VM with 8 vCPUs and 8 GiB of configured memory |
| Gateway | 4 worker processes on 4 dedicated vCPUs with 3,300 MiB of RAM |
| Client and mock | 2 other vCPUs each, zero added delay, no external network |
| Enabled | One shared client token, alias lookup, routing to OpenAI Chat, one provider attempt |
| Disabled | Shared budgets and streaming |
| Short prompt | A system instruction and a short question with a changing index and timestamp, estimated at 72 tokens |
| Long prompt | A repeated risk management scenario, estimated at 13,082 tokens, with up to 3,000 output tokens requested |
| Long reply | The short prompt with the mock reply text repeated 182 times |

<details>
<summary>All local runs and percentiles</summary>

Times are in milliseconds. The load generator occasionally issued one or
two fewer requests than the target. HTTP 200 counts exclude setup probes.

| Workload | Target requests/s | Time | HTTP 200 | p50 | p90 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Short Chat | 1,000 | 60 s | 60,000 | 0.4410 | 0.4941 | 0.5537 | 0.6762 |
| Short Chat | 1,000 | 60 s | 60,000 | 0.4405 | 0.4857 | 0.5465 | 0.6356 |
| Short Chat | 1,000 | 60 s | 60,000 | 0.4352 | 0.4763 | 0.5313 | 0.5938 |
| Short Chat | 1,000 | 60 s | 60,000 | 0.4371 | 0.4867 | 0.5419 | 0.6264 |
| Endurance | 1,000 | 1800 s | 1,800,000 | 0.4274 | 0.5293 | 0.5989 | 0.8247 |
| Short Chat | 5,000 | 600 s | 3,000,000 | 0.5267 | 4.6521 | 13.1412 | 25.8565 |
| Short Chat | 5,000 | 120 s | 599,999 | 0.4396 | 0.6610 | 0.7693 | 1.1278 |
| Short Chat | 5,000 | 120 s | 599,999 | 0.4437 | 0.6349 | 0.7230 | 0.9749 |
| Long prompt | 500 | 60 s | 30,000 | 0.7845 | 0.9301 | 1.0525 | 1.7040 |
| Long prompt | 500 | 60 s | 30,000 | 0.8285 | 0.9639 | 1.0931 | 1.6795 |
| Long reply | 5,000 | 120 s | 600,000 | 0.6663 | 1.1526 | 1.4487 | 2.3519 |
| Long reply | 5,000 | 120 s | 599,998 | 0.6728 | 1.3795 | 1.9979 | 3.4887 |

</details>

<details>
<summary>Software and workload sources</summary>

The test loaded [the 1.0.0rc1 gateway source](https://github.com/seedlinglabs/forgebench-gateway/tree/9dd37da5a7f64cefd35d181150fbf0eb2cc51ccd/forgebench_gateway)
directly on CPython 3.11.18. For normal installations, use Python 3.12
or 3.13 as described in the [quickstart](../README.md#try-it-offline).
The server used Uvicorn 0.34.0 with uvloop 0.24.0, httptools 0.9.0,
aiohttp 3.14.5 and msgspec 0.23.0. Access logging was off and keep-alive
was 75 seconds.

We used [Maxim’s load generator and mock](https://github.com/maximhq/bifrost-benchmarking/tree/73e08b3d117807be10b6a825da53f9fe987ec3dc)
with Go 1.25.14 and Vegeta 12.12.0. The generator sent buffered Chat
requests to **ForgeBench Gateway**, which forwarded them to the mock.
The test fixture supplied a synthetic bearer token for requests without
an authorization header on the isolated loopback interface. The gateway
rejected an incorrect token with HTTP 401. The reporting code also printed
p90 and p95 from the same samples.

The long reply used an [earlier mock](https://github.com/maximhq/bifrost-benchmarking/blob/41ac4939cb6548c3c5457420f8c6ae8463392618/mocker/main.go)
with the large response option. All other runs used the short reply.

</details>

## Streaming with shared budgets

Eight workers on two ARM nodes served 300 clients in one AWS region
(Mumbai). The mock provider ran on another node, either in a different
availability zone or in the gateway's zone. The load generator stayed in
its original zone. The same 164 gateway runtime files and the same mock
image were used in both runs. Each call reserved spend against four
shared limits in Valkey.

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
