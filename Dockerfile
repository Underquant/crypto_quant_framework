# Multi-stage build: `builder` installs dependencies into a venv,
# `runtime` copies only the venv + application code into a slim image.
# This keeps build tooling (compilers, pip caches) out of the final image.

# ---------------------------------------------------------------------------
# Stage 1: builder
# ---------------------------------------------------------------------------
FROM python:3.12-slim AS builder

WORKDIR /build

# Build tooling needed to compile wheels for pyarrow/duckdb/aiohttp on a
# slim base image. None of this ships in the runtime stage.
RUN apt-get update && apt-get install -y --no-install-recommends \
        build-essential \
    && rm -rf /var/lib/apt/lists/*

RUN python -m venv /opt/venv
ENV PATH="/opt/venv/bin:$PATH"

COPY pyproject.toml README.md ./
# Install the project's dependencies (including the `dev` extras: pytest,
# pytest-asyncio, hypothesis, mypy) into the venv. Copying only the
# metadata files first (before the source tree) lets Docker cache this
# layer across source-only changes.
COPY core ./core
COPY exchange_interface ./exchange_interface
COPY storage ./storage
COPY risk ./risk
COPY strategy ./strategy
COPY execution ./execution
COPY adapters ./adapters
COPY web_dashboard ./web_dashboard
# Imported by execution/ (alerts + latency tracking); required by the
# auto_trader / reconciliation services in docker-compose.yml.
COPY notifications ./notifications
COPY observability ./observability
RUN pip install --no-cache-dir ".[dev]"

# ---------------------------------------------------------------------------
# Stage 2: runtime
# ---------------------------------------------------------------------------
FROM python:3.12-slim AS runtime

# Runtime-only shared libraries for pyarrow/duckdb wheels (no compilers).
RUN apt-get update && apt-get install -y --no-install-recommends \
        libgomp1 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /opt/venv /opt/venv
ENV PATH="/opt/venv/bin:$PATH" \
    PYTHONUNBUFFERED=1 \
    PYTHONDONTWRITEBYTECODE=1

WORKDIR /app

COPY pyproject.toml README.md ./
COPY core ./core
COPY exchange_interface ./exchange_interface
COPY storage ./storage
COPY risk ./risk
COPY strategy ./strategy
COPY execution ./execution
# All three exchange adapters (Binance, Bybit, Hyperliquid) ship in every
# image -- see DELIVERY_NOTES.md for each adapter's completion status and
# known risks before pointing any of them at a real account.
COPY adapters ./adapters
# Lightweight read-only + preview/confirm dashboard (see
# web_dashboard/README.md). Served separately from the test-suite CMD below
# via docker-compose.yml's `dashboard` service, which overrides the command.
COPY web_dashboard ./web_dashboard
# Imported by execution/ (alerts + latency tracking); required by the
# auto_trader / reconciliation services in docker-compose.yml.
COPY notifications ./notifications
COPY observability ./observability
COPY tests ./tests
COPY alembic.ini ./alembic.ini

# Mounted at runtime via docker-compose: ./data/sqlite (SQLite file) and
# ./data/parquet (market-data partitions). Created here so the volume
# mount has somewhere to land even before first write.
RUN mkdir -p /app/data/sqlite /app/data/parquet

# Runs the test suite by default -- this image has never been built or
# run in this development sandbox (no local docker daemon/privileges
# available here, see DELIVERY_NOTES.md "Docker build verification").
# For an actual trading process, override the command, e.g.:
#   docker run crypto-quant-framework:latest python -m your_entrypoint
CMD ["python", "-m", "pytest", "tests/", "-v"]
