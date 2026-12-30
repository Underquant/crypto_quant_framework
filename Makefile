.PHONY: install test test-live lint typecheck

install:
	pip install -e ".[dev]"

test:
	scripts/run_tests.sh

test-live:
	LIVE=1 scripts/run_tests.sh

lint:
	ruff check .

typecheck:
	mypy
