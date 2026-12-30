#!/usr/bin/env bash
# Local test runner mirroring CI.
#   scripts/run_tests.sh            # offline suite (-m "not live") with coverage
#   INSTALL=1 scripts/run_tests.sh  # pip install -e ".[dev]" first (honors PIP_INDEX_URL)
#   LIVE=1 scripts/run_tests.sh     # also run live network tests
#   scripts/run_tests.sh -k backtest   # extra args are passed to pytest
set -euo pipefail
cd "$(dirname "$0")/.."

PYTHON="${PYTHON:-python3}"

if [[ "${INSTALL:-0}" == "1" ]]; then
  "$PYTHON" -m pip install -e ".[dev]"
fi

MARK_ARGS=(-m "not live")
[[ "${LIVE:-0}" == "1" ]] && MARK_ARGS=(-m "live or not live")

COV_ARGS=()
if "$PYTHON" -c "import pytest_cov" 2>/dev/null; then
  COV_ARGS=(--cov=. --cov-report=term-missing:skip-covered --cov-report=xml)
fi

exec "$PYTHON" -m pytest -q "${MARK_ARGS[@]}" "${COV_ARGS[@]}" "$@"
