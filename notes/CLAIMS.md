# What we may claim, and what we may not (28 December)

**Correction.** All Bifrost Chat numbers from 26 and 27 December used its `/v1` route. Its documented OpenAI route, `/openai/v1`, uses 10 to 30% less CPU on large prompts. Don't publish the earlier Chat comparison, including "up to 60% less delay" and "up to 70% less CPU". The Messages numbers used the converting route; Bifrost also has a passthrough route that uses 30 to 45% less CPU.

Rules for a published comparison:
- Bifrost on `/openai/v1` for Chat; Messages on both its converting and passthrough routes.
- ARM and x86-64. Bifrost's JSON library has a JIT on x86-64 only.
- Our CPU includes Valkey. State that Valkey is on another host.
- State what each product does: Bifrost converts between providers on its normal routes; ours reserves budgets before sending.
- Budget wording: "Bifrost enforces budgets on recorded spend, so simultaneous requests can overshoot; later ones are blocked. ForgeBench reserves first." Add that ours can refuse a request that would have fitted.
- Don't claim a win on short prompts with Python.
- HTTPS to the provider isn't covered yet.
