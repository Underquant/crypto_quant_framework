"""Unit tests for the two ported cross-sectional strategies and their registry wiring.

Deterministic synthetic price paths only -- no network, no exchange credentials.
"""
from __future__ import annotations

from decimal import Decimal

import pytest

from core.balance import Balance
from core.market_data import Candle
from core.order import OrderSide
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from strategy.capm_optimizer_strategy import CapmOptimizerStrategy
from strategy.interfaces import MarketSnapshot, PortfolioSnapshot, TargetPosition
from strategy.three_factor_strategy import ThreeFactorStrategy


def _sym(base: str, market_type: MarketType = MarketType.LINEAR_PERPETUAL) -> Symbol:
    return Symbol(base=base, quote="USDT", market_type=market_type, exchange="bybit", native_symbol=f"{base}USDT")


def _candle(symbol: Symbol, index: int, price: float) -> Candle:
    ts = Timestamp.from_ms(1_700_000_000_000 + index * 3_600_000)
    p = Decimal(str(round(price, 8)))
    return Candle(
        symbol=symbol, open_time=ts, close_time=ts, interval="1h",
        open=p, high=p, low=p, close=p, volume=Decimal("100"), is_closed=True,
    )


def _portfolio(equity: str = "10000", positions: tuple[Position, ...] = ()) -> PortfolioSnapshot:
    return PortfolioSnapshot(
        positions=positions,
        balances=(Balance(asset="USDT", free=Decimal(equity), locked=Decimal("0"), updated_at=Timestamp.now()),),
    )


def _feed(strategy, symbols, prices_by_symbol, portfolio, *, bars: int, step_seconds: float = 3600.0) -> None:
    """Feed aligned candles symbol-by-symbol, mimicking auto_trader's per-symbol loop."""
    t0 = 1_700_000_000_000
    for i in range(bars):
        ts = t0 + int(i * step_seconds * 1000)
        for sym in symbols:
            p = prices_by_symbol[sym.canonical][i]
            candle = _candle(sym, i, p)
            candle = Candle(
                symbol=candle.symbol, open_time=Timestamp.from_ms(ts), close_time=Timestamp.from_ms(ts),
                interval=candle.interval, open=candle.open, high=candle.high, low=candle.low,
                close=candle.close, volume=candle.volume, is_closed=True,
            )
            strategy.on_market_data(
                MarketSnapshot(symbol=sym, latest_candle=candle, latest_tick=None, latest_orderbook=None),
                portfolio,
            )


def _prices(bases, count, *, drift=0.001, wave=0.004, market_type: MarketType = MarketType.LINEAR_PERPETUAL):
    out = {}
    for j, b in enumerate(bases):
        base_p = 100.0 * (1 + 0.1 * j)
        out[f"bybit:{b}/USDT:{market_type.value}"] = [
            base_p * (1 + drift * (i + 1) + wave * ((i / 7.0 + j * 0.8) % (2 * 3.14159)))
            for i in range(count)
        ]
    return out


# ---------------------------------------------------------------------------
# Three-factor strategy
# ---------------------------------------------------------------------------


def test_three_factor_insufficient_history_stays_flat() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA"]
    syms = [_sym(b) for b in bases]
    s = ThreeFactorStrategy([x.canonical for x in syms], lookback_bars=30, min_history_bars=20, rebalance_interval_seconds=1)
    _feed(s, syms, _prices(bases, 10), _portfolio(), bars=10)
    assert s.last_reason == "insufficient_history"
    assert all(v == 0 for v in s.target_weights.values())


