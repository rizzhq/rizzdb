# The engine comparison as a Cloud Run job (compare.py): RizzDB's `rizzdb-sqlbench` from the
# demo's image, DuckDB and ClickHouse (chDB) from their Python packages, SQLite from Python.
# The data is generated and every engine's database is built at image build.
ARG DEMO_IMAGE
FROM ${DEMO_IMAGE} AS demo

FROM python:3.12-slim-bookworm AS base
RUN pip install --no-cache-dir duckdb==2.0.1 chdb==4.5.1
COPY --from=demo /usr/local/bin/rizzdb-sqlbench /usr/local/bin/rizzdb-sqlbench
COPY compare.py /compare.py

FROM base AS build
RUN python /compare.py gen --out /bench/data --rows 1000000 \
    && python /compare.py build --data /bench/data --db /bench/db \
    && rm /bench/data/*.tsv

FROM base
COPY --from=build /bench /bench
# The instance has 512 MiB: the engines that take a memory limit get this one.
ENV BENCH_MEMORY_MB=300
ENTRYPOINT ["python", "/compare.py", "task"]
