FROM rust:1-bookworm AS builder

WORKDIR /src
COPY . .

# Override rust-toolchain.toml's `esp` channel and .cargo/config.toml's xtensa
# default so the image builds only the host binaries.
RUN rm -f rust-toolchain.toml \
    && cargo build --release -p opcua-test-server -p gateway-host --target host-tuple \
    && HOST_TUPLE="$(rustc -vV | sed -n 's/^host: //p')" \
    && mkdir -p /out \
    && cp "target/${HOST_TUPLE}/release/opcua-test-server" /out/ \
    && cp "target/${HOST_TUPLE}/release/gateway-host" /out/

FROM debian:bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /out/opcua-test-server /usr/local/bin/opcua-test-server
COPY --from=builder /out/gateway-host /usr/local/bin/gateway-host

EXPOSE 4855 8081
ENTRYPOINT ["/usr/local/bin/gateway-host"]
