# gw-http-client

Sends requests to providers over HTTP/1.1. Replaces `providers/transport.py`, `aiohttp_transport.py`, `errors.py` and the transport half of `budget_evidence.py`. Implements `gw_types::ProviderClient`.

## Was it sent?

`AttemptCx::mark_sent` runs once, just before the first write of request bytes. Nothing ever takes it back.

| Failure | `Sent` | `Proof` |
| --- | --- | --- |
| Bad URL, header or key, pool wait, name lookup, TCP, proxy `CONNECT`, TLS, deadline before writing | `No` | `Unsent` |
| Anything later, a failed first write included | `Maybe` | `Unknown` |
| An earlier send in the same `AttemptCx`, then any failure | `Maybe` | `Unknown` |

A proxy sees the provider's name in `CONNECT` and nothing else, so its refusal is `No`. For plain `http` through a proxy, the first byte to the proxy is `Maybe`. If the caller drops the future, `cx.sent()` holds the answer.

Only connecting is tried again (`max_connects`, 1 to 3). A request is written once, also on a kept connection that dies.

## Time limits

| Limit | Covers |
| --- | --- |
| 5 seconds | The wait for a pool place, and again name lookup to TLS |
| `cx.deadline` | Everything up to the first body chunk. Without `stream_idle`, the whole body |
| `cx.stream_idle` | Each later wait for the provider. The client's own slowness doesn't count |

`stream_idle: None` means a buffered call. For a stream without an idle setting, pass the target's timeout, as Python does.

## TLS

- System authorities, or `SSL_CERT_FILE`, or `SSL_CERT_DIR`. `Trust::add_pem` adds more.
- TLS 1.2 and 1.3 with `rustls`. No option, variable or method turns verification off.
- A body that ends with the connection needs the TLS close message. Without it, the reply is an error.

## Tests

```sh
cargo test                                  # unit, behaviour, TLS, and a cut at every byte (about a minute)
cargo build --example probe
PYTHONPATH=/p/src python tests/differential.py /target/debug/examples/probe 100000
conformance/run.sh tls --only 6,9           # the prototype gateway with this client, provider behind TLS
```

`CONFORM_SPEC_HEADERS=1` leaves out `user-agent` and `accept-encoding`, which SPEC.md doesn't allow and the ruling in PORT_MAP.md asks for.

## Differences from Python

| Case | Python | Here |
| --- | --- | --- |
| No system or configured CA | Uses the `certifi` list | Refuses to start |
| Connection-delimited TLS body without a TLS close | Accepted | Error, hold pending (conformance 7.2d) |
| Compressed 2xx cut inside the compressed data, or with data after it | Accepted | Error |
| Unknown or repeated `content-encoding` on a 2xx | Unknown: raw bytes. Repeated: decoded | Error |
| Proxy refuses `CONNECT` | Counts as sent | Not sent |
| IPv6 range in `NO_PROXY` | Every request fails | Refuses to start |
| Self-signed server certificate marked as a CA, in the CA file | Accepted | Refused |
| Error body with NaN, a lone surrogate or over 512 levels | Message extracted | Masked raw text |
| Text of protocol errors | From `h11` and the operating system | Fixed texts, same class name in front |
| One key per connection | Connections are shared between keys | Never shared |

## Dependencies

| Crate | Reason |
| --- | --- |
| `tokio`, `bytes`, `httparse` | On the approved list |
| `rustls` with `aws-lc-rs`, `rustls-native-certs` | TLS and system authorities |
| `tokio-rustls` | The rustls project's own adapter for tokio. Not on the list: writing it here would be riskier |
| `socket2` | Already used by tokio. Asks the kernel whether an idle connection is still silent, and sets `TCP_QUICKACK` |
| `flate2` | gzip and deflate, pure Rust backend |
| `base64` | Proxy credentials |
| `rcgen` (tests) | Certificates |
