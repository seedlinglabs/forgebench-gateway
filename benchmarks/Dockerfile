FROM golang:1.25.14-bookworm@sha256:3b4a11519ad929d1e1d261a12cff056f0c85b735253d7d861346b9c6f8b36437 AS tools
WORKDIR /src
ENV GOTOOLCHAIN=local
RUN git init -q && \
    git fetch -q --depth=1 https://github.com/maximhq/bifrost-benchmarking.git 73e08b3d117807be10b6a825da53f9fe987ec3dc && \
    git checkout -q --detach FETCH_HEAD
# Keep the upstream workload and pacer. Authenticate every request and
# report more of the existing Vegeta measurements.
RUN sed -i \
    -e '1i// Modified for ForgeBench Gateway. Adds authentication, percentiles and body sizes.' \
    -e '/tgt.Header = http.Header{/a\            "Authorization": {"Bearer " + os.Getenv("BENCH_TOKEN")},' \
    -e '/P50LatencyMs.*json:/a\        P90LatencyMs float64 `json:"p90_latency_ms"`\n        P95LatencyMs float64 `json:"p95_latency_ms"`' \
    -e '/P50LatencyMs:/a\            P90LatencyMs: float64(res.Metrics.Latencies.P90) / float64(time.Millisecond),\n            P95LatencyMs: float64(res.Metrics.Latencies.P95) / float64(time.Millisecond),' \
    -e '/P99LatencyMs.*json:/a\        RequestBytes float64 `json:"request_bytes"`\n        ReplyBytes float64 `json:"reply_bytes"`' \
    -e '/P99LatencyMs:/a\            RequestBytes: res.Metrics.BytesOut.Mean,\n            ReplyBytes: res.Metrics.BytesIn.Mean,' \
    benchmark.go && \
    go build -mod=readonly -o /out/load benchmark.go && go mod verify && \
    cd mocker && go build -mod=readonly -o /out/mock main.go && go mod verify

FROM valkey/valkey:8.1.13@sha256:77155c89fcd7fd7a2c129f308630ca0807dc152b913897c7b03e5cfc29197dc0 AS valkey

FROM python:3.12.14-slim@sha256:f77ac9e44ae96ef2c90b8053ea08c31f8be030f824196b0ae4db6d462c84e51f
WORKDIR /app
ENV PYTHONDONTWRITEBYTECODE=1 GOMAXPROCS=2
COPY requirements-standalone.txt requirements-transport.txt requirements-valkey.txt ./
RUN python -m pip install --no-cache-dir --only-binary=:all: \
    -r requirements-standalone.txt -r requirements-transport.txt -r requirements-valkey.txt uvloop==0.24.0 httptools==0.9.0 hiredis==3.1.0
COPY --from=valkey /usr/local/bin/valkey-server /usr/local/bin/
RUN valkey-server --version
COPY --from=tools /out/ /usr/local/bin/
COPY --from=tools /src/LICENSE /usr/share/doc/benchmark/LICENSE
COPY --chown=10001:10001 forgebench_gateway/ forgebench_gateway/
COPY --chown=10001:10001 benchmarks/chat.py benchmarks/policy.py benchmarks/floor.py ./
USER 10001:10001
ENTRYPOINT ["python", "chat.py"]
