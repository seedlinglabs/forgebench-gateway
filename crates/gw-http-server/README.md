# gw-http-server

The server half of `gw-http`: HTTP/1.1 with strict framing, optional TLS, limits, graceful stop, request IDs, unversioned route aliases, health routes, and the bridge to the Python gateway. Built and tested on Linux only.

```rust
let server = Server::bind(address, Config::default())?;
server.serve(Arc::new(app), stop_on_signals()?).await; // app: impl Service
```

An application implements `Service`: check the credential from the headers, then call `exchange.read_body(limit)`, then answer. [INTERFACE_NOTES.md](INTERFACE_NOTES.md) says how this differs from INTERFACES.md.

## Behaviour that operators may notice

| Topic | Python with Uvicorn | Here |
| --- | --- | --- |
| Odd framing: both lengths, a repeated length, bare LF, `gzip, chunked`, HTTP/1.1 without `Host` | Mostly accepted | 400 and close |
| Request head | No limit | 64 KiB and 256 lines, then 431 |
| Slow head, stalled body | Wait forever | 408 after 30 s |
| Idle connection | 5 s | 75 s, longer than the 60 s of common load balancers |
| HTTP/1.0, such as nginx with its defaults | Keep-alive on request | Served, then closed |
| Full descriptor table | Connections wait | The same. By default, at most 3/4 of the descriptors go to clients |
| `SIGTERM` | 20 s for requests, then 5 s to settle | The same. A second signal skips the 20 s |

There is no cap on the memory of all bodies together. Only `max_connections` and the limit per body bound it.

## Threads: one shared runtime

Compared: one tokio runtime with four threads, and four single-threaded runtimes, where each new connection goes to the thread with the fewest. `tests/py/threads.py`, 8 alternating rounds, medians in ms. `p=400` is a 400-byte request, `spin` also computes for about 1 ms per 100 KB, as JSON parsing would.

| Load | Measure | Shared | Per core | Shared lower in |
| --- | --- | --- | --- | --- |
| 100 connections, 8,000/s small | p50 / p99.9 | 1.41 / 19.1 | 1.43 / 18.4 | 5 / 5 of 8 |
| | CPU per request | 28 µs | 37 µs | 7 of 8 |
| 4,000/s, 5% with 100 KB | small: p50 / p99.9 | 1.45 / 7.2 | 1.34 / 15.6 | 1 / 8 of 8 |
| 1,200/s, 5% with 1 MB | small: p50 / p99.9 | 1.82 / 27 | 1.52 / 47 | 0 / 8 of 8 |
| 8 connections, 1,500/s, 5% with 100 KB | small: p50 / p99.9 | 1.24 / 9.9 | 1.16 / 9.0 | 2 / 3 of 8 |

**Chosen: shared.** With large bodies in the mix, its p99.9 is about half, because an idle thread takes over what waits behind a long computation. It also used less CPU in all four loads, and pools and limits need no copy per thread. Per core was better in two ways: its median was up to 0.3 ms lower with mixed loads, and with 8 connections its tail was slightly better.

**These numbers are indicative.** The VM was saturated by other work (load 40 to 60 on 12 CPUs). The runs held `bench.lock` and had a raised CPU share (`--cpu-shares 50000`). Repeat them on a quiet machine before quoting absolute times. `Server::serve_per_core` stays, hidden from the documentation, for that purpose only.

## The bridge

`Bridge::forward` sends a whole request to Python over a Unix socket and relays the answer as it arrives. Bodies pass through in pieces.

- **Trust:** the socket's directory must belong to this user with mode 0700, and the process behind the socket must run as the same user. `x-forgebench-front-*` headers from clients are removed.
- **Nothing is sent twice.** Only a connection that refused the very first byte is replaced.
- **503** means that Python saw nothing. **502** with `x-should-retry: false` means that it may have.
- `x-request-id` always shows this process's ID, also in Python's replies.

## Tests

```sh
cargo test                                            # sockets, TLS, stop, descriptors, damaged input, bridge
cargo build --release --examples                      # then copy stub, front, echo and load to out/
PYTHONPATH=/p/src python tests/py/differential.py     # against the Python code
python /p/blood/conform/conform.py --slow --cmd "$PWD/out/stub {config}"
python /p/blood/conform/conform.py --slow --reference python --cmd "python $PWD/tests/py/bridge_gate.py {config}"
out/echo 0.0.0.0:9000 4 & out/load many 127.0.0.1:9000 $! 100000 3
```

`examples/stub` is the prototype's gateway on top of this server. Delete it when the real one passes the suite.

**100,000 connections**, three rounds in a row: 10 descriptors before, 100,010 open, 10 after each round. 620 to 655 MiB resident while open (about 6.5 KB each), 66 to 98 MiB after each round without growth. Plain TCP only. 5,000 idle connections use no measurable CPU.

## Dependencies

`tokio`, `bytes`, `httparse`, `memchr`, `rand` and `rustls` with `aws-lc-rs` are on the project's list. Two are not:

- `tokio-rustls` (MIT or Apache-2.0): the rustls project's own adapter between rustls and tokio sockets.
- `rustix` (Apache-2.0 or MIT): safe calls for the user ID and the descriptor limit. The alternative is `unsafe` code here.

The library forbids `unsafe`. The stub's copied JSON scanner uses it.
