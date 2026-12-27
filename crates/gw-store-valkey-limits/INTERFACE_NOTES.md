# Interface notes from P09

`src/types.rs` holds local copies of the section 8 types until `gw-types` compiles. Names and signatures match, with these points to settle.

1. **`py_dumps` in `gw-json` needs a tie rule.** Rust's shortest float text differs from Python's `repr` when two texts are equally near. `2**-25` gives `2.9802322387695313e-08` in Rust and `2.9802322387695312e-08` in Python. A fingerprint with such a number would not match, and a retried call would be sent twice. `write_number` in `src/pyjson.rs` has the fix and `tests/differential.py text` finds the difference. Any other crate that prints Python floats needs the same rule.
2. **No error for "this client has no limit".** Python answers 403. The stores return `StoreError::Missing`, which the pipeline must map to 403 for minutes and slots.
3. **`MinuteStore` has no direct charge.** Without a budget Python charges in one command. `ValkeyMinutes::admit` does that, and `rollback` undoes it for a call that was never sent. Both are inherent methods. `hold` then `commit` is also correct but costs a second round trip. Add both to the trait if P13 should use them.
4. **`release` after `commit` does nothing.** The charge then stays until the minute ends. Use `rollback`.
5. **`MinuteReceipt` carries its scopes.** The string is `r:HEX32`, then name, RPM and TPM of each scope, separated by newlines. Treat it as opaque and don't log it: it contains client and team names.
6. **`Claim` and `SlotTicket` have no drop guard.** P13 must keep them in something that ends them if the request future is dropped. A lost one stays held for good.
7. **The replay store takes the fingerprint as text.** P13 builds it with `gw-json`. An infinite number such as `1e999` is a 400 there.
8. **An empty client map denies everyone**, also when team limits exist. In Python `ClientMinutes` checks that before the store. Here the store does.
9. **`Scripts` is this crate's client trait.** P08's client should implement it: `run(&Script, keys, args) -> Result<Reply, ScriptError>`. `Script` carries its SHA-1.
