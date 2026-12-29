# gw-golden

About 19,500 recorded cases: a client's request, what the provider received and answered, what the client got back,
and what happened to the money. They were recorded from the Python gateway with made-up keys, prompts and replies.
A translator, or the whole gateway, passes when it does the same. [FORMAT.md](FORMAT.md) describes a file.

`exceptions.toml` lists where this gateway differs on purpose, with the reason. A case it covers fails if the gateway
still behaves like the recording, and an entry that no case needs fails the tests of this crate.

## What is compared

| Part | Rule |
| --- | --- |
| Request to the provider | Same JSON with the same order of members. Spacing and escapes may differ, `1` and `1.0` don't count as equal. Same headers, except `user-agent`, `accept-encoding` and framing. Multipart part by part |
| Response | Same status and headers. Same JSON in any order. Streams: the same events with the same names |
| Call, outcome, held, charged | Equal. A test that has no money leaves them out |

`replay` runs each stream as recorded, in one piece, in single bytes and at 20 random cuts. A few broken streams are
marked `split_sensitive`, because Python's own answer depends on the cuts. There the affected parts are compared
only as recorded.

## Record

Recording needs the Python gateway and its `bedrock` requirements. It opens no socket. Identifiers, the clock and
random choices are fixed, so it gives the same files each time.

```sh
cd python
export PYTHONPATH=/path/to/python-gateway
python3 record.py                                  # write the corpus
python3 record.py --stage strict                   # strict holds, in strict/. Only gw-server replays them
python3 record.py --check                          # record in memory and list what changed
python3 record.py --only 'cohere/*' --check --ignore-digest
python3 prove.py                                   # change one byte of Python and see it caught
```

```sh
cargo run -p gw-golden -- stats                              # cases by provider and route
cargo run -p gw-golden -- scan                               # look for text shaped like a real key
cargo run -p gw-golden -- against-python "$PYTHONPATH" 'azure/*'  # replay through Python itself
```

## What it can't show

Timing, cancelled requests, reused connections, crashes, and anything that takes two requests: other tests cover
those. And no reply here came from a real provider.
