# Notes on the interfaces

Things the recordings show that INTERFACES.md doesn't cover. For the owner of `gw-types`.

1. **`Call.units` needs fractions.** Python reserves audio by `Decimal` seconds, for example `0.1`. The type is `Option<(UnitKind, u64)>`. Cases store decimal text, and `gw_golden::Call.units` is a string. Either use decimal text or a fixed scale such as nanoseconds.
2. **`Call` has no document count.** Python keeps `n_documents` for rerank, because its price can depend on it. Cases keep it under `call.python`. It isn't compared.
3. **`Proof::Final` compares prompt and completion only.** `TokenUsage` also has cache and reasoning counters. Python keeps those in provider-specific shapes, so the recorder doesn't translate them. They are under `outcome.python`. No flat price depends on them.
4. **`bound.text` is a float in Python.** Every recorded value is whole, so cases store integers.
5. **The stream state after a failure depends on what was already sent.** See "What the replay found" in README.md.
