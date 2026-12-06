# syntax=docker/dockerfile:1.7
# =============================================================================
# ZeroBound Signaling, Dual-Port RFC 5780 STUN & Zero-Decrypt Micro-Relay
# Multi-stage static Distroless build (target image size: <= 18~20 MB)
#
# Build from repository root:
#   docker build -f services/zb-signal/Dockerfile -t zerobound/zb-signal:latest .
#
# Recommended hardened runtime invocation:
#   docker run --rm --read-only --cap-drop=ALL \
#     --security-opt=no-new-privileges:true \
#     --ulimit nofile=1048576:1048576 --memory=512m --cpus=2.0 \
#     -p 8443:8443/tcp -p 3478:3478/udp -p 3479:3479/udp -p 47991:47991/udp \
#     zerobound/zb-signal:latest
#
# Healthcheck note:
#   gcr.io/distroless/static-debian12:nonroot contains no shell/curl by design.
#   Use an external L4 TCP readiness probe on :8443/tcp (Kubernetes tcpSocket
#   or orchestrator TCP dial) rather than an in-container shell probe.
#
# Zero-Decrypt Invariant (AGENTS.md §4.3):
#   This image NEVER holds, mounts, or derives session encryption keys.
#   Tier 5 relay forwards opaque AEAD ciphertext verbatim by 12B OuterHeader.
# =============================================================================

# -----------------------------------------------------------------------------
# Stage 1: Static musl Release Builder (pinned Rust 1.100.1)
# -----------------------------------------------------------------------------
FROM --platform=$BUILDPLATFORM rust:1.100.1-slim AS builder

ARG TARGETARCH

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        musl-tools \
        gcc-aarch64-linux-gnu \
        gcc-x86-64-linux-gnu \
    && rm -rf /var/lib/apt/lists/*

RUN case "${TARGETARCH}" in \
        amd64) RUST_TARGET="x86_64-unknown-linux-musl" ;; \
        arm64) RUST_TARGET="aarch64-unknown-linux-musl" ;; \
        *) echo "Unsupported TARGETARCH: ${TARGETARCH}" >&2; exit 1 ;; \
    esac \
    && rustup target add "${RUST_TARGET}" \
    && echo "${RUST_TARGET}" > /tmp/rust_target

WORKDIR /workspace

# Copy workspace manifest, lockfile, and crates required by services/zb-signal.
# Intentionally omit rust-toolchain.toml so rustup does not pull unrelated desktop/mobile targets.
COPY Cargo.toml Cargo.lock ./
COPY crates/zb-proto ./crates/zb-proto
COPY crates/zb-crypto ./crates/zb-crypto
COPY services/zb-signal ./services/zb-signal

# Strip workspace members unrelated to zb-signal so Cargo resolves only
# zb-signal + zb-proto + zb-crypto without needing desktop/native crates.
RUN sed -i '/^members = \[/,/^\]/c\members = [\n    "crates/zb-proto",\n    "crates/zb-crypto",\n    "services/zb-signal",\n]' Cargo.toml

# Maximum size + throughput optimization: fat LTO, single CGU, abort panic, strip symbols.
# Include cross-arch C compiler env vars so native build scripts (e.g. blake3) match TARGETARCH.
ENV CARGO_PROFILE_RELEASE_LTO="fat" \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS="1" \
    CARGO_PROFILE_RELEASE_STRIP="symbols" \
    CARGO_PROFILE_RELEASE_PANIC="abort" \
    CARGO_PROFILE_RELEASE_OPT_LEVEL="3" \
    CC_aarch64_unknown_linux_musl="aarch64-linux-gnu-gcc" \
    CC_x86_64_unknown_linux_musl="x86_64-linux-gnu-gcc" \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER="aarch64-linux-gnu-gcc" \
    CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="x86_64-linux-gnu-gcc"

RUN RUST_TARGET="$(cat /tmp/rust_target)" \
    && cargo build --release --target "${RUST_TARGET}" -p zb-signal --bin zb-signal \
    && install -m 0755 "target/${RUST_TARGET}/release/zb-signal" /usr/local/bin/zb-signal

# -----------------------------------------------------------------------------
# Stage 2: Distroless Static Runtime (non-root, <= 20 MB total image)
# -----------------------------------------------------------------------------
FROM gcr.io/distroless/static-debian12:nonroot

LABEL org.opencontainers.image.title="ZeroBound Signal & Zero-Decrypt Micro-Relay" \
      org.opencontainers.image.description="Lightweight Rust WebSocket signaling, dual-port RFC 5780 STUN, and zero-decrypt UDP micro-relay" \
      org.opencontainers.image.vendor="ZeroBound" \
      org.opencontainers.image.licenses="Proprietary"

COPY --from=builder --chown=nonroot:nonroot /usr/local/bin/zb-signal /usr/local/bin/zb-signal

ENV RUST_LOG="info"

# WebSocket signaling (8443/tcp), dual-port RFC 5780 STUN (3478/3479/udp),
# and Tier 5 zero-decrypt micro-relay (47991/udp).
EXPOSE 8443/tcp
EXPOSE 3478/udp
EXPOSE 3479/udp
EXPOSE 47991/udp

USER nonroot:nonroot

ENTRYPOINT ["/usr/local/bin/zb-signal"]
CMD ["--listen-ws", "0.0.0.0:8443", "--stun-bind", "0.0.0.0", "--stun-ports", "3478,3479", "--relay-udp", "0.0.0.0:47991", "--relay-ttl-secs", "300", "--relay-rate-cap", "6250000"]
