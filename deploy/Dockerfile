# syntax=docker/dockerfile:1.7

# =============================================================================
# Stage 1: Build single-binary miryn-server (Axum + SQLite + Quinn QUIC Relay)
# =============================================================================
FROM rust:bookworm AS builder

WORKDIR /src

# Copy Cargo workspace manifests first for dependency layer caching
COPY Cargo.toml Cargo.lock ./
COPY crates/miryn-proto/Cargo.toml crates/miryn-proto/Cargo.toml
COPY crates/miryn-transport/Cargo.toml crates/miryn-transport/Cargo.toml
COPY crates/miryn-mesh/Cargo.toml crates/miryn-mesh/Cargo.toml
COPY crates/miryn-media/Cargo.toml crates/miryn-media/Cargo.toml
COPY crates/miryn-ssh/Cargo.toml crates/miryn-ssh/Cargo.toml
COPY crates/miryn-server/Cargo.toml crates/miryn-server/Cargo.toml
COPY crates/miryn-host/Cargo.toml crates/miryn-host/Cargo.toml
COPY apps/desktop/src-tauri/Cargo.toml apps/desktop/src-tauri/Cargo.toml

# Copy actual crate sources needed for miryn-server
COPY crates/miryn-proto crates/miryn-proto
COPY crates/miryn-server crates/miryn-server

# Create minimal stub files for sibling workspace members not built in server image
RUN mkdir -p crates/miryn-transport/src crates/miryn-mesh/src crates/miryn-media/src crates/miryn-ssh/src crates/miryn-host/src apps/desktop/src-tauri/src \
 && printf 'pub fn _stub() {}\n' > crates/miryn-transport/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > crates/miryn-mesh/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > crates/miryn-media/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > crates/miryn-ssh/src/lib.rs \
 && printf 'pub fn _stub() {}\n' > crates/miryn-host/src/lib.rs \
 && printf 'fn main() {}\n' > crates/miryn-host/src/main.rs \
 && printf 'pub fn _stub() {}\n' > apps/desktop/src-tauri/src/lib.rs \
 && printf 'fn main() {}\n' > apps/desktop/src-tauri/src/main.rs

RUN cargo build --release --locked -p miryn-server

# =============================================================================
# Stage 2: Minimal Runtime (miryn-server + SQLite + optional EasyTier Relay)
# =============================================================================
FROM debian:bookworm-slim AS runtime

ARG INSTALL_EASYTIER=false
ARG EASYTIER_VERSION=v2.6.4

RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl unzip \
 && rm -rf /var/lib/apt/lists/*

# Optional EasyTier userspace coordinator (--no-tun) bundle
RUN if [ "$INSTALL_EASYTIER" = "true" ]; then \
      ARCH="$(dpkg --print-architecture)"; \
      case "$ARCH" in \
        amd64) ET_ARCH="x86_64" ;; \
        arm64) ET_ARCH="aarch64" ;; \
        *) echo "Unsupported arch: $ARCH" && exit 1 ;; \
      esac; \
      curl -fsSL "https://github.com/EasyTier/EasyTier/releases/download/${EASYTIER_VERSION}/easytier-linux-${ET_ARCH}-${EASYTIER_VERSION}.zip" -o /tmp/easytier.zip \
      && unzip -q /tmp/easytier.zip -d /tmp/easytier \
      && find /tmp/easytier -name easytier-core -type f -exec install -m 0755 {} /usr/local/bin/easytier-core \; \
      && rm -rf /tmp/easytier /tmp/easytier.zip; \
    fi

COPY --from=builder /src/target/release/miryn-server /usr/local/bin/miryn-server
COPY deploy/entrypoint.sh /usr/local/bin/miryn-entrypoint.sh
RUN chmod +x /usr/local/bin/miryn-entrypoint.sh \
 && mkdir -p /data

ENV MIRYN_HTTP_BIND="0.0.0.0:8787" \
    MIRYN_QUIC_BIND="0.0.0.0:14433" \
    MIRYN_DB_URL="sqlite:///data/miryn.db?mode=rwc" \
    MIRYN_NODE_NAME="miryn-primary" \
    MIRYN_PUBLIC_QUIC_ADDR="127.0.0.1:14433" \
    MIRYN_CONTROL_URL="http://127.0.0.1:8787" \
    MIRYN_ENABLE_EASYTIER="false" \
    MIRYN_EASYTIER_LISTEN_PORT="11010" \
    RUST_LOG="miryn_server=info"

VOLUME ["/data"]

# 8787/tcp: HTTP Control Plane & Signaling
# 14433/udp: QUIC Relay
# 11010/tcp+udp: EasyTier Private Coordinator (when enabled)
EXPOSE 8787/tcp 14433/udp 11010/tcp 11010/udp

HEALTHCHECK --interval=15s --timeout=3s --start-period=5s --retries=3 \
  CMD curl -fsS "http://127.0.0.1:8787/health" || exit 1

ENTRYPOINT ["/usr/local/bin/miryn-entrypoint.sh"]
