# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 Alexander Wagner
#
# Build stage: Alpine with a static OpenSSL and a musl Rust toolchain, so the
# resulting binary has no shared library dependencies beyond libc (which musl
# links statically).
#
# The vendored libsrt is compiled by `crates/srt-sys/build.rs`; nothing is fetched
# at build time except the Rust crates, which are pinned by Cargo.lock.
FROM rust:1.85-alpine AS build

RUN apk add --no-cache \
        build-base \
        cmake \
        ninja \
        perl \
        linux-headers \
        openssl-dev \
        openssl-libs-static \
        musl-dev \
        pkgconf

WORKDIR /src

# Copy manifests first so the dependency layer is cached independently of the
# source. `cargo fetch` needs every manifest that participates in the workspace.
COPY Cargo.toml Cargo.lock ./
COPY crates/srt-sys/Cargo.toml crates/srt-sys/
COPY crates/srt/Cargo.toml crates/srt/
COPY crates/srtla/Cargo.toml crates/srtla/
COPY crates/server/Cargo.toml crates/server/
RUN mkdir -p crates/srt-sys/src crates/srt/src crates/srtla/src crates/server/src \
    && echo 'fn main() {}' > crates/server/src/main.rs \
    && echo 'pub fn x() {}' > crates/server/src/lib.rs \
    && echo '' > crates/srt/src/lib.rs \
    && echo '' > crates/srt-sys/src/lib.rs \
    && echo '' > crates/srtla/src/lib.rs \
    && cargo fetch --locked

COPY . .

# `SOURCE_DATE_EPOCH` and the remap flags make the binary reproducible; the CI job
# compares two builds of the same commit.
ARG SOURCE_DATE_EPOCH=0
ENV SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH} \
    RUSTFLAGS="--remap-path-prefix=/src=." \
    CARGO_NET_OFFLINE=true

RUN cargo build --release --locked --bin srt-srtla-server \
    && strip target/release/srt-srtla-server

# Runtime stage: no shell, no package manager, one non-root user.
FROM scratch

# The binary is dynamically linked against musl, which is static by default, so
# `scratch` works. TLS roots are not needed by the server itself; a webhook to an
# https endpoint would need them, which is why the image ships the CA bundle.
COPY --from=build /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/ca-certificates.crt
COPY --from=build /src/target/release/srt-srtla-server /usr/local/bin/srt-srtla-server

# UID 3001 matches the SLS deployment this replaces, so an existing
# `/var/lib/sls` volume keeps its ownership.
USER 3001:3001

ENV RUST_LOG=info \
    SRTSRV_CONFIG=/etc/srt-srtla-server/config.toml

EXPOSE 4000/tcp 4001/tcp 5000/udp 8080/tcp

# No HEALTHCHECK: the container runtime probes `/healthz` itself, and `scratch` has
# no shell to run one from.

ENTRYPOINT ["/usr/local/bin/srt-srtla-server"]
