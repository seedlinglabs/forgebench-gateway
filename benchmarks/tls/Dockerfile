FROM golang:1.25.14-bookworm AS go
WORKDIR /s
COPY main.go .
RUN go mod init duel && CGO_ENABLED=0 go build -o /duel .
FROM fbaws
COPY --from=go /duel /usr/local/bin/duel
