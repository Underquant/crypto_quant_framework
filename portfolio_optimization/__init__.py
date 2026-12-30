"""Standalone portfolio-optimization math module.

See ``portfolio_optimization/README.md`` for the full design, the math
behind each method, their input requirements, and — most importantly —
their known limitations. Read that before using anything in this package.

**This package produces mathematical outputs computed from historical
statistics. It is not investment advice, it does not predict future
performance, and nothing it returns should be described as "optimal" or
"recommended" by any caller surfacing its output to a human.**

Public entry point: :func:`portfolio_optimization.api.optimize_portfolio`.
"""
from __future__ import annotations

from portfolio_optimization.api import optimize_portfolio
from portfolio_optimization.types import CandidateSeries, OptimizationResult

__all__ = ["optimize_portfolio", "CandidateSeries", "OptimizationResult"]
