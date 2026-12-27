# Notes on INTERFACES.md from P06

1. **`Config` has more fields than section 9 lists.** `alias_order`, `auth`, `discovery`, `valkey` and `notices`. The model lists and Anthropic paging return aliases in the order of `FORGEBENCH_GATEWAY_MODELS`, which a `BTreeMap` loses. Use `alias_order` there.
2. **`AccessPolicy::member_refusal`, `lacks_team` and `routing_tag`** are additions. Stored responses, batches and replay need them.
3. **`Caller.team` is not read here.** The policy looks the team up from the client ID, as Python does, so a stale field can't widen access. P14 may fill it from `access.membership`.
4. **Money and limits have ranges.** `Units` is `u128` and `Bounds` is `u64`. Python has no limit. Larger values stop startup.
5. **For P25:** two text prices count as equal if input and output match. `reserve_max_output` is left out of that comparison, as in Python. A derived `==` on `TextPrice` includes it.
6. **For P12:** `PoolConfig::groups` gives the disjoint groups. A group from a tagged pool can have one member.
7. **For P08 to P11 and P29:** open the stores after `load`, use the texts in `messages`, and treat a failure as a failed `check`.
8. **`rustix`** needs approval as a dependency (see README.md).
