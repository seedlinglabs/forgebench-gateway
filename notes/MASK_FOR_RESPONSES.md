# Shared `mask` in gw-prov-responses

Applied. gw-prov-responses may be edited now, so these are the changes, not a to-do list.

- `src/mask.rs`: `mask(text, secrets)` calls `gw_types::mask`. The private copy (`Find`, `is_word`, `substitute`, `key`, `bearer`) is gone. `mask_value` and `Encrypted` are unchanged.
- `src/request.rs`: `Translator::secrets` and `Translator::withhold` call the inherent functions of the same names.
- `tests/disguises.rs`: provider errors with the key in many disguises, for OpenAI, Azure and customer servers.
- The order of the secrets no longer matters for masking. `stream.rs` still takes the first one as the key.
- Open: `mask_value` keeps member names as they are, so a key used as a name in a failed reply stays visible.
