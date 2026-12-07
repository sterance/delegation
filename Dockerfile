# Both images, from one file so they share one Rust build:
#   docker build --target server -t delegation-server .
#   docker build --target client -t delegation-client .   (client/docker-compose.yml)
#   docker build --target vulkan -t delegation-client .   (client/docker-compose.amd.yml)
# The `builder` stage compiles the dependencies once (cargo-chef) and both
# binaries in one cargo run; each image copies its binary from there.

# ---- dashboard ----
# Node exists only in this stage — the server image receives nothing but
# the static dist/ output, and no Node process ever runs in production.
# package*.json are copied first so the `npm ci` layer stays cached until
# dependencies actually change.
FROM node:26-alpine AS frontend
WORKDIR /build/frontend
COPY frontend/package.json frontend/package-lock.json ./
RUN npm ci
COPY frontend ./
RUN npm run build

# ---- Rust ----
# Same Rust version as rust-toolchain.toml. Using the official rust image
# means a volunteer only needs Docker installed, not a matching Rust
# toolchain or glibc version on their host.
#
# rusqlite's `bundled` feature compiles SQLite from source as part of
# `cargo build`, which needs a C compiler — build-essential provides that.
# The runtime images need nothing extra: bundled SQLite is statically
# linked into the server binary, so there's no system SQLite dependency.
FROM rust:1.100.1-slim-trixie AS chef
RUN apt-get update && apt-get install -y --no-install-recommends build-essential \
    && rm -rf /var/lib/apt/lists/*
# cargo-chef splits the build in two layers: the dependencies (cached by
# CI until Cargo.lock or a Cargo.toml changes) and then this workspace's own
# crates. Without it every commit recompiled all ~500 crates.
RUN cargo install cargo-chef --locked --version 0.1.78
WORKDIR /build

# The recipe is the workspace's manifests and lockfile, without the source.
FROM chef AS planner
COPY Cargo.toml Cargo.lock ./
COPY protocol ./protocol
COPY server ./server
COPY client ./client
RUN cargo chef prepare --recipe-path recipe.json

# The dependencies of the whole workspace, then both binaries in one run.
# --locked: the images get exactly the versions CI tested.
#
# The layer cache skips this layer until Cargo.lock or a Cargo.toml changes;
# when one does, the cache mount keeps target/ from the last time (CI saves
# and restores it: cache_mounts in ci.yml), so a bump recompiles only the
# crates it changed, not all ~500. The compiled output has to be in the layer
# for the next RUN, so it's copied in from the mount and back out. A new Rust
# version recompiles everything anyway, so then (stamp differs) it starts
# empty, which also drops the old dependency versions that build up.
FROM chef AS builder
COPY --from=planner /build/recipe.json recipe.json
RUN --mount=type=cache,id=cargo-target,target=/cache/target,sharing=locked \
    set -eu; \
    stamp="$(rustc -vV | sha256sum)"; \
    if [ "$(cat /cache/target/.rustc 2>/dev/null)" = "$stamp" ]; then cp -a /cache/target/. target/; fi; \
    cargo chef cook --release --locked --workspace --recipe-path recipe.json; \
    find /cache/target -mindepth 1 -delete; \
    cp -a target/. /cache/target/; \
    echo "$stamp" > /cache/target/.rustc
COPY Cargo.toml Cargo.lock ./
COPY protocol ./protocol
COPY server ./server
COPY client ./client
RUN cargo build --release --locked --bin delegation-server --bin delegation-client

# ---- runtime base, shared by both images ----
FROM debian:trixie-slim AS runtime-base

# ---- client ----
FROM runtime-base AS client
# `lspci` (pciutils, which also pulls in the pci.ids name database) turns
# AMD/Intel GPU PCI IDs into model names for the hardware report.
# rustls-tls-webpki-roots (enabled in Cargo.toml) bundles its own CA
# roots, so no ca-certificates package is needed purely for TLS to work.
# libssl3t64 and libgomp1 are for llama-server, which the client downloads
# (pinned release, checked by hash) the first time a model is installed.
# The release is built on Ubuntu; it needs glibc 2.34 and GCC 12's
# libstdc++ or newer: trixie has glibc 2.41 and GCC 14. (trixie renamed
# libssl3 to libssl3t64 in Debian's 64-bit time_t transition.) The CUDA
# builds need nothing more here: the NVIDIA Container Toolkit mounts the driver
# (docker-compose.gpu.yml), and the CUDA runtime comes from the pinned
# `cudart` archive.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pciutils libssl3t64 libgomp1 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /build/target/release/delegation-client /usr/local/bin/delegation-client
COPY client/docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod +x /usr/local/bin/docker-entrypoint.sh

# The identity file (keypair + client_id) lives here. Mount a named
# volume at this path — without it, every `docker compose up` after a
# container recreation looks like a brand new, unenrolled machine.
VOLUME /root/.config/delegation-client
# Models and the llama.cpp runtimes, kept apart from the identity because
# they're large. docker-compose.yml mounts the `client-models` volume here.
VOLUME /root/.local/share/delegation-client

ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]

# ---- client for AMD/Intel GPUs: the Vulkan loader and Mesa's drivers ----
# Only in this stage (docker-compose.amd.yml builds it), because Mesa pulls
# in LLVM: a few hundred MB that CPU-only and NVIDIA machines don't need.
FROM client AS vulkan
RUN apt-get update \
    && apt-get install -y --no-install-recommends libvulkan1 mesa-vulkan-drivers \
    && rm -rf /var/lib/apt/lists/*

# ---- server (last, so a plain `docker build .` makes it) ----
FROM runtime-base AS server
COPY --from=builder /build/target/release/delegation-server /usr/local/bin/delegation-server
COPY --from=frontend /build/frontend/dist /app/frontend/dist
ENV FRONTEND_DIR=/app/frontend/dist

# SQLite database lives here — mount a volume at this path or every
# container recreation starts with a totally empty client registry.
VOLUME /app/data
ENV DB_PATH=/app/data/delegation.db
# SQLite's temp files (big sorts, VACUUM) go to the first of /var/tmp,
# /usr/tmp and /tmp it can write to, which in this image is /var/tmp, on
# disk. Point it at /tmp, which the deploy mounts as a tmpfs to save the
# SD card. Without that mount /tmp is an ordinary directory, so nothing
# breaks.
ENV SQLITE_TMPDIR=/tmp
WORKDIR /app

EXPOSE 7070
CMD ["delegation-server"]
