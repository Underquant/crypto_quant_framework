"""P6 interop: Python ``backtest/`` baseline vs Rust ``quant-backtest`` example.

The Rust engine is a separate crate (not a PyO3 module in P6), so each test builds a
scenario JSON, runs the compiled Rust example
(``rust/target/debug/examples/backtest``; built with ``cargo build`` if missing), and
compares the emitted ``BacktestResult`` against the legacy Python
``backtest.engine.BacktestEngine`` on the same candles, contract spec, costs, risk
limits and scripted orders.

Scenarios are chosen so both engines share identical semantics: candle-only event
streams, market orders, limit orders touched within the same bar (Python rejects
untouched limits instead of resting them), and default configuration that matches
Python. Rust-only extensions (resting limits, order book, latency, margin mode) are
covered by Rust tests and documented in ``docs/p6/DESIGN.md``.
"""
from __future__ import annotations

import functools
import json
import os
import subprocess
from dataclasses import dataclass, field
from decimal import Decimal
from pathlib import Path
from typing import Any, cast

from backtest.cost_model import (
    CostModel,
    FeeSchedule,
    FixedBpsSlippageModel,
    FundingSimulator,
)
from backtest.data_replay import MultiSymbolEvent
from backtest.engine import BacktestConfig, BacktestEngine
from backtest.engine import BacktestResult as PyBacktestResult
from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.market_data import Candle
from core.order import OrderSide, OrderType, TimeInForce
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from risk.dashboard_risk_gate import DashboardRiskLimits
from strategy.interfaces import (
    MarketSnapshot,
    OrderIntent,
    PortfolioSnapshot,
    Strategy,
    StrategyParamSpec,
)

BASE_MS = 1_728_000_000_000  # 2024-10-04T00:00:00Z, 8h-aligned for funding boundaries
MS_NS = 1_000_000
HOUR_MS = 3_600_000
REPO_ROOT = Path(__file__).resolve().parents[1]
RUST_MANIFEST = REPO_ROOT / "rust" / "Cargo.toml"


@dataclass(frozen=True)
class _Bar:
    """One OHLCV bar; ``open_time == close_time == BASE_MS + offset_ms``."""

    offset_ms: int
    open: str
    high: str
    low: str
    close: str
    volume: str = "100"


@dataclass(frozen=True)
class _OrderSpec:
    side: OrderSide
    order_type: OrderType
    quantity: str
    price: str | None = None
    time_in_force: TimeInForce = TimeInForce.GTC
    reduce_only: bool = False


@dataclass(frozen=True)
class _RiskSettings:
    max_order_notional: str = "2000"
    max_total_notional: str = "10000"
    daily_loss_limit: str = "1000"
    trading_halted: bool = False
    max_orders_per_decision: int = 20

    def py_limits(self) -> DashboardRiskLimits:
        return DashboardRiskLimits(
            max_order_notional=Decimal(self.max_order_notional),
            max_total_rebalance_notional=Decimal(self.max_total_notional),
            daily_loss_limit=Decimal(self.daily_loss_limit),
            trading_halted=self.trading_halted,
            max_orders_per_rebalance=self.max_orders_per_decision,
        )

    def json(self) -> dict[str, Any]:
        return {
            "max_order_notional": self.max_order_notional,
            "max_total_notional_per_decision": self.max_total_notional,
            "daily_loss_limit": self.daily_loss_limit,
            "trading_halted": self.trading_halted,
            "max_orders_per_decision": self.max_orders_per_decision,
        }


