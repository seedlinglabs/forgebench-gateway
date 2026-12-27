# Notes from P29

1. **`gw-policy-config` refuses `valkey_pipeline`.** Python rc5 accepts this boolean when a Valkey namespace is set. A production policy that uses it does not load. D4 makes pipelining the only mode, so the field should be checked and ignored.
2. **`gw-policy-config` keeps its field list private.** `ledger slots` reads a policy without the provider keys and has its own copy in `src/slots.rs`. A public `read_policy_fields` would remove it.
3. **`Host::serve` and `Host::demo`** are how the server binary joins. `demo::Application` is one method: path, `authorization` header and body in, status and chunks out.
4. **P26 and P27:** `check` needs a function that opens each store and tests its key without starting anything. Call it in `check::open_local`, where the note is printed now.
5. **P28:** `ledger batches` belongs beside the other tools in `ledger::run`.
6. **`ValkeySlots::new` needs caps** that `pending` and `try_release` never use. This crate passes an empty map.
