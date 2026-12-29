# Interface notes from P08

1. **`Hold` doesn't say whether a call is buffered.** Python uses allowances only for buffered text and embeddings. `ValkeyBudgets::buffered()` returns a second view for those. P13 must reserve and settle with the same view, and use the exact one for streams, speech and everything else.
2. **`BudgetStore` can't say "usage unknown".** With allowances, such a request needs a hold of its own. `ValkeyBudgets::leave_pending` does that at once. If P13 calls nothing, the hold appears when the allowance closes, at most about six seconds later. No money is freed either way. Suggested trait method: `leave_pending(&self, hold)`, with a default that does nothing.
3. **`note_request` doesn't include `leave_pending`.** A running stream may have its ID noted early. Call `leave_pending` too once nobody will settle the hold: from then on it counts as spent when a client asks whether to wait. The 100 ms limit for a stream's early note belongs to P13, as in `checkpoint_stream`.
4. **`Cap` has no `Hash`.** The store hashes its fields itself. Deriving `Hash` would remove that code.
5. **`StoreError` has no "invalid caps".** `ValkeyBudgets::prepare` reports them. Call it at startup for every client. Later they become `Unavailable`, and nothing is sent.
6. **P09 can share this connection.** Its `Scripts` trait needs a small adapter: `Script::new(source).eval(&client, keys, args)`. `Lost` maps to `ScriptError::Lost` and `Reply::Error` to `Refused`. Neither crate depends on the other, so the adapter belongs where both meet.
7. **TLS host names are checked.** Python with redis-py 5.2 accepts any name with a trusted certificate. This needs an owner ruling, a line in the upgrade notes, and `check` should try the connection.
8. **`Endpoint::from_env` and `validate_namespace`** overlap with P06. P06 may call them.
9. **Logs go through a callback** (`Options::log`), because the plan names no logging crate. The messages carry the attempt IDs and amounts that an operator needs after a crash.
