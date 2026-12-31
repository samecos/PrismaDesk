# syntax=docker/dockerfile:1
#
# PrismaDesk self-hosted rendezvous infrastructure (no Tailscale required).
#
#   docker build -f deploy/Dockerfile --target serverd    -t prismadesk-serverd .
#   docker build -f deploy/Dockerfile --target wake-buddy -t prismadesk-wake-buddy .
#
# Both runtime images are Debian-slim based, run as a non-root user and contain a single
# stripped static-ish Rust binary.

# Cargo.lock requires Rust 1.95+ (pinned egui 0.38 and parking_lot 0.13).
ARG RUST_VERSION=1.95
ARG DEBIAN_RELEASE=bookworm

# ---------------------------------------------------------------------------------------------
# Stage 1 — build both binaries from the workspace
# ---------------------------------------------------------------------------------------------
FROM rust:${RUST_VERSION}-${DEBIAN_RELEASE} AS builder

WORKDIR /src

# `pkg-config` is not strictly required today, but keeps the build future-proof for crates that
# probe for system libraries.
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Cache the dependency build before the source tree is copied.
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

RUN cargo build --release --locked \
        -p prismadesk-serverd \
        -p prismadesk-wake-buddy \
    && strip target/release/prismadesk-serverd target/release/prismadesk-wake-buddy

# ---------------------------------------------------------------------------------------------
# Stage 2 — prismadesk-serverd runtime
# ---------------------------------------------------------------------------------------------
FROM debian:${DEBIAN_RELEASE}-slim AS serverd

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libcap2-bin \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin prismadesk \
    && mkdir -p /var/lib/prismadesk \
    && chown -R prismadesk:prismadesk /var/lib/prismadesk

COPY --from=builder /src/target/release/prismadesk-serverd /usr/local/bin/prismadesk-serverd

# The TCP fallback relay listens on 8443 inside the container (mapped 1:1 by Compose) so the
# port advertised in relay tickets matches the published port. The capability is kept so an
# operator overriding PRISMA_RELAY_TCP_BIND to :443 still works as the non-root user.
# The TCP fallback is not TLS: it carries the same end-to-end encrypted payloads over plain TCP.
RUN setcap 'cap_net_bind_service=+ep' /usr/local/bin/prismadesk-serverd

USER prismadesk
WORKDIR /var/lib/prismadesk

# 21116/tcp signaling · 21117+21118/udp dual-port STUN · 21119/udp relay · 8443/tcp fallback relay
EXPOSE 21116/tcp 21117/udp 21118/udp 21119/udp 8443/tcp

ENV PRISMA_SIGNALING_BIND=0.0.0.0:21116 \
    PRISMA_STUN_PRIMARY_BIND=0.0.0.0:21117 \
    PRISMA_STUN_SECONDARY_BIND=0.0.0.0:21118 \
    PRISMA_RELAY_UDP_BIND=0.0.0.0:21119 \
    PRISMA_RELAY_TCP_BIND=0.0.0.0:8443 \
    PRISMA_STATUS_FILE=/var/lib/prismadesk/status.json \
    PRISMA_STATUS_INTERVAL_SECS=10 \
    RUST_LOG=info

# The daemon refreshes a JSON status snapshot every 10s; a snapshot older than 60s means the
# process is wedged.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD test -f "$PRISMA_STATUS_FILE" \
        && [ $(( $(date +%s) - $(stat -c %Y "$PRISMA_STATUS_FILE") )) -lt 60 ]

ENTRYPOINT ["/usr/local/bin/prismadesk-serverd"]

# ---------------------------------------------------------------------------------------------
# Stage 3 — prismadesk-wake-buddy runtime (LAN side; build for the target arch, e.g.
# `docker buildx build --platform linux/arm64 ...` for a Raspberry Pi / OpenWrt box)
# ---------------------------------------------------------------------------------------------
FROM debian:${DEBIAN_RELEASE}-slim AS wake-buddy

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin prismadesk \
    && mkdir -p /var/lib/prismadesk \
    && chown -R prismadesk:prismadesk /var/lib/prismadesk

COPY --from=builder /src/target/release/prismadesk-wake-buddy /usr/local/bin/prismadesk-wake-buddy

USER prismadesk
WORKDIR /var/lib/prismadesk

# Daemon arguments come from these variables (see crates/wake-buddy/src/main.rs); override
# PRISMA_SERVER and PRISMA_BUDDY_ID for the real deployment.
# Persist the X25519 identity under /var/lib/prismadesk (mount a volume there) so container
# recreation does not rotate the key and trip serverd's device identity pin.
ENV PRISMA_SERVER=127.0.0.1:21116 \
    PRISMA_BUDDY_ID=wake-buddy \
    PRISMA_BUDDY_NAME="PrismaDesk Wake-Buddy" \
    PRISMA_HEARTBEAT_SECS=20 \
    PRISMADESK_IDENTITY_DIR=/var/lib/prismadesk/identity \
    HOME=/var/lib/prismadesk \
    RUST_LOG=info

VOLUME ["/var/lib/prismadesk"]

ENTRYPOINT ["/usr/local/bin/prismadesk-wake-buddy"]
CMD ["daemon"]
