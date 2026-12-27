# gw-prov-media

Image generation and edits, speech, transcription and audio translation: from the client's body to the provider's request, and from its reply to the client's. No network code.

| Pair | Provider body | Python |
| --- | --- | --- |
| `openai` image generations | The client's JSON with one replaced member | `images.py` |
| `openai` image edits | New multipart form | `image_edits.py`, `image_upload.py` |
| `openai` speech | The client's JSON with one replaced member | `speech.py` |
| `elevenlabs` speech | New JSON around the client's text | `speech.py` |
| `openai`, `groq` transcriptions, `openai` translations | New multipart form around the client's file | `transcription.py`, `audio_translation.py`, `audio_upload.py` |
| `mistral` transcriptions | The same | `mistral_transcription.py` |
| `deepgram` transcriptions | The client's file alone | `deepgram.py` |

## Use

1. Read an upload with `upload::audio` or `upload::images`, and find its alias with `upload::alias`.
2. Fill a `Registry` with `register(&mut table, Settings { max_audio_seconds, metered })`.
3. Call `prepare`. Every refusal happens there, before anything is held or sent.

Set `metered: false` only if no budget, minute limit or hook exists. Python then neither measures nor limits audio, and this crate does the same.

## Limits

| What | Limit | Answer |
| --- | --- | --- |
| Audio upload | `VOICE_MAX_UPLOAD_BYTES`, 26,214,400 by default. One file, six fields | 413, 400 |
| Audio file | 25 MiB (not for Deepgram) | 413 |
| Audio length | `VOICE_MAX_AUDIO_SECONDS`, 600 by default | 413 |
| Image edit | 64 MiB, 17 files, 16 fields | 413, 400 |
| One image | Below 50 MiB. A mask or a DALL-E 2 image below 4 MiB | 413 |
| One text field | 1 MiB | 400 |
| Speech input | 40,000 characters | 400 |

The server must stop reading at these sizes. This crate sees only complete bodies.

## Tests

Run them with `./run.sh NAME COMMAND`.

- `cargo test --test python`: random calls through the real Python handlers and through this crate. `MEDIA_SEED` and `MEDIA_CASES` choose them.
- `cargo test --test golden`: the recorded cases of `gw-golden`.
- `cargo test --test fuzz`: mutated and hostile uploads and replies.
- `cargo run --release --example speed` and `python3 tests/speed.py`: time per call.

`src/unicode.rs` comes from `python3 tests/tables.py`.

## Dependencies

`bytes` for shared buffers and `memchr` for searches, besides the gateway's own crates.
