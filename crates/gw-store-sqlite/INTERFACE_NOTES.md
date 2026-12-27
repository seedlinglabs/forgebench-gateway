# Notes on the shared interfaces

1. **`Cap.scope`.** `gw-types` says "exact stored scope name". SQLite's stored name includes the date, so it can't be fixed in a `Cap`. This crate takes the names Valkey uses, `client:ID` and `team:ID`, and builds the stored name itself. Any other prefix gives `Unavailable`.
2. **`StoreError` can't say "retry this settlement".** `BudgetStore::settle` maps `Busy` and `Unknown` to `Unavailable`. Through the trait, P13 should treat `Unavailable` from `settle` as retryable: keep the hold, send the provider's answer to the client, and repeat the same settlement in the background with a limit. Never turn it into a 5xx after the provider replied. `SqliteBudget::try_settle` gives the exact reason. A cap that changed within a period also reads as `Unavailable` through the trait, and only `try_settle` marks it as final. A `StoreError::Busy` in `gw-types` would remove the difference.
3. **`Hold` has no date.** Settlement finds the admission date in `budget_groups`. No change is needed.
4. **`balances`** returns `daily` and `monthly` as the period, in the order of the caps.
5. **`Caller.team`** is always `None` here. The policy adds the team.
6. **Expiry.** `lookup` returns expired grants with `expires_at`, as Python does. The caller must refuse them. `lookup_active` leaves them out.
7. **Operations.** `reserve_operation`, `settle_operation` and `lookup_active` are methods of the concrete types, not of the traits. P26 to P28 need them. P27 can also use `reconcile::attempt_states`, `settle_states` and `check_ledger` inside its own transactions.
8. **`gw-cli`** gets typed results from `reconcile`. The JSON, exit codes, key generation and output files belong to P29.
9. **`rustix`** should join the allowed dependencies. See README.md.
10. **A crash during a key change.** If a process dies while it commits to the key file, a rollback journal can stay behind. Read-only connections can't roll it back, so every lookup gives `Unavailable` until something opens the file for writing. Python does the same. Restarting the gateway or running any `keys` command clears it.
