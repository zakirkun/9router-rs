# syntax=docker/dockerfile:1.7

ARG NODE_IMAGE=node:22-alpine
ARG RUST_IMAGE=rust:1.90-bookworm
ARG RUNTIME_IMAGE=debian:bookworm-slim

# Stage 1: SvelteKit + Tailwind CSS static dashboard build (runs on host arch; output is platform-independent)
FROM --platform=$BUILDPLATFORM ${NODE_IMAGE} AS web-builder
WORKDIR /build/web

COPY web/package.json web/package-lock.json ./
RUN npm ci --no-audit --no-fund

COPY web ./
RUN npm run build

# Stage 2: Dependency-cached Rust release builder
FROM ${RUST_IMAGE} AS builder
WORKDIR /build

# Cache external crate compilation before copying real sources
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src ui assets && \
    printf 'pub fn _dummy() {}\n' > src/lib.rs && \
    printf 'fn main() {}\n' > src/main.rs && \
    cargo build --release --locked && \
    rm -rf src target/release/ninerouter* target/release/libninerouter* target/release/deps/ninerouter* target/release/deps/libninerouter*

# Copy full crate sources, embedded registry snapshot, and compiled SvelteKit UI
COPY src ./src
COPY assets ./assets
COPY --from=web-builder /build/ui ./ui
RUN cargo build --release --locked

# Stage 3: Minimal non-root runtime image
FROM ${RUNTIME_IMAGE} AS runtime
WORKDIR /app

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates curl && \
    rm -rf /var/lib/apt/lists/* && \
    groupadd --system --gid 10001 ninerouter && \
    useradd --system --uid 10001 --gid ninerouter --home-dir /app --shell /usr/sbin/nologin ninerouter && \
    mkdir -p /app/data && \
    chown -R ninerouter:ninerouter /app

COPY --from=builder /build/target/release/ninerouter /usr/local/bin/9router.rs

ENV HOST=0.0.0.0
ENV PORT=20128
ENV DATA_DIR=/app/data
ENV RUST_LOG=info

EXPOSE 20128
VOLUME ["/app/data"]

USER ninerouter:ninerouter

HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 \
  CMD curl -fsS http://127.0.0.1:${PORT}/api/health || exit 1

ENTRYPOINT ["/usr/local/bin/9router.rs"]
