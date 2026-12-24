# Production multi-stage Dockerfile for standalone `rizzdb-server` (non-root, digest-pinned).
#
# Build from repository root (compiles the release binary in the image):
#   docker build -f crates/rizzdb-server/Dockerfile -t rizzdb-server .
#
# With a prebuilt binary (e.g. CI runner build cache), named as build context `prebuilt-bins`:
#   docker build -f crates/rizzdb-server/Dockerfile --build-arg BINS=prebuilt \
#     --build-context prebuilt-bins=DIR -t rizzdb-server .

ARG BINS=builder

FROM mirror.gcr.io/library/rust:slim-trixie AS builder
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY rust-toolchain.toml ./
RUN rustup show active-toolchain
COPY . .
RUN CARGO_PROFILE_RELEASE_STRIP=symbols cargo build --release --locked \
        -p rizzdb-server --bin rizzdb-server \
    && mkdir -p /out && cp target/release/rizzdb-server /out/

FROM scratch AS prebuilt
COPY --from=prebuilt-bins rizzdb-server /out/

FROM ${BINS} AS bins

# Digest-pinned linux/amd64 Debian trixie-slim runtime (zero extra packages, non-root UID 10001,
# compatible with Kubernetes `readOnlyRootFilesystem: true`).
FROM mirror.gcr.io/library/debian:trixie-slim@sha256:110eb7328fd5fe79e6ffe98b9049db1d444f645f6978f5b3575aefdf998d4dea AS runtime
RUN groupadd --system --gid 10001 rizzdb \
    && useradd --system --uid 10001 --gid 10001 --no-create-home --shell /usr/sbin/nologin rizzdb \
    && mkdir -p /data /backups \
    && chown -R 10001:10001 /data /backups
COPY --from=bins /out/rizzdb-server /usr/local/bin/rizzdb-server

# Tuned glibc malloc to return large column-vector buffers promptly to the OS.
ENV MALLOC_ARENA_MAX=2 \
    MALLOC_MMAP_THRESHOLD_=131072 \
    MALLOC_TRIM_THRESHOLD_=1048576

EXPOSE 5432 9100
VOLUME ["/data", "/backups"]
STOPSIGNAL SIGTERM
USER 10001:10001

ENTRYPOINT ["/usr/local/bin/rizzdb-server"]
CMD ["--data", "/data", "--listen", "0.0.0.0:5432", "--metrics-listen", "0.0.0.0:9100", "--backup-root", "/backups"]
