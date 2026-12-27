FROM golang:1.25.14-bookworm AS go
WORKDIR /s
COPY main.go .
RUN go mod init duel && CGO_ENABLED=0 go build -o /duel .
FROM fbaws
COPY --from=go /duel /usr/local/bin/duel
# Only for the HTTP/2 comparison and the simulated round trip time.
RUN pip install -q --no-cache-dir h2 && apt-get update -qq && apt-get install -yqq iproute2 >/dev/null
