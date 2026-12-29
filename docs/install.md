# Install the native gateway

One program, `forgebench-gateway`. No Python, no packages. It reads the same environment variables and `policy.json` as the Python gateway.

## As a program

You need Linux on arm64 or x86-64 with glibc 2.31 or newer: Debian 11, Ubuntu 20.04, RHEL 9, Amazon Linux 2023 or later. Alpine has no glibc. Use the container image there.

1. Check the file: `sha256sum -c SHA256SUMS --ignore-missing`.
2. Copy it: `install -m 0755 forgebench-gateway-linux-arm64 /usr/local/bin/forgebench-gateway`.
3. Make sure the system has CA certificates (package `ca-certificates`). Without any, the gateway doesn't start.
4. Set the variables. The smallest setup is
   ```sh
   export FORGEBENCH_GATEWAY_MODELS='{"chat":"openai/gpt-4o-mini"}'
   export FORGEBENCH_GATEWAY_TOKEN="$(head -c 32 /dev/urandom | base64 | tr '+/' '-_' | tr -d '=')"
   export OPENAI_API_KEY=...
   ```
5. Check, then serve:
   ```sh
   forgebench-gateway check
   forgebench-gateway serve --host 0.0.0.0 --port 8000
   ```

Without options it listens on `127.0.0.1:8000` and uses one thread for each CPU.

For client keys and budgets, make the files with the program itself. The JSON is the same as with the Python tools.

```sh
forgebench-gateway keys --db /srv/gateway/keys.db create --client-id reports --model chat --all-operations --no-expiry --out /srv/gateway/reports.key
forgebench-gateway ledger provision --db /srv/gateway/spend.db
```

The state directory must belong to the gateway's user with mode 0700, and its files need mode 0600.

## As a container

`release/image.sh` builds the images. They hold the program, glibc, CA certificates and time zones: no shell, no package manager. The program runs as user 65532, is process 1 and handles its own signals.

```sh
docker run --read-only --cap-drop ALL --security-opt no-new-privileges -p 8000:8000 \
  --env-file gateway.env -v gateway-state:/state forgebench-gateway:candidate
```

- The image can't create the state directory for you. The volume must belong to user 65532. If the files belong to another user, start the container as that user with `--user`.
- Nothing is written outside the paths that you configure, so `--read-only` needs no exception.
- The health check runs `forgebench-gateway health`. With another port, use `health --address 127.0.0.1:PORT`. With TLS in the gateway, use the HTTPS probe of your platform.

[`release/kubernetes.yaml`](../release/kubernetes.yaml) is an example for Kubernetes.

## Build it yourself

```sh
release/build.sh COMMIT     # binaries for arm64 and x86-64 from a clean export, in release/out
release/conform.sh arm64    # the black-box suite of tests/conform against that binary. Also x86_64
release/notes.sh            # component list, licences, and advisories if you give it the database
release/image.sh            # images as OCI archives. Pushes nothing
```

`conform.sh` and `notes.sh` need the image of `release/Dockerfile.tests`, and `conform.sh` a checkout of the Python gateway in `PYTHON_GATEWAY`. With `DOCKER="docker --context NAME"` they use another Docker.

The base images are pinned by digest and the compiler's packages by date, so the same commit gives the same bytes. The build has no network after the crates are fetched, and it can't contain the test mode `lab`, which sends requests over plain HTTP.

It uses glibc, not musl. The allocator of musl was 4 to 10 times slower in a test with SQLite-sized blocks (450 against 100 ns with one thread, 1,100 against 100 ns with two), and glibc also follows the host's name service settings. The gateway's own code uses mimalloc with either, so whole requests showed no difference beyond the noise of a busy machine.
