# Interface notes from P27 and P28

1. **`Outbound.method`.** The provider client only sends POST. Files and batches need GET and DELETE. `Http` in `src/http.rs` is `ProviderClient::send` with a method. When `Outbound` has one, implement `Http` in two lines or remove it. **Until then the routes can't reach a provider.**
2. **`ReadBody`** is `Exchange::read_body` with a status as its error, so that this crate doesn't depend on the server. P14 maps `TooLarge` to 413, `Malformed` to 400 and `Timeout` to 408.
3. **What P14 does before `serve`:** authenticate, check the grant for `Action::operation()`, and take the client's concurrency slot. Send a full slot as `Reply::error(&Error::Refused(429, seconds))`: Python uses this crate's error format there. A wrong method is `Action::read(..) == Some(None)`.
4. **`Settings::allowed`:** `AccessPolicy::member_refusal` for the endpoint is `None`, the alias has no tool rules, and the model is granted.
5. **`Settings::teams`** is the policy's membership, also when teams have no grants. It is part of each owner's name, so leaving it out hides every object that Python stored.
6. **`Caller` must hold the key's own grants**, not those of its team. They are compared with the registry before each send.
7. **`gw-attempts` is not used.** Its `Held` settles one send. A batch holds money for up to a day, so it uses `SqliteBudget::reserve_operation` and settles inside its own transaction. Only `MinuteStore` is shared.
8. **`gw-policy-config`:** `BatchRoute` lacks the target. P14 joins it with the alias's `Target`. The storage key goes into the reserved client keys.
9. **P29:** `reconcile::run(&batches, command, stdin)` returns the JSON to print. Python's exit codes and texts belong to the CLI. `check` can call `BatchStore::open`, which also tests the key.
10. **P26** has its own copy of Fernet and the header rules. One shared crate would do.