@dataclass(frozen=True)
class _Scenario:
    market_type: MarketType
    bars: list[_Bar]
    orders: dict[int, list[_OrderSpec]]
    price_step: str = "0.01"
    quantity_step: str = "0.001"
    min_notional: str = "50"
    initial_cash: str = "100000"
    maker_fee: str = "0.0002"
    taker_fee: str = "0.0005"
    slippage_bps: str = "5"
    multiplier: str = "1"
    funding_enabled: bool = False
    assumed_funding_rate: str = "0"
    funding_interval_hours: int = 8
    funding_rate_cap: str | None = None
    bars_per_year: str | None = None
    risk: _RiskSettings = field(default_factory=_RiskSettings)

    @property
    def symbol(self) -> Symbol:
        return Symbol(
            base="BTC",
            quote="USDT",
            market_type=self.market_type,
            exchange="binance",
            native_symbol="BTCUSDT",
        )

    def _symbol_json(self) -> dict[str, Any]:
        return {
            "venue": "binance",
            "base": "BTC",
            "quote": "USDT",
            "market_type": self.market_type.value,
            "native_symbol": "BTCUSDT",
        }

    def _contract_json(self) -> dict[str, Any]:
        perpetual: dict[str, Any] | None = None
        if self.market_type == MarketType.LINEAR_PERPETUAL:
            perpetual = {
                "contract_multiplier": self.multiplier,
                "default_margin_mode": "CROSS",
                "max_leverage": "20",
                "funding": {
                    "interval_hours": self.funding_interval_hours,
                    "funding_rate_cap": self.funding_rate_cap,
                },
                "maintenance_margin_rate": "0.005",
                "liquidation_fee_rate": "0.001",
                "maintenance_margin_source": "PLACEHOLDER",
            }
        return {
            "symbol": self._symbol_json(),
            "precision": {
                "price": {"step": self.price_step, "min_value": None, "max_value": None},
                "quantity": {"step": self.quantity_step, "min_value": None, "max_value": None},
                "min_notional": self.min_notional,
            },
            "is_active": True,
            "perpetual": perpetual,
        }

    def _events_json(self) -> list[dict[str, Any]]:
        events: list[dict[str, Any]] = []
        for index, bar in enumerate(self.bars):
            ts_ns = (BASE_MS + bar.offset_ms) * MS_NS
            stamps = {
                "exchange_ts_ns": ts_ns,
                "receive_ts_ns": ts_ns,
                "processing_ts_ns": ts_ns,
                "monotonic_ns": 0,
            }
            payload = {
                "Candle": {
                    "symbol": self._symbol_json(),
                    "open_time": ts_ns,
                    "close_time": ts_ns,
                    "interval": "1h",
                    "open": bar.open,
                    "high": bar.high,
                    "low": bar.low,
                    "close": bar.close,
                    "volume": bar.volume,
                    "quote_volume": None,
                    "trade_count": None,
                    "is_closed": True,
                }
            }
            events.append(
                {
                    "schema_version": 1,
                    "sequence": index + 1,
                    "timestamps": stamps,
                    "payload": payload,
                }
            )
        return events

    def events_jsonl(self) -> str:
        lines = [json.dumps(event, separators=(",", ":")) for event in self._events_json()]
        return "\n".join(lines) + "\n"

    def rust_json(self) -> dict[str, Any]:
        orders: dict[str, list[dict[str, Any]]] = {}
        for index in sorted(self.orders):
            orders[str(index)] = [
                {
                    "symbol": self._symbol_json(),
                    "side": order.side.value,
                    "order_type": order.order_type.value,
                    "quantity": order.quantity,
                    "price": order.price,
                    "time_in_force": order.time_in_force.value,
                    "reduce_only": order.reduce_only,
                    "pair_id": None,
                    "client_order_id": None,
                }
                for order in self.orders[index]
            ]
        config = {
            "initial_cash": self.initial_cash,
            "quote_asset": "USDT",
            "accounting": "cash",
            "fee_schedule": {
                "maker_fee_rate": self.maker_fee,
                "taker_fee_rate": self.taker_fee,
            },
            "slippage": {"fallback_slippage_bps": self.slippage_bps},
            "latency_ms": 0,
            "venue_latency_ms": {},
            "symbol_latency_ms": {},
            "venue_clock_offset_ns": {},
            "order_ttl_ms": None,
            "funding_enabled": self.funding_enabled,
            "assumed_funding_rate": self.assumed_funding_rate,
            "risk_limits": self.risk.json(),
            "leverage": "1",
            "min_delta_quantity": "0",
            "allow_candle_range_fills": True,
            "bars_per_year": self.bars_per_year,
            "risk_free_rate_per_bar": "0",
            "sequence_policy": "BINANCE_USDM",
            "symbol_sequence_policies": {},
        }
        return {
            "config": config,
            "contracts": [self._contract_json()],
            "strategy": {"kind": "scripted_orders", "orders": orders},
            "events": self._events_json(),
        }

    def _py_contract(self, symbol: Symbol) -> ContractSpec:
        precision = PrecisionSpec(
            price=PrecisionRule(step=Decimal(self.price_step)),
            quantity=PrecisionRule(step=Decimal(self.quantity_step)),
            min_notional=Decimal(self.min_notional),
        )
        perpetual: PerpetualDetails | None = None
        if self.market_type == MarketType.LINEAR_PERPETUAL:
            perpetual = PerpetualDetails(
                contract_multiplier=Decimal(self.multiplier),
                default_margin_mode=MarginMode.CROSS,
                max_leverage=Decimal(20),
                funding=FundingSchedule(
                    interval_hours=self.funding_interval_hours,
                    funding_rate_cap=Decimal(self.funding_rate_cap)
                    if self.funding_rate_cap is not None
                    else None,
                ),
                maintenance_margin_rate=Decimal("0.005"),
                liquidation_fee_rate=Decimal("0.001"),
            )
        return ContractSpec(symbol=symbol, precision=precision, is_active=True, perpetual=perpetual)

    def run_python(self) -> PyBacktestResult:
        symbol = self.symbol
        candles = [_py_candle(symbol, bar) for bar in self.bars]
        events = [MultiSymbolEvent(symbol=symbol, candle=candle) for candle in candles]
        config = BacktestConfig(
            exchange=symbol.exchange,
            initial_cash=Decimal(self.initial_cash),
            cost_model=CostModel(
                fee_schedule=FeeSchedule(
                    maker_fee_rate=Decimal(self.maker_fee),
                    taker_fee_rate=Decimal(self.taker_fee),
                ),
                slippage_model=FixedBpsSlippageModel(slippage_bps=Decimal(self.slippage_bps)),
            ),
            funding_enabled=self.funding_enabled,
            funding_simulator=FundingSimulator(
                assumed_funding_rate=Decimal(self.assumed_funding_rate)
            ),
            risk_limits=self.risk.py_limits(),
            bars_per_year=Decimal(self.bars_per_year) if self.bars_per_year is not None else None,
        )
        strategy = _ScriptedOrderStrategy(symbol=symbol, orders_by_index=self.orders)
        return BacktestEngine(config=config).run(
            strategy,
            contract_specs={symbol.canonical: self._py_contract(symbol)},
            events=events,
        )


