# One ABI of the SRT layer, built for the platform of the container. The
# `abi-matrix` workflow runs this for every shipped architecture:
#
#   docker buildx build --platform linux/s390x \
#       -f crates/srt-sys/abi/Dockerfile --output type=cacheonly .
#
# Alpine is the base because it publishes a current Rust toolchain and a
# manifest for all eight platforms (386, arm/v6, arm/v7, arm64/v8, ppc64le,
# riscv64, s390x, amd64). The ABI check itself executes no target binary: it is
# a set of C static assertions compiled for the container's ABI.
FROM alpine:3.25

RUN apk add --no-cache \
        build-base \
        cargo \
        cmake \
        git \
        linux-headers \
        openssl-dev \
        rust

WORKDIR /src
COPY . .

ENV CARGO_TARGET_DIR=/target
RUN cargo build --locked -p srt-sys