def test_three_factor_dollar_neutral_gross_cap_single_cap_and_positive_targets() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA", "XRP", "DOGE"]
    syms = [_sym(b) for b in bases]
    keys = [x.canonical for x in syms]
    mcaps = {k: 1e12 / (2**i) for i, k in enumerate(keys)}
    s = ThreeFactorStrategy(
        keys, market_caps=mcaps, lookback_bars=30, min_history_bars=15,
        rebalance_interval_seconds=1, max_gross_leverage=2.0, max_single_weight=0.4,
    )
    _feed(s, syms, _prices(bases, 60), _portfolio(), bars=60)
    assert s.last_reason == "recomputed"
    ws = {k: float(v) for k, v in s.target_weights.items()}
    assert sum(abs(v) for v in ws.values()) == pytest.approx(2.0, abs=1e-4)
    assert sum(ws.values()) == pytest.approx(0.0, abs=1e-4)
    assert max(abs(v) for v in ws.values()) <= 0.4 + 1e-4
    assert any(v > 0 for v in ws.values()) and any(v < 0 for v in ws.values())
    # The beta factor is genuinely per-asset now (not a constant offset).
    assert len(set(round(v, 6) for v in s.last_scores.values())) == len(keys)


def test_three_factor_size_factor_disabled_without_distinct_market_caps() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA", "XRP", "DOGE"]
    syms = [_sym(b) for b in bases]
    s = ThreeFactorStrategy([x.canonical for x in syms], lookback_bars=25, min_history_bars=15, rebalance_interval_seconds=1)
    _feed(s, syms, _prices(bases, 45), _portfolio(), bars=45)
    assert s.last_reason == "recomputed"  # no silent 1e9 fallback crash
    assert sum(abs(float(v)) for v in s.target_weights.values()) == pytest.approx(2.0, abs=1e-4)


def test_three_factor_stop_loss_uses_real_entry_price() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA"]
    syms = [_sym(b) for b in bases]
    keys = [x.canonical for x in syms]
    s = ThreeFactorStrategy(keys, lookback_bars=25, min_history_bars=15, rebalance_interval_seconds=1, stop_loss_pct=0.05)
    _feed(s, syms, _prices(bases, 45), _portfolio(), bars=45)
    assert s.target_weights[keys[0]] != 0

    # Existing long position entered at 200 while mark drops to 100 -> -50% -> stop out.
    pos = Position(
        symbol=syms[0], side=PositionSide.LONG, quantity=Decimal("1"),
        entry_price=Decimal("200"), updated_at=Timestamp.now(), unrealized_pnl=Decimal("-100"),
    )
    candle = _candle(syms[0], 100, 100.0)
    out = s.on_market_data(
        MarketSnapshot(symbol=syms[0], latest_candle=candle, latest_tick=None, latest_orderbook=None),
        _portfolio(positions=(pos,)),
    )
    assert len(out) == 1 and isinstance(out[0], TargetPosition)
    assert out[0].target_quantity == 0
    assert s.target_weights[keys[0]] == 0


def test_three_factor_spot_clamps_short_targets_to_zero() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA"]
    syms = [_sym(b, MarketType.SPOT) for b in bases]
    keys = [x.canonical for x in syms]
    s = ThreeFactorStrategy(keys, lookback_bars=25, min_history_bars=15, rebalance_interval_seconds=1)
    prices = _prices(bases, 45, market_type=MarketType.SPOT)
    _feed(s, syms, prices, _portfolio(), bars=45)
    assert any(float(v) < 0 for v in s.target_weights.values())  # model still proposes shorts
    for sym in syms:
        candle = _candle(sym, 100, prices[sym.canonical][-1])
        out = s.on_market_data(
            MarketSnapshot(symbol=sym, latest_candle=candle, latest_tick=None, latest_orderbook=None), _portfolio()
        )
        assert isinstance(out[0], TargetPosition)
        assert out[0].target_quantity >= 0  # execution-layer spot guard


# ---------------------------------------------------------------------------
# CAPM optimizer strategy
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("method", ["min_variance", "max_sharpe"])
def test_capm_optimizer_constraints_and_diagnostics(method: str) -> None:
    bases = ["BTC", "ETH", "SOL", "ADA", "XRP", "DOGE"]
    syms = [_sym(b) for b in bases]
    s = CapmOptimizerStrategy(
        [x.canonical for x in syms], method=method, lookback_bars=60, min_history_bars=30,
        rebalance_interval_seconds=1, max_gross_leverage=1.0, max_single_weight=0.25,
        net_exposure_target=0.0, weight_damping=0.0, min_weight_drift=0.0,
    )
    _feed(s, syms, _prices(bases, 80), _portfolio(), bars=80)
    assert s.last_reason == "recomputed"
    ws = {k: float(v) for k, v in s.target_weights.items()}
    assert sum(abs(v) for v in ws.values()) == pytest.approx(1.0, abs=1e-2)
    assert sum(ws.values()) == pytest.approx(0.0, abs=1e-2)
    assert max(abs(v) for v in ws.values()) <= 0.25 + 1e-3
    assert s.last_diagnostics["n_obs"] >= 30
    assert s.last_diagnostics["risk_free_periodic"] == pytest.approx(0.04 / (24 * 365))