def _py_candle(symbol: Symbol, bar: _Bar) -> Candle:
    timestamp = Timestamp.from_ms(BASE_MS + bar.offset_ms)
    return Candle(
        symbol=symbol,
        open_time=timestamp,
        close_time=timestamp,
        interval="1h",
        open=Decimal(bar.open),
        high=Decimal(bar.high),
        low=Decimal(bar.low),
        close=Decimal(bar.close),
        volume=Decimal(bar.volume),
        is_closed=True,
    )


def _py_intent(symbol: Symbol, order: _OrderSpec) -> OrderIntent:
    return OrderIntent(
        symbol=symbol,
        side=order.side,
        order_type=order.order_type,
        quantity=Decimal(order.quantity),
        price=Decimal(order.price) if order.price is not None else None,
        time_in_force=order.time_in_force,
        reduce_only=order.reduce_only,
    )


@dataclass
class _ScriptedOrderStrategy(Strategy):
    """Mirrors Rust ``ScriptedOrderStrategy``: invocation index -> order requests."""

    symbol: Symbol
    orders_by_index: dict[int, list[_OrderSpec]]
    _index: int = field(default=0, init=False)

    def on_market_data(
        self, market: MarketSnapshot, portfolio: PortfolioSnapshot
    ) -> list[OrderIntent]:
        orders = self.orders_by_index.get(self._index, [])
        self._index += 1
        return [_py_intent(self.symbol, order) for order in orders]

    def get_param_schema(self) -> list[StrategyParamSpec]:
        return []

    def get_params(self) -> dict[str, Decimal | int | bool | str]:
        return {}

    def set_params(self, params: dict[str, Decimal | int | bool | str]) -> None:
        return None


@functools.lru_cache(maxsize=1)
def _rust_example_binary() -> Path:
    """Build (incrementally) and locate the Rust backtest example binary."""
    env = os.environ.copy()
    cargo_bin = Path.home() / ".cargo" / "bin"
    env["PATH"] = f"{cargo_bin}{os.pathsep}{env.get('PATH', '')}"
    subprocess.run(
        [
            "cargo",
            "build",
            "--manifest-path",
            str(RUST_MANIFEST),
            "-p",
            "quant-backtest",
            "--no-default-features",
            "--example",
            "backtest",
        ],
        check=True,
        cwd=REPO_ROOT,
        env=env,
        capture_output=True,
        text=True,
    )
    binary = REPO_ROOT / "rust" / "target" / "debug" / "examples" / "backtest"
    assert binary.is_file(), f"expected Rust example binary at {binary}"
    return binary


