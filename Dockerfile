# syntax=docker/dockerfile:1

# ---- builder ----------------------------------------------------------------
# Alpine's Rust image is musl-native, so a plain `cargo build` emits a static
# binary with no cross linker. The builder runs on the target platform itself:
# CI builds each arch on a native runner (amd64 and arm64), never under QEMU.
FROM rust:1.100.1-alpine AS builder

# Docker sets TARGETARCH to the architecture currently being assembled.
ARG TARGETARCH

WORKDIR /src

# Resolve the musl target triple for this architecture and stash it so the
# build step and the runtime COPY agree on the output path.
RUN case "$TARGETARCH" in \
        amd64) echo "x86_64-unknown-linux-musl"  > /tmp/triple ;; \
        arm64) echo "aarch64-unknown-linux-musl" > /tmp/triple ;; \
        *) echo "unsupported TARGETARCH: $TARGETARCH" >&2; exit 1 ;; \
    esac

# Make sure the toolchain selected by rust-toolchain.toml has the musl target.
# On Alpine this is the host target, so it is normally already installed.
COPY rust-toolchain.toml ./
RUN rustup target add "$(cat /tmp/triple)"

# Cargo also resolves the benchmark target when parsing the manifest.
COPY Cargo.toml Cargo.lock build.rs ./
COPY proto ./proto
COPY src ./src
COPY benches ./benches

# Optional cargo features for the build, e.g. CARGO_FEATURES=recall-tantivy.
# Empty (the default) builds the lightweight `simple` backend; declared here so
# toggling it does not invalidate the toolchain layers above.
ARG MUNINN_BINARY=muninn
ARG CARGO_FEATURES=""
RUN --mount=type=cache,target=/root/.cargo/registry \
    --mount=type=cache,target=/src/target \
    set -eu; \
    if [ "$MUNINN_BINARY" != muninn ]; then \
        CARGO_FEATURES=distributed; \
    fi; \
    cargo build --locked --release --bin "$MUNINN_BINARY" --target "$(cat /tmp/triple)" \
        ${CARGO_FEATURES:+--features "$CARGO_FEATURES"} \
 && cp "target/$(cat /tmp/triple)/release/$MUNINN_BINARY" /muninn \
 && mkdir -p /vault /run/muninn/locks /var/lib/muninn

# ---- licenses ---------------------------------------------------------------
# One list covers every platform and feature, so releases reuse it for the binaries.
FROM rust:1.100.1-alpine AS licenses

WORKDIR /src

RUN cargo install cargo-about --version 0.9.3 --features cli --locked

COPY LICENSE /licenses/
RUN wget -qO- https://musl.libc.org/releases/musl-1.2.5.tar.gz | tar -xzO musl-1.2.5/COPYRIGHT > /licenses/musl-COPYRIGHT
COPY Cargo.toml Cargo.lock build.rs about.toml about.hbs ./
RUN cargo about generate --locked --fail --all-features -o /licenses/THIRD_PARTY_LICENSES.txt about.hbs \
 && cp "$(rustc --print sysroot)/share/doc/rust/COPYRIGHT-library.html" /licenses/Rust-COPYRIGHT.html \
 && cd /usr/local/cargo/registry/src/* \
 && find . -name 'NOTICE*' -exec cp --parents {} /licenses/ \;

# ---- runtime ----------------------------------------------------------------
# Empty base: the static binary needs no libc, CA bundle, shell, or /tmp.
FROM scratch AS runtime

COPY --from=builder /muninn /muninn
COPY --from=licenses /licenses /licenses
# Vault mountpoint owned by the nonroot uid so atomic writes (NamedTempFile in
# the vault dir) and unmounted / anonymous-volume runs succeed.
COPY --from=builder --chown=65532:65532 /vault /vault
COPY --from=builder --chown=65532:65532 /vault /tmp
COPY --from=builder --chown=65532:65532 /var/lib/muninn /var/lib/muninn
COPY --from=builder --chown=65532:65532 /run/muninn/locks /run/muninn/locks

# Run unprivileged. The static binary resolves no usernames, so a bare numeric
# uid:gid works without /etc/passwd.
USER 65532:65532

# Recall backend default baked into the image. Defaults to `simple` so a plain
# `docker build .` matches the lightweight binary; the published image overrides
# it to `tantivy` (built with CARGO_FEATURES=recall-tantivy). Setting `tantivy`
# without that feature is harmless — the engine falls back to `simple`.
ARG MUNINN_RECALL_BACKEND=simple

# MUNINN_ROOT_DIR is required and canonicalised at startup — point it at the
# volume. Bind HTTP to all interfaces; the built-in default (127.0.0.1) is
# unreachable from outside the container.
ENV MUNINN_ROOT_DIR=/vault \
    MUNINN_LOCK_DIR=/run/muninn/locks \
    MUNINN_SEARCH_DIR=/var/lib/muninn \
    MUNINN_TRANSPORT=http \
    MUNINN_HTTP_BIND=0.0.0.0:8000 \
    MUNINN_RECALL_BACKEND=${MUNINN_RECALL_BACKEND}

VOLUME ["/vault", "/run/muninn/locks"]
EXPOSE 8000

ENTRYPOINT ["/muninn"]
