# Multi-stage Dockerfile for stateless `rizzdb-demo-shop` (`pgwire` frontend + `--seed-only` CLI)
#
# Build from repository root:
#   docker build -f demo/shop/Dockerfile -t rizzdb-demo-shop .
# With prebuilt binaries (`prebuilt-bins` build context containing `rizzdb-demo-shop`):
#   docker build -f demo/shop/Dockerfile --build-arg BINS=prebuilt \
#     --build-context prebuilt-bins=DIR -t rizzdb-demo-shop .

ARG BINS=builder

FROM mirror.gcr.io/library/node:26-slim AS web-builder
WORKDIR /web
COPY demo/web/package.json demo/web/package-lock.json ./
RUN npm ci
COPY demo/web/ ./
RUN npm run build

FROM mirror.gcr.io/library/rust:slim-trixie AS builder
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY rust-toolchain.toml ./
RUN rustup show active-toolchain
COPY . .
RUN CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked \
        -p rizzdb-demo-shop --bin rizzdb-demo-shop \
    && mkdir -p /out && cp target/release/rizzdb-demo-shop /out/

FROM scratch AS prebuilt
COPY --from=prebuilt-bins rizzdb-demo-shop /out/

FROM ${BINS} AS bins

FROM mirror.gcr.io/library/debian:trixie-slim AS runtime
RUN groupadd --system --gid 10001 rizzdb \
    && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin rizzdb
COPY --from=bins /out/rizzdb-demo-shop /usr/local/bin/rizzdb-demo-shop
COPY --from=web-builder /web/dist /usr/share/rizzdb/assets
ENV PORT=8080 \
    RIZZDB_ASSETS_DIR=/usr/share/rizzdb/assets \
    MALLOC_ARENA_MAX=2 \
    MALLOC_MMAP_THRESHOLD_=131072 \
    MALLOC_TRIM_THRESHOLD_=1048576
EXPOSE 8080
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/rizzdb-demo-shop"]