def _run_rust_scenario(
    scenario: dict[str, Any],
    workdir: Path,
    *,
    events_jsonl: str | None = None,
    expect_hash: str | None = None,
) -> dict[str, Any]:
    workdir.mkdir(parents=True, exist_ok=True)
    scenario_path = workdir / "scenario.json"
    result_path = workdir / "result.json"
    scenario_path.write_text(json.dumps(scenario), encoding="utf-8")
    command = [
        str(_rust_example_binary()),
        "--scenario",
        str(scenario_path),
        "--output",
        str(result_path),
    ]
    if events_jsonl is not None:
        events_path = workdir / "events.jsonl"
        events_path.write_text(events_jsonl, encoding="utf-8")
        command.extend(["--events", str(events_path)])
    if expect_hash is not None:
        command.extend(["--expect-hash", expect_hash])
    subprocess.run(command, check=True, cwd=REPO_ROOT, capture_output=True, text=True)
    return cast("dict[str, Any]", json.loads(result_path.read_text(encoding="utf-8")))


def _decimal(value: object) -> Decimal:
    return Decimal(str(value))


def _optional_decimal(value: Any) -> Decimal | None:
    return None if value is None else Decimal(str(value))


def _rust_positions(result: dict[str, Any]) -> dict[str, dict[str, Any]]:
    positions: dict[str, dict[str, Any]] = {}
    for position in result["final_positions"]:
        symbol = position["symbol"]
        canonical = (
            f"{symbol['venue']}:{symbol['base']}/{symbol['quote']}:{symbol['market_type']}"
        )
        positions[canonical] = cast("dict[str, Any]", position)
    return positions


def _assert_relative_close(actual: Decimal, expected: Decimal, tolerance: Decimal) -> None:
    allowed = max(tolerance, abs(expected) * tolerance)
    assert abs(actual - expected) <= allowed, f"{actual} != {expected} (tolerance {tolerance})"


