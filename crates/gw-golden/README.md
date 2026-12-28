# gw-golden

Golden cases recorded from the Python gateway, and the Rust library that replays them. A translator, or a whole gateway, passes when it does what Python did, except where `rulings.toml` says otherwise.

The case format is in [FORMAT.md](FORMAT.md).

## Use it in a test

```toml
[dev-dependencies]
gw-golden = { path = "../gw-golden" }
```

```rust
use gw_golden::{Case, Observed, Options, Reply, Rulings, load_all, replay};

let root = std::path::Path::new("../gw-golden");
let cases = load_all(&root.join("corpus"), "cohere/chat/*")?;
let rulings = Rulings::load(&root.join("rulings.toml"))?;
let mut subject = |case: &Case, replies: &[Reply]| -> Result<Observed, String> {
    // Handle case.request. Answer the nth send with replies[n], chunk by chunk.
    Ok(Observed { provider: Some(sent), response: Some(response), attempts: None })
};
let report = replay(&cases, &mut subject, &rulings, &Options::default());
assert!(report.passed(), "{}", report.text(3));
```

Fill in only what your package produces. A translator without admission leaves `attempts` as `None`. The report counts what was compared, so quote those counts too. `gw_golden::compare` checks a single observation without the splits.

`replay` runs each streaming case as recorded, whole, in single bytes and at 20 random splits. Every run must match the recording.

If your subject can't use the case's clock, set `Options::clock` to the range that `created` may fall in.

## What is compared

| Part | Rule |
| --- | --- |
| Provider body | Same JSON, same member order. Spacing and escapes may differ. `1` and `1.0` differ. Multipart bodies are compared part by part |
| Provider headers | Same set, except `user-agent`, `accept-encoding` and framing |
| Response | Same status and headers. Same JSON in any member order. Streams: the same events with the same names, comments ignored |
| Call, outcome, held, charged | Equal |

## Rulings

Each entry in `rulings.toml` names the cases it covers, the facts a recording must show (`when`), the values the native gateway must produce (`expect`), and the parts that follow from it (`ignore`). A subject that still behaves like Python fails a ruled case. A ruling that no case needs fails the tests of this crate.

## Record

Python needs the gateway's dependencies and `requirements-bedrock.txt`. The `fb-rust` image has all of them except botocore. The Docker volume `fb-golden-deps` holds botocore 1.44.23, so mount it and add it to the path:

```sh
docker --context colima-fb-pyfloor run --rm --init --cpus 2 --memory 3g --network none --tmpfs /tmp \
  -v ~/Library/Caches/ForgeBench/pyfloor:/p -v fb-golden-deps:/deps:ro -e PYTHONPATH=/p/src:/deps \
  -w /p/native/crates/gw-golden fb-rust bash
```

Then:

```sh
cd python
python3 record.py                 # write the corpus
python3 record.py --stage strict  # strict holds, in strict/. Only gw-server replays them
python3 record.py --check         # record again in memory and list what changed
python3 record.py --only 'cohere/*' --check --ignore-digest
python3 prove.py                  # change one byte of Python and show that it is caught
```

`cases.py` lists the cases in stages. Recording is repeatable: identifiers, the clock and random choices are fixed, and each case starts with an empty ledger. No socket is opened.

`hosted_inputs.json` holds requests and provider replies that the hosted product's tests use. `harvest.py` collected them as a pytest plugin while those tests ran offline from a read-only mount, and `merge_harvest.py` removed repeats. Only inputs were taken. `python/sources.txt` names every Python source that cases were recorded from.

## Command line

```sh
cargo run -- stats                              # cases by provider and operation
cargo run -- scan                               # text shaped like a real key, before each commit
cargo run -- digest ../../../src/forgebench_gateway
cargo run -- against-python /p/src 'azure/*'    # replay through Python itself, add :/deps for botocore
```

`against-python` runs the Python gateway from the case files alone. It shows that the files are complete, and that the comparison rules accept the original at every split.

## What the replay found

**Python's answer to a broken stream can depend on how the bytes arrive.** If an error shares its first chunk with good events, Python drops those events and answers 502. If it arrives later, Python sends 200 and the events first. 150 cases behave this way and are marked `split_sensitive: "response"`.

In 4 cases the charge varies too, because Python reads only a limited number of further chunks for the final usage after it rejects a stream. They are marked `"charge"`. INTERFACES.md section 6 keeps that limit, so a native gateway may vary there as well.

For marked cases, the replayer compares the affected parts only with the recorded chunks. Every other streaming case gives the same result at every split.

## What it can't show

- Timing, cancellation, client disconnects, connection reuse, crashes and shared stores. WAVES.md assigns those to other suites.
- Idempotent replay, caches, stored responses, files and batches. Each case is one request.
- What a real provider does. All replies are synthetic, and nobody has compared them with live traffic.
- The hosted tests were not all collected. Those that need a database, workers or Valkey were left out, and so were inputs above 48 KiB.

## Dependencies

`base64` for binary bodies, `sha2` for the source digest, `toml` and `serde` for the rulings. JSON and event streams have their own small readers, so that a mistake in `gw-json` or `gw-wire` can't hide itself here.
