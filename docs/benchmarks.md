# Benchmarks

Measured by ForgeBench on 29 December 2026, with a stand-in for the provider.

**Setup.** One gateway at a time on an AWS c8g.xlarge (Graviton4, 4 cores), with 1 or 3 CPUs and 4 GiB. Driver, stand-in
and stores ran on other machines. Same job for all: check one key, enforce one monthly budget, count tokens, forward over
HTTPS, stream. Each gateway had the settings that its own documentation recommends. The build was a release candidate of 0.1.0.

**Reading the numbers.** Delay is the time from when a request was due until its first content arrived, minus the
time that the stand-in waits on purpose. The row without a gateway shows what remains without any. Most values are the
median of 2 or 3 rounds, so ignore small differences.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/benchmarks-dark.svg">
  <img alt="ForgeBench Gateway against Bifrost 2.9.2. The same numbers are in the tables below." src="assets/benchmarks-light.svg">
</picture>

## 3 CPUs, 50 requests/s

| Request | | p50 | p90 | CPU per request | Memory |
| --- | --- | --- | --- | --- | --- |
| Chat, 4 kB | no gateway | 0.87 ms | 2.89 ms | | |
| | this gateway | 1.34 | 2.20 | 1.5 ms | 38 MiB |
| | Bifrost 2.9.2 | 1.71 | 2.54 | 3.5 | 201 |
| Messages, 66 kB, 18 tools | no gateway | 0.99 | 3.03 | | |
| | this gateway | 1.63 | 2.50 | 1.6 | 64 |
| | Bifrost | 3.34 | 4.23 | 5.5 | 458 |
| | Bifrost, passthrough | 3.94 | 4.78 | 4.5 | 473 |
| Messages, 1 MB | no gateway | 3.44 | 4.34 | | |
| | this gateway | 4.47 | 5.81 | 3.2 | 76 |
| | Bifrost | 14.96 | 17.71 | 19.1 | 519 |
| | Bifrost, passthrough | 13.55 | 14.45 | 14.1 | 487 |

The 1 MB rows had 10 requests/s. CPU leaves out the store: at most 0.3 ms for each request for our Valkey.

## Highest load

The most requests per second with 90% of them within 50 ms of added delay. One search each, every published rate held for 12 seconds.

| Request | CPUs | This gateway | Bifrost | Bifrost, passthrough |
| --- | --- | --- | --- | --- |
| Chat, 4 kB | 3 | 2,367 or more | 1,031 | |
| Messages, 66 kB | 3 | 2,078 or more | 511 | 737 |
| Messages, 1 MB | 3 | 300 or more | 171 | 242 |
| Chat, 4 kB | 1 | 815 | 380 | |
| Messages, 66 kB | 1 | 813 | 185 | 269 |

"Or more": the run without a gateway stopped at the same rate, so driver or stand-in were the limit.

## Steady load

Each rate held for 32 seconds, on 30 December 2026: the same machine, Chat with 4 kB, streamed in 40 events over about
0.6 s. No request failed, and each was charged once.

| CPUs | Client keys | Held | First content p50 | p99 |
| --- | --- | --- | --- | --- |
| 3 | 1 | 2,050/s | 2.2 ms | 17 ms |
| 3 | 1 | 2,392/s | 26 | 55 |
| 3 | 50 in 10 teams | 2,285/s | 11 | 40 |
| 1 | 1 | 774/s | 1.6 | 2.9 |

At the next higher rate all connections to the provider were in use: 500 for each thread. More threads allow more, see
[limits](limits.md).

## LiteLLM 1.115.1

With 1 CPU, one worker and 4 GiB, as its guide advises, LiteLLM held 16 of these streams per second. At our base
load of 25 requests/s it was overloaded, so its delay there says nothing. For short replies that aren't streamed it kept up:
20.3 ms at p50, against 2.0 ms here and 2.2 ms with Bifrost. It is made to run as many copies, and this test ran one.
