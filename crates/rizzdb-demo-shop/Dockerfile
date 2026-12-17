# Multi-stage Dockerfile for RizzDB Demo E-shop (Google Cloud Run scale-to-zero)
#
# Builds the release binary, pre-seeds the XL dataset (1,000,000 products, 20k users,
# 50k orders, ~125k items, ~155k events; ~399 MiB on disk) during image build so
# cold starts take a few seconds inside a 512 MiB Cloud Run container with $0 persistent disk cost.
#
# Build from repository root (compiles the binaries in the image):
#   docker build -f crates/rizzdb-demo-shop/Dockerfile -t rizzdb-demo-shop .
# With binaries built outside (`.github/workflows/deploy-demo.yml` builds them on the runner,
# with its build cache), named as the build context `prebuilt-bins`:
#   docker build -f crates/rizzdb-demo-shop/Dockerfile --build-arg BINS=prebuilt \
#     --build-context prebuilt-bins=DIR -t rizzdb-demo-shop .
# DIR holds `rizzdb-demo-shop` and `rizzdb-sqlbench`, release builds for a glibc no newer than
# the runtime's (Debian trixie: 2.41; an Ubuntu 24.04 runner has 2.39).
# Base images come from Google's Docker Hub mirror: anonymous Docker Hub pulls have failed
# with `authentication required`.

# `builder` (compile here) or `prebuilt` (the `prebuilt-bins` context).
ARG BINS=builder

FROM mirror.gcr.io/library/node:26-slim AS web-builder
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

FROM mirror.gcr.io/library/rust:slim-trixie AS builder
# Use the pinned toolchain from rust-toolchain.toml via rustup.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY rust-toolchain.toml ./
RUN rustup show active-toolchain
COPY . .
# Stripped binaries (~2.8 MB smaller); only the image's build sets this, local builds keep symbols.
# Both binaries disable `rizzdb`'s default `tls` feature (ADR-0050) and share one unified build.
RUN CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked \
        -p rizzdb-demo-shop --bin rizzdb-demo-shop \
        -p rizzdb-bench --bin rizzdb-sqlbench \
    && mkdir -p /out && cp target/release/rizzdb-demo-shop target/release/rizzdb-sqlbench /out/

FROM scratch AS prebuilt
COPY --from=prebuilt-bins rizzdb-demo-shop rizzdb-sqlbench /out/

FROM ${BINS} AS bins

# The pre-seeded dataset, written by the image's own binary.
FROM mirror.gcr.io/library/debian:trixie-slim AS seed
COPY --from=bins /out/rizzdb-demo-shop /usr/local/bin/rizzdb-demo-shop
RUN mkdir -p /data && rizzdb-demo-shop --dir /data --scale 1m --seed-only

# No extra packages: the only outbound TLS (OTLP export, `otel.rs`) is rustls with root
# certificates compiled in (webpki-roots), so neither `ca-certificates` nor `curl` is needed.
FROM mirror.gcr.io/library/debian:trixie-slim AS runtime
RUN useradd --system --uid 10001 --no-create-home --shell /usr/sbin/nologin rizzdb
COPY --from=bins /out/rizzdb-demo-shop /usr/local/bin/rizzdb-demo-shop
# The embedded database driven by SQL from files, for the measurement jobs that build on this
# image (scripts/bench/compare); the service does not run it.
COPY --from=bins /out/rizzdb-sqlbench /usr/local/bin/rizzdb-sqlbench
COPY --from=seed --chown=rizzdb:rizzdb /data /data
COPY --from=web-builder /web/dist /usr/share/rizzdb/assets
ENV PORT=8080
ENV RIZZDB_DEMO_DIR=/data
ENV RIZZDB_ASSETS_DIR=/usr/share/rizzdb/assets
# glibc malloc tuned for a small heap (measured on 1M products): two arenas instead of
# eight per core, and buffers above 128 KiB (column vectors) in their own mappings, returned to
# the OS when freed (the dynamic mmap threshold otherwise grows and puts them in the heap). With
# the defaults the heap kept 560 MiB more after four bursts of concurrent heavy queries (818 vs
# 389 MiB RSS); with these it stays under 512 MiB.
ENV MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=1048576
EXPOSE 8080
USER rizzdb
ENTRYPOINT ["/usr/local/bin/rizzdb-demo-shop", "--dir", "/data"]
