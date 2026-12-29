# Limits and defaults

| What | Default | Change it with |
| --- | --- | --- |
| Address | `127.0.0.1:8000` | `--host`, `--port` or `--listen` |
| Threads | One for each CPU that the process may use | `--threads` or `--workers` |
| Open connections | 3/4 of the file descriptors (`ulimit -Hn`). More wait | `ulimit` or `LimitNOFILE` |
| Request head | 64 KiB, 256 lines | Fixed |
| Request body | 64 MiB | `--max-body-bytes` |
| Memory for all request bodies together | A quarter of the memory of the machine or container, but at least two of the longest bodies | `--max-body-memory` |
| Of that, for one client | A quarter of it, but at least one of the longest bodies | `--max-client-body-memory` |
| Time for a head | 30 s | Fixed |
| Time for a body | 30 s between two pieces. In all 30 s, plus 1 s for each 16 KiB | Fixed |
| Time for a client to take part of its reply | 300 s | Fixed |
| Idle client connection | 75 s | `--keep-alive` |
| Waiting connections in the kernel | 4096 | `--backlog` |
| Provider timeout | 300 s | `FORGEBENCH_GATEWAY_REQUEST_TIMEOUT_S`, or `timeout` for each deployment |
| A provider that begins no stream | The provider timeout | `FORGEBENCH_GATEWAY_STREAM_START_TIMEOUT_S` |
| A connection whose other side is gone without a word | 50 s: asked after 20 s of silence, then every 10 s | Fixed |
| Time to connect to a provider | 5 s | Fixed |
| Connections to one provider | 500 for each thread | `--threads` |
| Buffered provider reply | 256 MiB | Fixed for now |
| JSON nesting | 512 levels | Fixed |
| Managed batches | Input file 4 MiB, 1000 lines. 2 requests at once for each client, 16 for all | `BATCH_FILE_MAX_BYTES` and `BATCH_MAX_LINES`, downwards only |
| Audio upload | 25 MiB, 600 s | `VOICE_MAX_UPLOAD_BYTES`, `VOICE_MAX_AUDIO_SECONDS` |
| Stop | 20 s for requests, 5 s to settle, 4 s to end | `--graceful-timeout`, `--settle-timeout` |

**Memory.** By default two bodies of 64 MiB must fit beside everything else, so give a container at least 512 MiB. For less, lower `--max-body-bytes`.
