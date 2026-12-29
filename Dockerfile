# One static binary and the web interface, on Ubuntu: docker build -t xdccgetarr .
# The binary and the interface are built on the builder's own platform, zig is the C compiler and linker.
FROM --platform=$BUILDPLATFORM python:3.14-slim-bookworm AS zig

# not 0.16 or later: their malloc is not musl's, and with 0.17.1 about 2 KB per connection were never given back
RUN pip install --no-cache-dir --target /zig ziglang==0.15.2


FROM --platform=$BUILDPLATFORM rust:1.100-slim-bookworm AS build

ARG TARGETARCH

COPY --from=zig /zig/ziglang/ /opt/zig/

ENV PATH=/opt/zig:$PATH

RUN cargo install --locked cargo-zigbuild@0.25.1

WORKDIR /src

COPY rust/ ./

# the settings use the interface's list
COPY ui/src/Utilities/Date/timeZones.json /ui/src/Utilities/Date/

# only /xg stays in the layer: the cache of Publish image keeps every layer
RUN case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=aarch64 ;; esac \
 && rustup target add $arch-unknown-linux-musl \
 && cargo zigbuild --release --locked --target $arch-unknown-linux-musl \
 && cp target/$arch-unknown-linux-musl/release/xg /xg \
 && rustup target remove $arch-unknown-linux-musl \
 && rm -rf target "$CARGO_HOME/registry" /root/.cache


FROM --platform=$BUILDPLATFORM node:26.15.1-bookworm-slim AS ui

WORKDIR /ui

COPY ui/package.json ui/package-lock.json ui/.npmrc ./

RUN npm ci --no-audit --no-fund

COPY ui/ ./

RUN npm run build


# With a shell and the usual programs, for the health checks and the file handlers of users
FROM ubuntu:24.04 AS image

# the time zones with their old names too, and the security updates since Ubuntu's own image
RUN apt-get update \
 && apt-get upgrade -y \
 && apt-get install -y --no-install-recommends ca-certificates curl openssl tzdata tzdata-legacy \
 && rm -rf /var/lib/apt/lists/*

WORKDIR /app

COPY --from=build /xg /app/xg

COPY --from=ui /ui/dist/ /app/ui/

COPY LICENSE NOTICE /app/

ENV HOME=/config

# without Docker, the page Status knows only from it that this is a container
ENV container=docker

EXPOSE 5556

VOLUME ["/config"]

# XG deliberately refuses to run as root.
# 99:100 is nobody:users on Unraid.
USER 99:100

ENTRYPOINT ["/app/xg"]
