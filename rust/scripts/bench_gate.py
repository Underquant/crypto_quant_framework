#!/usr/bin/env python3
"""Fail when a P6 Criterion benchmark median exceeds its budget.

Criterion writes ``new/estimates.json`` under ``<criterion-dir>/<group>/<bench>/``.
This gate reads the median point estimate (nanoseconds) for every benchmark listed
in the budget JSON and compares it against the budget in milliseconds. Budgets are
deliberately generous (roughly 2-3x the measured macOS ARM64 baseline) so they
catch large regressions without failing on CI runner variance.
"""

from __future__ import annotations

import argparse
import json
import sys
from pathlib import Path
from typing import Any


def _load_json(path: Path) -> dict[str, Any]:
    with path.open(encoding="utf-8") as handle:
        data: Any = json.load(handle)
    if not isinstance(data, dict):
        raise TypeError(f"{path} is not a JSON object")
    return data


def _median_ms(criterion_dir: Path, bench: str) -> float:
    estimates = criterion_dir / bench / "new" / "estimates.json"
    if not estimates.is_file():
        raise FileNotFoundError(f"missing Criterion estimates: {estimates}")
    data = _load_json(estimates)
    median: Any = data.get("median")
    if not isinstance(median, dict) or "point_estimate" not in median:
        raise ValueError(f"malformed median estimate in {estimates}")
    point_ns = float(median["point_estimate"])
    return point_ns / 1_000_000.0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--criterion-dir",
        type=Path,
        default=Path("rust/target/criterion"),
        help="Criterion output directory (default: rust/target/criterion)",
    )
    parser.add_argument(
        "--budget",
        type=Path,
        default=Path(__file__).with_name("bench_budget.json"),
        help="Benchmark budget JSON (bench name -> max median ms)",
    )
    args = parser.parse_args(argv)
    budgets: dict[str, float] = {
        str(name): float(limit) for name, limit in _load_json(args.budget).items()
    }
    failures: list[str] = []
    print(f"{'benchmark':<50} {'median ms':>10} {'budget ms':>10}  status")
    for bench, limit in budgets.items():
        try:
            median = _median_ms(args.criterion_dir, bench)
        except (OSError, TypeError, ValueError) as error:
            failures.append(f"{bench}: {error}")
            print(f"{bench:<50} {'-':>10} {limit:>10.2f}  MISSING")
            continue
        ok = median <= limit
        if not ok:
            failures.append(f"{bench}: {median:.3f} ms > budget {limit:.2f} ms")
        print(f"{bench:<50} {median:>10.3f} {limit:>10.2f}  {'OK' if ok else 'FAIL'}")
    if failures:
        print("benchmark gate failed:", file=sys.stderr)
        for failure in failures:
            print(f"  - {failure}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
