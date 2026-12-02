# Multi-stage Dockerfile for RizzDB Demo E-shop (Google Cloud Run scale-to-zero)
#
# Builds the release binary, pre-seeds the XL dataset (1,000,000 products, 20k users,
# 50k orders, ~125k items, ~155k events; ~399 MiB on disk) during image build so
# cold starts take ~1.6s inside a 512 MiB Cloud Run container with $0 persistent disk cost.
#
# Build from repository root:
#   docker build -f crates/rizzdb-demo-shop/Dockerfile -t rizzdb-demo-shop .

FROM rust:slim-bookworm AS builder
# Use the pinned toolchain from rust-toolchain.toml via rustup.
RUN apt-get update && apt-get install -y --no-install-recommends pkg-config ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY rust-toolchain.toml ./
RUN rustup show active-toolchain
COPY . .
RUN cargo build --release --locked -p rizzdb-demo-shop --bin rizzdb-demo-shop \
    && mkdir -p /data \
    && target/release/rizzdb-demo-shop --dir /data --scale 1m --seed-only

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/rizzdb-demo-shop /usr/local/bin/rizzdb-demo-shop
COPY --from=builder /data /data
ENV PORT=8080
ENV RIZZDB_DEMO_DIR=/data
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/rizzdb-demo-shop", "--dir", "/data"]
