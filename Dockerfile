# one static binary, nothing else (the trusted certificate roots are compiled into it)
FROM rust:1.101.0-alpine3.25 AS build
RUN apk add --no-cache build-base
WORKDIR /src
COPY Cargo.* ./
COPY src src
RUN cargo test --release && cargo build --release
# the licences of the libraries compiled into the program travel with it
RUN cd /usr/local/cargo/registry/src/*/ && find . -maxdepth 2 -iname '*LICEN[CS]E*' -o -maxdepth 2 -iname 'COPYING*' -o -maxdepth 2 -iname 'NOTICE*' \
    | while read -r f; do install -D -m 644 "$f" "/licenses/${f#./}"; done

FROM scratch
LABEL org.opencontainers.image.title="update-exporter" \
      org.opencontainers.image.description="Tells Prometheus which running containers have a newer image tag" \
      org.opencontainers.image.source="https://github.com/julaw-energy/update-exporter" \
      org.opencontainers.image.licenses="Apache-2.0"
COPY LICENSE /licenses/LICENSE
COPY --from=build /licenses /licenses
COPY --from=build /src/target/release/update-exporter /update-exporter
EXPOSE 9100
# root, to open the Docker socket; run it with a read-only filesystem and no capabilities (see README.md)
USER 0:0
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s CMD ["/update-exporter", "-health"]
ENTRYPOINT ["/update-exporter"]
