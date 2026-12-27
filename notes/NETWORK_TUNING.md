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