def _assert_parity(result: dict[str, Any], py_result: PyBacktestResult) -> None:
    """Assert the Rust result matches the Python baseline field by field.

    Cash, equity, every fill, every final position, the timestamps of the equity
    curve, trade counts and win rate must match exactly. Three ratio metrics are
    compared with a tight relative tolerance because they are rounded Decimal
    divisions: ``rust_decimal`` and Python's 28-digit ``Decimal`` context can differ
    in the last 1-4 decimal digits (observed relative error <= 1e-25). ``sharpe_ratio``
    additionally passes through f64: Python converts the exact Decimal return to float
    before subtracting, while Rust subtracts two floats, so the results can differ by
    a few float ulps (observed relative error <= 1e-12); both are compared at 1e-9.
    """
    ratio_tolerance = Decimal("1e-20")
    sharpe_tolerance = Decimal("1e-9")
    assert _decimal(result["final_cash"]) == py_result.final_cash
    assert _decimal(result["final_equity"]) == py_result.equity_curve[-1][1]

    rust_curve = [
        (int(point["ts_ns"]) // MS_NS, _decimal(point["equity"]))
        for point in result["equity_curve"]
    ]
    py_curve = [(timestamp.epoch_ms, equity) for timestamp, equity in py_result.equity_curve]
    assert rust_curve == py_curve

    rust_fills = cast("list[dict[str, Any]]", result["fills"])
    py_fills = [fill for fill in py_result.fills if not fill.rejected]
    assert len(rust_fills) == len(py_fills)
    for rust_fill, py_fill in zip(rust_fills, py_fills, strict=True):
        assert rust_fill["kind"] == ("funding" if py_fill.is_funding else "trade")
        assert int(rust_fill["ts_ns"]) // MS_NS == py_fill.timestamp.epoch_ms
        assert rust_fill["side"] == (py_fill.side.value if py_fill.side is not None else None)
        assert _decimal(rust_fill["quantity"]) == py_fill.quantity
        assert _decimal(rust_fill["price"]) == py_fill.price
        assert _decimal(rust_fill["fee"]) == py_fill.fee
        assert _decimal(rust_fill["realized_pnl"]) == py_fill.realized_pnl
        assert bool(rust_fill["is_maker"]) == py_fill.is_maker

    rust_positions = _rust_positions(result)
    assert set(rust_positions) == set(py_result.final_positions)
    for canonical, py_position in py_result.final_positions.items():
        rust_position = rust_positions[canonical]
        assert _decimal(rust_position["quantity"]) == py_position.quantity
        assert _decimal(rust_position["entry_price"]) == py_position.entry_price
        assert _decimal(rust_position["realized_pnl"]) == py_position.realized_pnl
        assert _decimal(rust_position["unrealized_pnl"]) == py_position.unrealized_pnl

    rust_metrics = result["metrics"]
    py_metrics = py_result.metrics
    _assert_relative_close(
        _decimal(rust_metrics["total_return_pct"]), py_metrics.total_return_pct, ratio_tolerance
    )
    _assert_relative_close(
        _decimal(rust_metrics["max_drawdown_pct"]), py_metrics.max_drawdown_pct, ratio_tolerance
    )
    assert _optional_decimal(rust_metrics["win_rate_pct"]) == py_metrics.win_rate_pct
    if py_metrics.profit_factor is None:
        assert rust_metrics["profit_factor"] is None
    else:
        assert rust_metrics["profit_factor"] is not None
        _assert_relative_close(
            _decimal(rust_metrics["profit_factor"]), py_metrics.profit_factor, ratio_tolerance
        )
    assert int(rust_metrics["num_trades"]) == py_metrics.num_trades
    assert int(rust_metrics["num_bars"]) == py_metrics.num_bars
    if py_metrics.sharpe_ratio is None:
        assert rust_metrics["sharpe_ratio"] is None
    else:
        assert rust_metrics["sharpe_ratio"] is not None
        _assert_relative_close(
            _decimal(rust_metrics["sharpe_ratio"]), py_metrics.sharpe_ratio, sharpe_tolerance
        )


def _scenario_spot_execution() -> _Scenario:
    """Spot cash ledger covering rounding, maker/taker, reduce-only and risk rejects."""
    buy = OrderSide.BUY
    sell = OrderSide.SELL
    bars = [
        _Bar(0, "100", "101", "99", "100"),
        _Bar(1 * HOUR_MS, "110", "115", "105", "110"),
        _Bar(2 * HOUR_MS, "100", "101", "99", "100"),
        _Bar(3 * HOUR_MS, "99", "101", "95", "98"),
        _Bar(4 * HOUR_MS, "95", "96", "94", "95"),
        _Bar(5 * HOUR_MS, "100", "101", "99", "100"),
        _Bar(6 * HOUR_MS, "100", "101", "99", "100"),
        _Bar(7 * HOUR_MS, "100", "101", "99", "100"),
        _Bar(8 * HOUR_MS, "100", "101", "99", "100"),
        _Bar(9 * HOUR_MS, "105", "110", "100", "105"),
    ]
    orders: dict[int, list[_OrderSpec]] = {
        # Market buy with 5 bps slippage; taker fee.
        0: [_OrderSpec(buy, OrderType.MARKET, "1")],
        # Sell limit rounds up 110.001 -> 110.01 and is touched by the bar range.
        1: [_OrderSpec(sell, OrderType.LIMIT, "1", price="110.001")],
        # Buy limit 93 is never touched: Python rejects it, Rust rests then cancels.
        2: [_OrderSpec(buy, OrderType.LIMIT, "1", price="93")],
        # Buy limit 96 is touched this bar; maker fill at the limit price.
        3: [_OrderSpec(buy, OrderType.LIMIT, "1", price="96")],
        # Reduce-only sell of 2 clamps to the 1-unit long and closes it.
        4: [_OrderSpec(sell, OrderType.MARKET, "2", reduce_only=True)],
        # Reduce-only on a flat book is rejected.
        5: [_OrderSpec(sell, OrderType.MARKET, "1", reduce_only=True)],
        # Quantity below the 0.001 step rounds to zero and is rejected.
        6: [_OrderSpec(buy, OrderType.MARKET, "0.0004")],
        # 0.2 * 100 = 20 < min_notional 50: rejected.
        7: [_OrderSpec(buy, OrderType.MARKET, "0.2")],
        # 3 * 100 = 300 > max_order_notional 200: rejected by the risk gate.
        8: [_OrderSpec(buy, OrderType.MARKET, "3")],
        # Sell limit rounds up 105.004 -> 105.01 and opens a 0.5 short (maker).
        9: [_OrderSpec(sell, OrderType.LIMIT, "0.5", price="105.004")],
    }
    return _Scenario(
        market_type=MarketType.SPOT,
        bars=bars,
        orders=orders,
        min_notional="50",
        bars_per_year="8760",
        risk=_RiskSettings(max_order_notional="200"),
    )


def _scenario_perpetual_funding() -> _Scenario:
    """Perpetual with multiplier 10, UTC-aligned assumed funding and a long->short flip."""
    buy = OrderSide.BUY
    sell = OrderSide.SELL
    bars = [
        _Bar(0, "100", "100", "100", "100"),
        _Bar(1 * HOUR_MS, "100", "100", "100", "100"),
        # Crosses the 08:00 UTC funding boundary; mark is this bar's close 105.
        _Bar(9 * HOUR_MS, "100", "106", "100", "105"),
        # Crosses the 16:00 UTC boundary; short position receives funding at mark 110.
        _Bar(17 * HOUR_MS, "108", "112", "107", "110"),
        # Crosses the 24:00 UTC boundary while flat: no funding fill.
        _Bar(25 * HOUR_MS, "108", "108", "108", "108"),
    ]
    orders: dict[int, list[_OrderSpec]] = {
        0: [_OrderSpec(buy, OrderType.MARKET, "2")],
        # Sell limit 105.003 rounds up to 105.01, touched by [100, 106]; flips 2 long
        # into 1 short as maker.
        2: [_OrderSpec(sell, OrderType.LIMIT, "3", price="105.003")],
        # Reduce-only buy of 1 closes the short at market.
        3: [_OrderSpec(buy, OrderType.MARKET, "1", reduce_only=True)],
    }
    return _Scenario(
        market_type=MarketType.LINEAR_PERPETUAL,
        bars=bars,
        orders=orders,
        min_notional="1",
        multiplier="10",
        funding_enabled=True,
        assumed_funding_rate="0.0001",
        funding_interval_hours=8,
        funding_rate_cap="0.0005",
        bars_per_year="8760",
    )


def _scenario_daily_loss() -> _Scenario:
    """A 10% unrealized loss trips a 5-quote daily-loss rail on the second buy."""
    buy = OrderSide.BUY
    bars = [
        _Bar(0, "100", "100", "100", "100"),
        _Bar(HOUR_MS, "90", "90", "90", "90"),
        _Bar(2 * HOUR_MS, "90", "90", "90", "90"),
    ]
    return _Scenario(
        market_type=MarketType.SPOT,
        bars=bars,
        orders={
            0: [_OrderSpec(buy, OrderType.MARKET, "1")],
            2: [_OrderSpec(buy, OrderType.MARKET, "1")],
        },
        min_notional="1",
        initial_cash="10000",
        maker_fee="0",
        taker_fee="0",
        slippage_bps="0",
        risk=_RiskSettings(daily_loss_limit="5"),
    )


def _scenario_halted() -> _Scenario:
    """Kill switch enabled: every order is rejected by both engines."""
    return _Scenario(
        market_type=MarketType.SPOT,
        bars=[_Bar(0, "100", "100", "100", "100")],
        orders={0: [_OrderSpec(OrderSide.BUY, OrderType.MARKET, "1")]},
        min_notional="1",
        initial_cash="10000",
        maker_fee="0",
        taker_fee="0",
        slippage_bps="0",
        risk=_RiskSettings(trading_halted=True),
    )


def test_spot_cash_execution_and_metrics_match_python_baseline(tmp_path: Path) -> None:
    scenario = _scenario_spot_execution()
    result = _run_rust_scenario(scenario.rust_json(), tmp_path)
    py_result = scenario.run_python()

    _assert_parity(result, py_result)
    assert result["events_processed"] == 10
    assert result["strategy_invocations"] == 10

    orders = cast("list[dict[str, Any]]", result["orders"])
    assert [order["status"] for order in orders] == [
        "FILLED",
        "FILLED",
        "CANCELED",
        "FILLED",
        "FILLED",
        "REJECTED",
        "REJECTED",
        "REJECTED",
        "REJECTED",
        "FILLED",
    ]
    assert [order["reject_reason"] for order in orders if order["status"] == "REJECTED"] == [
        "reduce_only",
        "quantity_rounds_to_zero",
        "min_notional",
        "max_order_notional",
    ]
    assert [order["cancel_reason"] for order in orders if order["status"] == "CANCELED"] == [
        "backtest_end"
    ]
    # Python records the untouched limit as a rejected fill instead of resting it.
    py_rejected = [fill for fill in py_result.fills if fill.rejected]
    assert len(py_rejected) == 5
    assert any("not touched" in (fill.rejection_reason or "") for fill in py_rejected)
    assert py_result.metrics.num_trades == 2
    assert py_result.metrics.win_rate_pct == Decimal(50)
    assert _decimal(result["metrics"]["win_rate_pct"]) == Decimal(50)

    # The JSONL event path plus --expect-hash reproduces a bit-identical result.
    rerun = _run_rust_scenario(
        scenario.rust_json(),
        tmp_path / "jsonl",
        events_jsonl=scenario.events_jsonl(),
        expect_hash=str(result["replay_hash"]),
    )
    assert rerun == result


def test_perpetual_funding_multiplier_flip_and_metrics_match_python_baseline(
    tmp_path: Path,
) -> None:
    scenario = _scenario_perpetual_funding()
    result = _run_rust_scenario(scenario.rust_json(), tmp_path)
    py_result = scenario.run_python()

    _assert_parity(result, py_result)
    fills = cast("list[dict[str, Any]]", result["fills"])
    assert [fill["kind"] for fill in fills] == ["trade", "funding", "trade", "funding", "trade"]
    funding_fills = [fill for fill in fills if fill["kind"] == "funding"]
    assert [_decimal(fill["realized_pnl"]) for fill in funding_fills] == [
        Decimal("-0.21"),
        Decimal("0.11"),
    ]
    assert [_decimal(fill["quantity"]) for fill in funding_fills] == [
        Decimal(2),
        Decimal(1),
    ]
    assert [int(fill["ts_ns"]) // MS_NS for fill in funding_fills] == [
        BASE_MS + 8 * HOUR_MS,
        BASE_MS + 16 * HOUR_MS,
    ]
    assert _decimal(result["metrics"]["total_funding_pnl"]) == Decimal("-0.1")
    assert _decimal(result["metrics"]["win_rate_pct"]) == Decimal(50)
    assert py_result.metrics.num_trades == 2


def test_daily_loss_rail_matches_python_baseline(tmp_path: Path) -> None:
    scenario = _scenario_daily_loss()
    result = _run_rust_scenario(scenario.rust_json(), tmp_path)
    py_result = scenario.run_python()

    _assert_parity(result, py_result)
    orders = cast("list[dict[str, Any]]", result["orders"])
    assert [order["status"] for order in orders] == ["FILLED", "REJECTED"]
    assert orders[1]["reject_reason"] == "daily_loss_limit"
    assert py_result.final_cash == Decimal(9900)
    assert _decimal(result["final_cash"]) == Decimal(9900)
    assert _decimal(result["final_equity"]) == Decimal(9990)
    py_rejected = [fill for fill in py_result.fills if fill.rejected]
    assert len(py_rejected) == 1
    assert "当日盈亏" in (py_rejected[0].rejection_reason or "")
    assert py_result.metrics.num_trades == 0
    assert py_result.metrics.win_rate_pct is None
    assert result["metrics"]["win_rate_pct"] is None


def test_kill_switch_rejects_orders_in_both_engines(tmp_path: Path) -> None:
    scenario = _scenario_halted()
    result = _run_rust_scenario(scenario.rust_json(), tmp_path)
    py_result = scenario.run_python()

    assert _decimal(result["final_cash"]) == py_result.final_cash == Decimal(10000)
    assert result["fills"] == []
    orders = cast("list[dict[str, Any]]", result["orders"])
    assert len(orders) == 1
    assert orders[0]["status"] == "REJECTED"
    assert orders[0]["reject_reason"] == "trading_halted"
    py_rejected = [fill for fill in py_result.fills if fill.rejected]
    assert len(py_rejected) == 1
    assert "kill switch" in (py_rejected[0].rejection_reason or "")
    rust_curve = [
        (int(point["ts_ns"]) // MS_NS, _decimal(point["equity"]))
        for point in result["equity_curve"]
    ]
    py_curve = [(timestamp.epoch_ms, equity) for timestamp, equity in py_result.equity_curve]
    assert rust_curve == py_curve