def test_capm_optimizer_refuses_tiny_sample() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA"]
    syms = [_sym(b) for b in bases]
    s = CapmOptimizerStrategy([x.canonical for x in syms], lookback_bars=60, min_history_bars=30, rebalance_interval_seconds=1)
    _feed(s, syms, _prices(bases, 12), _portfolio(), bars=12)
    assert s.last_reason == "insufficient_history"
    assert all(v == 0 for v in s.target_weights.values())


def test_capm_optimizer_spot_clamps_shorts() -> None:
    bases = ["BTC", "ETH", "SOL", "ADA"]
    syms = [_sym(b, MarketType.SPOT) for b in bases]
    s = CapmOptimizerStrategy([x.canonical for x in syms], lookback_bars=40, min_history_bars=25, rebalance_interval_seconds=1)
    prices = _prices(bases, 55, market_type=MarketType.SPOT)
    _feed(s, syms, prices, _portfolio(), bars=55)
    assert any(float(v) < 0 for v in s.target_weights.values())  # long/short model proposed shorts
    portfolio = _portfolio()
    for sym in syms:
        candle = _candle(sym, 100, prices[sym.canonical][-1])
        out = s.on_market_data(
            MarketSnapshot(symbol=sym, latest_candle=candle, latest_tick=None, latest_orderbook=None), portfolio
        )
        assert isinstance(out[0], TargetPosition)
        assert out[0].target_quantity >= 0


# ---------------------------------------------------------------------------
# Parameter schema & registry selection
# ---------------------------------------------------------------------------


@pytest.mark.parametrize("cls", [ThreeFactorStrategy, CapmOptimizerStrategy])
def test_ported_strategy_param_schema_matches_get_set_params(cls) -> None:
    bases = ["BTC", "ETH", "SOL", "ADA"]
    s = cls([f"bybit:{b}/USDT:LINEAR_PERPETUAL" for b in bases])
    schema = {spec.name: spec for spec in s.get_param_schema()}
    params = s.get_params()
    assert set(schema) == set(params)
    updates = {
        name: (spec.default if spec.value_type != "int" else int(spec.default))
        for name, spec in schema.items()
    }
    s.set_params(updates)
    actual = s.get_params()
    for name, spec in schema.items():
        if spec.value_type == "decimal":
            assert Decimal(str(actual[name])) == Decimal(str(updates[name])), name
        else:
            assert str(actual[name]) == str(updates[name]), name


@pytest.mark.parametrize(
    ("name", "expected_cls"),
    [
        ("target_weight_v1", "strategy.target_weight_strategy.TargetWeightStrategy"),
        ("three_factor_v1", "strategy.three_factor_strategy.ThreeFactorStrategy"),
        ("capm_optimizer_v1", "strategy.capm_optimizer_strategy.CapmOptimizerStrategy"),
    ],
)
def test_strategy_registry_selects_by_env(monkeypatch: pytest.MonkeyPatch, name: str, expected_cls: str) -> None:
    import web_dashboard.backend.strategy_registry as reg

    # Patch module attributes instead of importlib.reload(): reload mutates the
    # shared module object seen by other tests (STRATEGY_NAME would leak).
    monkeypatch.setattr(reg, "STRATEGY_NAME", name)
    monkeypatch.setattr(reg, "_CONFIG_KEY", f"strategy_params:{name}")
    monkeypatch.setattr(reg, "_WEIGHTS_KEY", f"strategy_target_weights:{name}")
    strategy = reg.build_default_strategy()
    assert f"{type(strategy).__module__}.{type(strategy).__name__}" == expected_cls
