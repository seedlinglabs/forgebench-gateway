# Notes for the coordinator from P26

1. **GET and DELETE.** `ProviderClient` can only POST, so reads and deletes can't go live yet. Needed: `Outbound.method`, or `Client::send_method`. The crate has its own trait, `StoredClient`. `PostOnly` adapts today's client and answers 502 to reads and deletes. It never sends them as POST. With `Outbound.method`, the trait and `PostOnly` can go.
2. **`gw-attempts` isn't used.** `Held` can't settle an operation together with a row in the same transaction, so this crate calls `SqliteBudget::reserve_operation` and `settle_operation` itself. It follows P13's order: slot, minutes, budget, minute commit. Nothing is needed from P13.
3. **Settlement fails after the provider answered.** The client gets 503, the hold and the row stay, and one log line names the attempt. This is P13's `Unsettled::Withhold`. The owner's ruling on that has to include stored responses. `DeliverAndRetry` can't work for them unchanged, because the handle only exists after settlement.
4. **P14:** replace the 503 placeholder with the calls in README.md. The path must be percent-decoded. `input_tokens` and `compact` are never IDs. Run `parse_body` instead of the ordinary parser on `/v1/responses`.
5. **P29:** `check` can call `StoredResponses::check(ledger, ledger_id, key)`.
6. **Proxies.** Python never uses a proxy for stored responses. The shared native client does if the environment names one. Decide whether that is wanted.
7. **Delete.** The local record goes first, as in Python. If the provider then fails or the gateway dies, the client's handle is gone, but the provider keeps its copy until it expires there, and nothing local names it any more.
