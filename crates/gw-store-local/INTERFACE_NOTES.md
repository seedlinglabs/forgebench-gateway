# Notes for the owners of gw-types and the callers

1. **`MinuteStore` has no way to charge at once.** Python passes `pending=False` when no budget
   has to agree. With only `hold` and `commit`, a shared store writes twice per request. Here
   `charge` is an inherent method of both stores. Proposal: add it to the trait.
2. **`StoreError::Missing` has two meanings.** From `hold` and `charge` it is the 403 for a client
   without a limit. From `commit` it is a lost hold, which is 503.
3. **`ClaimAnswer::Refused` also carries 400** `invalid_idempotency_key`. The comment in gw-types
   lists 409, 422 and 503. Python never uses 422.
4. **`commit` cleans up after itself**, as Python does. After an error the caller must not
   release, only settle the budget with `Unsent`.
5. **In-memory slots were written here and removed**, because P09 has them. An in-memory replay
   store was never written here.
6. **D6 needs the owner's yes.** If the answer is no, real file slots are small: `File::try_lock`
   in the standard library is expected to take the same `flock` as Python on Linux and macOS.
   That has not been tested.
7. Fingerprints reach `SqliteReplay` as finished text. The caller must build them with
   `py_dumps(.., CanonicalSorted)`. A test checks 5,000 floats against Python that way.
