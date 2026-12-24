# How fast is a small Chat request?

One gateway with four worker processes handled 5,000 requests per second in
two two-minute runs. The client received 90% of complete responses within
0.661 ms in each run. At 1,000 requests per second, the median of four p90
measurements was 0.486 ms.

The client, gateway and mock provider ran on the same machine. With a real
model, network distance and inference time can dominate what a user sees.
These measurements cover a small buffered request with a shared client
token. They exclude streaming, remote policy checks and shared budgets.

## Results

All latency columns are in milliseconds. Each row is a separate run on
24 December 2026. HTTP 200 counts exclude setup probes.

| Target requests/s | Run | Time | HTTP 200 | p50 | p90 | p95 | p99 |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1,000 | 1 | 60 s | 60,000 | 0.4410 | 0.4941 | 0.5537 | 0.6762 |
| 1,000 | 2 | 60 s | 60,000 | 0.4405 | 0.4857 | 0.5465 | 0.6356 |
| 1,000 | 3 | 60 s | 60,000 | 0.4352 | 0.4763 | 0.5313 | 0.5938 |
| 1,000 | 4 | 60 s | 60,000 | 0.4371 | 0.4867 | 0.5419 | 0.6264 |
| 5,000 | 1 | 120 s | 599,999 | 0.4396 | 0.6610 | 0.7693 | 1.1278 |
| 5,000 | 2 | 120 s | 599,999 | 0.4437 | 0.6349 | 0.7230 | 0.9749 |

All requests sent succeeded. In both 5,000/s runs the driver issued one
fewer request than the nominal 600,000. The measured rates rounded to
5,000/s. We did not test the maximum rate.

## What the timer includes

The load generator measures the time from starting the HTTP request to
reading the complete response. That includes both loopback connections,
gateway authentication, model selection, request processing, the mock
provider and the return path. No baseline was subtracted.

The default Chat prompt had an estimated 72 tokens. Requests averaged about
512 bytes and responses about 359 bytes. The mock generated a short reply
without an artificial delay. A streaming test needs a separate timer for
the first body chunk, plus measurements for completion and failures.

## Setup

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

## Repeat the measurement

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
./benchmark -provider bifrost -rate 5000 -duration 120 -output chat-5000.json
```

Keep a distinct output file for each repetition. Report the achieved
throughput, response codes, dropped requests and percentiles together.
