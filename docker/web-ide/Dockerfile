# syntax=docker/dockerfile:1.7

# Builds zed-web-server from this checkout, then a demo workspace image that runs it.
# Images are built for the host architecture: arm64 on Apple Silicon, amd64 elsewhere.

# `builder` compiles the server in Docker. On a Linux host, `prebuilt` instead takes a static
# binary already built and copied to docker/web-ide/prebuilt/ (see README.md).
ARG ZED_WEB_SERVER=builder

FROM rust:1.100.0-bookworm AS builder
# `.cargo/config.toml` links aarch64-unknown-linux-gnu with `-fuse-ld=lld`, the target on Apple
# Silicon.
# Debian's clang also compiles C for wasm32-unknown-unknown, the web client's target, which the
# `tests` service checks.
RUN apt-get update \
    && apt-get install -y --no-install-recommends cmake clang lld \
    && rm -rf /var/lib/apt/lists/* \
    && rustup target add wasm32-unknown-unknown
ENV CC=clang CXX=clang++
WORKDIR /src
COPY . .
# `release` for images you keep, `dev` for faster rebuilds while iterating on the server.
ARG CARGO_PROFILE=release
ARG TARGETARCH
# `debug-embed` embeds the assets in dev builds too: they otherwise read them from the checkout,
# which is not in the image.
# The target directory lives in a BuildKit cache, never on a macOS bind mount: that is much
# slower through Docker Desktop's file sharing.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/src/target,id=zed-web-target-${TARGETARCH} \
    cargo build --profile "${CARGO_PROFILE}" --package remote_server --bin remote-server \
        --features debug-embed \
    && profile_dir=$([ "${CARGO_PROFILE}" = dev ] && echo debug || echo "${CARGO_PROFILE}") \
    && install -D "target/${profile_dir}/remote-server" /opt/zed-web/zed-web-server

FROM scratch AS prebuilt
COPY docker/web-ide/prebuilt/zed-web-server /opt/zed-web/zed-web-server

FROM ${ZED_WEB_SERVER} AS server

FROM alpine:3.20 AS netem
RUN apk add --no-cache iproute2

# The rust image already has git and curl, which the demo needs. vim and htop exercise terminals.
FROM rust:1.100.0-bookworm AS ws-demo
# The project server takes its environment from a login shell, whose /etc/profile resets PATH
# without cargo: rust-analyzer then fails to load the workspace. It also needs the standard
# library sources, which the image's minimal profile leaves out.
# The hash of the access token is mounted in /run/zed-web, which only root can enter: the
# entrypoint starts as root to open it, then drops to `dev` for good (see entrypoint.sh).
RUN apt-get update \
    && apt-get install -y --no-install-recommends vim htop \
    && rm -rf /var/lib/apt/lists/*
RUN useradd --create-home --shell /bin/bash dev \
    && mkdir -p /workspace \
    && chown dev:dev /workspace \
    && install -d -m 0700 /run/zed-web \
    && echo 'export PATH="/usr/local/cargo/bin:$PATH"' > /etc/profile.d/cargo.sh \
    && rustup component add rust-src
COPY --from=server /opt/zed-web /opt/zed-web
COPY docker/web-ide/demo-repo /opt/demo-repo
COPY docker/web-ide/entrypoint.sh docker/web-ide/wt-client.sh /opt/zed-web/
# The rust image keeps cargo's home under /usr/local, which `dev` cannot write to.
ENV CARGO_HOME=/home/dev/.cargo
WORKDIR /workspace
EXPOSE 4433/udp 4433/tcp 8080/tcp
ENTRYPOINT ["/opt/zed-web/entrypoint.sh"]

# The performance workspace (`./dev.sh perf`): buck2 at a fixed commit, in volumes of its own.
# buck2 pins a nightly in its rust-toolchain.toml, with the components it lists. rustup installs
# whatever is missing at the first cargo command of rust-analyzer, as `dev`, who cannot write to
# RUSTUP_HOME: cargo then fails, llvm-tools-preview included.
FROM ws-demo AS ws-perf
ARG BUCK2_TOOLCHAIN=nightly-2026-09-24
# rustup lives in the image's own CARGO_HOME, not in the one ws-demo sets for `dev`.
RUN CARGO_HOME=/usr/local/cargo rustup toolchain install "${BUCK2_TOOLCHAIN}" --profile minimal \
        --component rust-src --component llvm-tools-preview \
    && rm -rf /usr/local/rustup/downloads /usr/local/rustup/tmp
# The target directory of buck2 is a volume of its own, so that a first start can be measured by
# emptying it alone. Volumes take the owner of the directory they are mounted on: `dev`.
RUN install -d -o dev -g dev /workspace/buck2 /workspace/buck2/target
COPY docker/web-ide/perf/seed.sh /opt/zed-web/perf-seed.sh
EXPOSE 4434/udp 4434/tcp
