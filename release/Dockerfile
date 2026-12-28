# The runtime image: glibc, libgcc, CA certificates, time zones and one program. No shell and no package manager.
# release/image.sh builds it from out/. Debian 12 distroless, `nonroot`, pinned by digest.
FROM gcr.io/distroless/cc-debian12:nonroot@sha256:9dac0a79194e45a7da0158a9c6da57b217585af0786db3845d1f0ec1a0dd182f
ARG TARGETARCH
COPY --chmod=0555 stage/$TARGETARCH/forgebench-gateway /usr/bin/forgebench-gateway
COPY --chmod=0444 stage/THIRD_PARTY_NOTICES.txt /usr/share/doc/forgebench-gateway/THIRD_PARTY_NOTICES.txt
USER 65532:65532
EXPOSE 8000
STOPSIGNAL SIGTERM
HEALTHCHECK --interval=10s --timeout=3s --start-period=5s CMD ["/usr/bin/forgebench-gateway", "health"]
# The program is process 1: it gets the signals itself.
ENTRYPOINT ["/usr/bin/forgebench-gateway"]
CMD ["serve", "--host", "0.0.0.0"]
