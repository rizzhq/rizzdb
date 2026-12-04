# The demo's image (binary and pre-seeded /data, unchanged) plus DuckDB with the same products:
# first requests measured as a Cloud Run job, outside the production service (bench.py).
ARG DEMO_IMAGE
FROM ${DEMO_IMAGE} AS demo

FROM python:3.12-slim-bookworm AS base
RUN pip install --no-cache-dir duckdb==2.0.1
COPY --from=demo /usr/local/bin/rizzdb-demo-shop /usr/local/bin/rizzdb-demo-shop
COPY --from=demo /data /data
COPY bench.py /bench.py

FROM base AS build
RUN python /bench.py build

FROM base
COPY --from=build /duck/duck.db /duck/duck.db
# As the demo's image.
ENV MALLOC_ARENA_MAX=2 MALLOC_MMAP_THRESHOLD_=131072 MALLOC_TRIM_THRESHOLD_=1048576
ENTRYPOINT ["python", "/bench.py", "run"]
