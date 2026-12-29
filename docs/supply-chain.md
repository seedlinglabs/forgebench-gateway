# What is in the binary

`release/supply.py` makes the lists again from `Cargo.lock`.

| Question | Answer |
| --- | --- |
| Crates | See `licences.txt` beside the binary. `sbom.cdx.json` has all of them in CycloneDX 1.5, with hashes, licences and the C code that crates bring along |
| Licences | All permissive: MIT, Apache-2.0, BSD, ISC, Zlib, Unicode-3.0, 0BSD, Unlicense, OpenSSL. The texts to ship are in `THIRD_PARTY_NOTICES.txt`, which is also in the image. Our own crates say `LicenseRef-Proprietary` |
| Known advisories | None in 1,695 advisories on 28 December 2026 (`cargo audit`, database `a2b2d223`) |
| Two versions of one crate | None in the binary |

**C code in the binary:** SQLite, AWS-LC (TLS) and mimalloc. Advisories for them reach `cargo audit` only if somebody files them for the crate, so watch their own announcements too.

**`unsafe` in our crates:** 26 of 28 forbid it. The other two deny it outside one file each. Both files look for quotes and backslashes with vector instructions, which halves the time for long prompts.

| File | What | Why it is sound |
| --- | --- | --- |
| `gw-json/src/masks.rs` | Four 16-byte loads and arithmetic on them, for NEON and SSE2 | Loads stay inside a `[u8; 64]`. Every arm64 and x86-64 CPU has the instructions |
| `gw-size/src/masks.rs` | The call of a NEON or SSE2 function, and a view of 64 bytes as four vectors | Same size, and every bit pattern is valid. No pointers |

Both are compared with a plain version in tests.
