# Open requests against gw-types, collected for the integration step
- P11: add `charge` to `MinuteStore` (one write for calls without a budget). `StoreError::Missing`: 403 from `hold` or `charge`, 503 from `commit`.
- P09: `admit` and `rollback` on `MinuteStore`. `Claim` and `SlotTicket` must not be droppable silently.
- P08: `leave_pending` on `BudgetStore`. P09 shares the connection through `Script::eval`.
- P04: `Outbound` needs an HTTP method and an optional pinned address.
- P06: `Config` additions `alias_order`, `auth`, `discovery`, `valkey`, `notices`. `check` must also open the stores.
- P23: whether a call is metered at `prepare`; measured quantity on `Outcome` or a `measure()` step in P13; `BufferedReply` states whether the provider named the requested model (P25).
- JSON types move to gw-json; gw-types re-exports them.
