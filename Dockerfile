FROM rust:1-bookworm AS rust-builder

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

FROM golang:1.26-bookworm AS go-builder

WORKDIR /src/cloud
COPY cloud/go.mod cloud/go.sum ./
RUN go mod download
COPY cloud/ ./
RUN CGO_ENABLED=0 go build -o /out/gateway-api ./lambda/gateway_api

FROM debian:bookworm-slim AS gateway

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=rust-builder /out/opcua-test-server /usr/local/bin/opcua-test-server
COPY --from=rust-builder /out/gateway-host /usr/local/bin/gateway-host

EXPOSE 4855 8081 8090
ENTRYPOINT ["/usr/local/bin/gateway-host"]

FROM debian:bookworm-slim AS gateway-api

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/*

COPY --from=go-builder /out/gateway-api /usr/local/bin/gateway-api
COPY --from=rust-builder /out/gateway-host /usr/local/bin/gateway-host

EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/gateway-api"]
