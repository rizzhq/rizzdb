# Multi-stage Dockerfile for RizzDB Demo E-shop (Google Cloud Run scale-to-zero)
#
# Builds the release binary, pre-seeds a Medium dataset (10k products, 10k users,
# 40k orders, ~100k items, ~86k events; ~16 MiB on disk) during image build so
# cold starts take ~1s with $0 persistent disk cost.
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
    && target/release/rizzdb-demo-shop --dir /data --scale medium --seed-only

FROM debian:bookworm-slim AS runtime
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
COPY --from=builder /app/target/release/rizzdb-demo-shop /usr/local/bin/rizzdb-demo-shop
COPY --from=builder /data /data
ENV PORT=8080
ENV RIZZDB_DEMO_DIR=/data
EXPOSE 8080
ENTRYPOINT ["/usr/local/bin/rizzdb-demo-shop", "--dir", "/data"]
