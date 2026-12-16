# SPDX-License-Identifier: MIT
# SPDX-FileCopyrightText: 2026 AlexanderWagnerDev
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
#
# The whole server binary is built, not only srt-sys: linking libsrt is where
# a target can be missing a runtime helper (libatomic on armv6), and that must
# fail here, not in a downstream Docker repository.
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
# Only what the build reads: the manifests, the workspace crates and the
# vendored SRT tree. Copying the whole context would put every local file
# (including untracked ones) into the image.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY third_party/srt ./third_party/srt

ENV CARGO_TARGET_DIR=/target
RUN cargo build --locked --bin sls-srtla
