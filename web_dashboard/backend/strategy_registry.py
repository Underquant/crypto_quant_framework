"""Holds the one running strategy instance the dashboard talks to.

This is intentionally a thin registry, not a strategy engine: the
dashboard does not run any strategy loop, schedule decisions, or persist
strategy state beyond parameter values. It exists only so
"GET .../strategy_params" and the params preview/confirm endpoints have a
concrete object to call ``get_param_schema()`` / ``get_params()`` /
``set_params()`` on, per the product requirement that the parameter list
come from the strategy's own declared schema, not be hardcoded in the API
layer.

Select the active strategy with ``STRATEGY_NAME`` (default ``target_weight_v1``
for backward compatibility):

* ``target_weight_v1`` — static target weights (reference implementation)
* ``three_factor_v1`` — improved rolling-beta / residual-alpha / log-size
  market-neutral factor model (ported from trae 三因子策略)
* ``capm_optimizer_v1`` — improved CAPM + shrunk-covariance mean-variance
  optimizer (ported from trae bybit_demo.ipynb)
* ``capm_top30_v1`` — static rebalancer tracking the Top30/Top10 CAPM weights
  persisted by ``scripts/capm_top30_rebalance.py``

Each strategy gets its own SQLite parameter key ``strategy_params:<name>`` so
switching strategies never applies another strategy's saved parameters.
"""
from __future__ import annotations

import os
import sqlite3
from decimal import Decimal

from strategy.interfaces import Strategy
from strategy.target_weight_strategy import TargetWeightStrategy
from web_dashboard.backend import db

STRATEGY_NAME = os.environ.get("STRATEGY_NAME", "target_weight_v1").strip().lower()
_CONFIG_KEY = f"strategy_params:{STRATEGY_NAME}"
_WEIGHTS_KEY = f"strategy_target_weights:{STRATEGY_NAME}"

# Stateful cross-sectional strategies (three_factor_v1, capm_optimizer_v1) keep
# rolling price history in memory. auto_trader calls load_strategy() once per
# cycle, so reusing the same instance within a process is required for their
# lookback windows to survive between cycles.
_LIVE_STRATEGY: Strategy | None = None
_LIVE_STRATEGY_NAME: str | None = None

_DEFAULT_WEIGHTS = {
    "mock:BTC/USDT:SPOT": Decimal("0.5"),
    "mock:ETH/USDT:SPOT": Decimal("0.3"),
}


def _default_weights() -> dict[str, Decimal]:
    """``STRATEGY_EXCHANGE`` / ``STRATEGY_MARKET_TYPE`` re-key the default weights (e.g.
    ``paper`` + ``SPOT`` -> ``paper:BTC/USDT:SPOT``) so the dashboard and the auto
    trader (``execution/auto_trader.py``) target the paper account. Unset -> the
    historical ``mock:...:SPOT`` defaults, unchanged."""
    exchange = os.environ.get("STRATEGY_EXCHANGE", "").strip().lower()
    market_type = os.environ.get("STRATEGY_MARKET_TYPE", "").strip().upper()
    if not exchange and not market_type:
        return dict(_DEFAULT_WEIGHTS)
    out: dict[str, Decimal] = {}
    for key, weight in _DEFAULT_WEIGHTS.items():
        old_exchange, pair, old_market = key.split(":")
        out[f"{exchange or old_exchange}:{pair}:{market_type or old_market}"] = weight
    return out


def build_default_strategy(conn: sqlite3.Connection | None = None) -> Strategy:
    if STRATEGY_NAME == "target_weight_v1":
        return TargetWeightStrategy(target_weights=_default_weights())
    if STRATEGY_NAME == "capm_top30_v1":
        # Top30 CAPM weights are computed offline by scripts/capm_top30_rebalance.py
        # and persisted under strategy_target_weights:capm_top30_v1. Registry loads
        # them as a static target-weight rebalancer so dashboard / auto_trader agree
        # with the live Demo portfolio instead of inventing a different strategy.
        saved_weights = db.get_config(conn, _WEIGHTS_KEY) if conn is not None else None
        weights = {k: Decimal(str(v)) for k, v in (saved_weights or {}).items()}
        return TargetWeightStrategy(target_weights=weights, max_single_order_notional=Decimal("100000"))
    if STRATEGY_NAME == "three_factor_v1":
        from strategy.three_factor_strategy import ThreeFactorStrategy

        return ThreeFactorStrategy()
    if STRATEGY_NAME == "capm_optimizer_v1":
        from strategy.capm_optimizer_strategy import CapmOptimizerStrategy

        return CapmOptimizerStrategy()
    raise ValueError(
        f"unknown STRATEGY_NAME={STRATEGY_NAME!r}; expected one of "
        "target_weight_v1, capm_top30_v1, three_factor_v1, capm_optimizer_v1"
    )


def load_strategy(conn: sqlite3.Connection) -> Strategy:
    """Get the process's live strategy and apply any SQLite param/weight overrides."""
    global _LIVE_STRATEGY, _LIVE_STRATEGY_NAME
    if _LIVE_STRATEGY is not None and _LIVE_STRATEGY_NAME == STRATEGY_NAME:
        strategy = _LIVE_STRATEGY
    else:
        strategy = build_default_strategy(conn)
        _LIVE_STRATEGY, _LIVE_STRATEGY_NAME = strategy, STRATEGY_NAME

    saved = db.get_config(conn, _CONFIG_KEY)
    if saved:
        current = strategy.get_params()
        allowed = {spec.name for spec in strategy.get_param_schema()}
        changed = {k: str(v) for k, v in saved.items() if k in allowed and str(current.get(k)) != str(v)}
        if changed:
            strategy.set_params(changed)

    # A stateless reader (e.g. the dashboard HTTP process) has no rolling price
    # history; restore the last weights persisted by auto_trader so "持仓 vs 目标"
    # still reflects the live strategy's decisions.
    if hasattr(strategy, "has_history") and not strategy.has_history():  # type: ignore[attr-defined]
        saved_weights = db.get_config(conn, _WEIGHTS_KEY)
        if saved_weights and hasattr(strategy, "set_target_weights"):
            strategy.set_target_weights(saved_weights)
    return strategy


def persist_target_weights(conn: sqlite3.Connection, strategy: Strategy) -> None:
    """Persist a stateful strategy's computed target weights for stateless readers."""
    if hasattr(strategy, "has_history") and hasattr(strategy, "target_weights"):
        db.set_config(conn, _WEIGHTS_KEY, {k: str(v) for k, v in strategy.target_weights.items()})


def save_strategy_params(conn: sqlite3.Connection, strategy: Strategy) -> None:
    params = strategy.get_params()
    db.set_config(conn, _CONFIG_KEY, {k: str(v) for k, v in params.items()})
