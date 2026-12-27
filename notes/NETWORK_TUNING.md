# Network finding, 28 December (emulated links, small samples)

Linux shrinks a TCP connection's sending window after a short idle time (`net.ipv4.tcp_slow_start_after_idle=1`, the default). A pooled provider connection is usually idle between requests, so each large prompt starts slowly again. Median ms from the client's first byte to the provider receiving the last:

| Client link / provider link | 66 kB | 338 kB | 1 MB |
| --- | --- | --- | --- |
| 1 Gbit 0.5 ms / 1 Gbit 20 ms, default | 53 | 97 | 141 |
| the same with the setting at 0 | 12 | 18 | 28 |
| 100 Mbit 20 ms / 1 Gbit 20 ms, default | 104 | 194 | 299 |
| the same with the setting at 0 (both sides) | 28 | 53 | 114 |

- It is a host or network namespace setting. In Kubernetes it needs an allowed unsafe sysctl or a node setting. It is not something the gateway can set for itself without privileges.
- To verify on a real network before recommending it: real provider edges, loss, and shared egress. A larger burst after idle can lose packets on a congested link.
- Early forwarding (../blood/early) is not worth shipping by default. Opt-in only, HTTP/1.1 provider under the operator's control, bodies near 1 MB.

# Data path experiments, 28 December (noisy VM, ranking more reliable than size)

- **Packing** connections onto as few workers as the load needs cut CPU by about 6% (short), 25% (66 kB) and 16% (1 MB), because fewer threads wake up. The combined build made 1 MB latency worse (p90 3.8 to 4.7 ms), so measure the tail before adopting. It is the opposite of spreading load evenly, which the Python launcher needs because its workers are slower.
- **A bitmap for header names** halves request head parsing. Carries over to Rust.
- **Peek, then splice** helps only large replies that need no rewriting.
- **io_uring** is not worth it: slower at normal load, blocked by default container rules.
- Pinning, busy polling and spinning cost far more CPU than they return.
- Avoiding the budget round trip (allowances) remains the largest saving for short requests: about 33% of CPU.
