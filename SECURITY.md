# Security

Please report a vulnerability in private, through "Report a vulnerability" on the repository's Security tab.
Don't open an issue for it. Say what an attacker needs, what they get, and how to repeat it. Use made-up keys.

Fixes go into the newest release only.

## What counts

- A client gets a model, operation, tool or record that its key doesn't allow.
- A client spends more than its budget, or spends another client's.
- A provider key, a client key or another client's text shows up in a reply, an error, a log or a metric.
- A request makes the process crash, hang or use memory without a limit.

## What the gateway trusts

The operator, the configuration, the state directory and whoever can write to the grant feed or to Valkey. It
doesn't trust clients, files they upload, or what a provider sends.

By default it listens on `127.0.0.1` without TLS. Put TLS in front of it, or use `--tls-cert`, before others can reach it.
