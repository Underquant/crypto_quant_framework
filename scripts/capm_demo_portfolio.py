#!/usr/bin/env python3
"""Build and place a Bybit Demo perpetual portfolio from CapmOptimizerStrategy.

Safety contract
---------------
* Credentials are loaded from local ``.env.bybit`` only; they are never
  printed, echoed, logged, or sent anywhere except the signed request to
  ``https://api-demo.bybit.com``.
* ``BYBIT_DEMO=true`` is forced and the resolved config is asserted to be the
  demo endpoint before any private request. Mainnet/testnet are unreachable.
* Default mode is DRY RUN. Pass ``--execute`` to actually place market orders.

Usage
-----
    .venv/bin/python scripts/capm_demo_portfolio.py --dry-run
    .venv/bin/python scripts/capm_demo_portfolio.py --execute
    .venv/bin/python scripts/capm_demo_portfolio.py --dry-run --method max_sharpe \
        --gross 0.5 --net 0.5
"""
from __future__ import annotations

import argparse
import asyncio
import os
import sys
import time
from decimal import Decimal, ROUND_DOWN
from pathlib import Path

import aiohttp
import httpx

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from adapters.bybit.auth import BybitHmacAuth  # noqa: E402
from adapters.bybit.config import BybitConfig  # noqa: E402
from adapters.bybit.rest_client import BybitRestClient  # noqa: E402
from adapters.bybit.trading import BybitLinearTrading  # noqa: E402
from core.balance import Balance  # noqa: E402
from core.market_data import Candle  # noqa: E402
from core.order import OrderSide, OrderStatus, OrderType  # noqa: E402
from core.position import Position, PositionSide  # noqa: E402
from core.symbol import MarketType, Symbol  # noqa: E402
from core.timestamp import Timestamp  # noqa: E402
from strategy.capm_optimizer_strategy import CapmOptimizerStrategy  # noqa: E402
from strategy.interfaces import MarketSnapshot, PortfolioSnapshot  # noqa: E402
from strategy.three_factor_strategy import DEFAULT_BASES  # noqa: E402

BINANCE_KLINES = "https://api.binance.com/api/v3/klines"
DEFAULT_PROXY = "http://127.0.0.1:3067"
Q8 = Decimal("0.00000001")


def load_local_env() -> None:
    env_file = ROOT / ".env.bybit"
    if not env_file.exists():
        raise SystemExit(f"missing {env_file}")
    for line in env_file.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, value = line.split("=", 1)
        key = key.strip()
        value = value.strip().strip('"').strip("'")
        os.environ[key] = value
    os.environ["BYBIT_DEMO"] = "true"
    os.environ["BYBIT_TESTNET"] = "true"
    os.environ["BYBIT_USE_MAINNET"] = "false"
    if not os.environ.get("BYBIT_API_KEY") or not os.environ.get("BYBIT_API_SECRET"):
        raise SystemExit("BYBIT_API_KEY / BYBIT_API_SECRET not set in .env.bybit")


def bybit_symbols(bases: tuple[str, ...]) -> dict[str, Symbol]:
    return {
        base: Symbol(
            base=base,
            quote="USDT",
            market_type=MarketType.LINEAR_PERPETUAL,
            exchange="bybit",
            native_symbol=f"{base}USDT",
        )
        for base in bases
    }


def fetch_klines(symbol: Symbol, interval: str, limit: int, *, min_rows: int = 30) -> list[list]:
    pair = symbol.native_symbol
    resp = httpx.get(
        BINANCE_KLINES,
        params={"symbol": pair, "interval": interval, "limit": limit},
        timeout=15.0,
    )
    resp.raise_for_status()
    rows = resp.json()
    if not isinstance(rows, list) or len(rows) < min_rows:
        raise RuntimeError(f"insufficient klines for {pair}: {len(rows) if isinstance(rows, list) else 'bad'}")
    return rows


def feed_strategy(
    strategy: CapmOptimizerStrategy,
    symbols: dict[str, Symbol],
    interval: str,
    lookback: int,
) -> dict[str, Decimal]:
    """Replay aligned 1h candles through the real strategy to get target weights."""
    raw = {base: fetch_klines(sym, interval, lookback + 20) for base, sym in symbols.items()}
    # Align on the intersection of close_time timestamps so every bar has all assets.
    by_ts: dict[int, dict[str, list]] = {}
    for base, rows in raw.items():
        for r in rows:
            by_ts.setdefault(int(r[6]), {})[base] = r
    common_ts = sorted(ts for ts, per_base in by_ts.items() if len(per_base) == len(symbols))
    if len(common_ts) < strategy.min_history_bars:
        raise RuntimeError(f"only {len(common_ts)} aligned bars; need {strategy.min_history_bars}")
    bars = common_ts[-lookback:]

    empty_portfolio = PortfolioSnapshot(positions=(), balances=())
    for ts in bars:
        for base, sym in symbols.items():
            r = by_ts[ts][base]
            candle = Candle(
                symbol=sym,
                open_time=Timestamp.from_ms(int(r[0])),
                close_time=Timestamp.from_ms(int(r[6])),
                interval=interval,
                open=Decimal(str(r[1])),
                high=Decimal(str(r[2])),
                low=Decimal(str(r[3])),
                close=Decimal(str(r[4])),
                volume=Decimal(str(r[5])),
                is_closed=True,
            )
            strategy.on_market_data(
                MarketSnapshot(symbol=sym, latest_candle=candle, latest_tick=None, latest_orderbook=None),
                empty_portfolio,
            )
    return {symbols[b].canonical: strategy.target_weights.get(symbols[b].canonical, Decimal("0")) for b in symbols}


def quantize_down(qty: Decimal, step: Decimal) -> Decimal:
    if step <= 0:
        return qty.quantize(Q8, rounding=ROUND_DOWN)
    return (qty // step) * step


async def main() -> None:
    parser = argparse.ArgumentParser(description="Bybit Demo CAPM perpetual portfolio")
    parser.add_argument("--execute", action="store_true", help="place the computed orders (default: dry run)")
    parser.add_argument("--dry-run", action="store_true", help="only print the plan")
    parser.add_argument("--method", choices=("min_variance", "max_sharpe"), default="min_variance")
    parser.add_argument("--gross", type=float, default=1.0, help="max gross leverage (default 1.0)")
    parser.add_argument("--net", type=float, default=0.0, help="net exposure target (default 0 = dollar neutral)")
    parser.add_argument("--max-single", type=float, default=0.25)
    parser.add_argument("--lookback", type=int, default=120)
    parser.add_argument("--interval", default="1h")
    parser.add_argument("--equity-cap", type=float, default=0.0, help="optional cap on notional equity in USDT")
    parser.add_argument("--proxy", default=os.environ.get("BYBIT_PROXY", DEFAULT_PROXY))
    parser.add_argument("--save-weights", action="store_true",
                        help="persist strategy params and target weights to local SQLite config")
    args = parser.parse_args()

    load_local_env()
    cfg = BybitConfig.from_env()
    assert cfg.is_demo and cfg.endpoints.rest_base_url == "https://api-demo.bybit.com", "REFUSING: not demo"
    bases = DEFAULT_BASES
    symbols = bybit_symbols(bases)
    canonicals = tuple(symbols[b].canonical for b in bases)

    strategy = CapmOptimizerStrategy(
        list(canonicals),
        method=args.method,
        lookback_bars=args.lookback,
        min_history_bars=60,
        periods_per_year=8760 if args.interval == "1h" else 365,
        max_gross_leverage=args.gross,
        gross_utilization=1.0,
        max_single_weight=args.max_single,
        net_exposure_target=args.net,
        rebalance_interval_seconds=3600 if args.interval == "1h" else 86400,
    )
    weights = feed_strategy(strategy, symbols, args.interval, args.lookback)
    print("endpoint:", cfg.endpoints.rest_base_url, "proxy:", args.proxy or "none")
    print("strategy: capm_optimizer_v1", "method:", args.method,
          "gross_cap:", args.gross, "net_target:", args.net, "reason:", strategy.last_reason)
    if strategy.last_diagnostics:
        d = strategy.last_diagnostics
        print("diagnostics: n_obs=", d.get("n_obs"), "shrinkage=", round(float(d.get("shrinkage_intensity", 0)), 4),
              "drift=", round(float(d.get("weight_drift_l1", 0)), 4))
    if strategy.last_reason != "recomputed":
        raise SystemExit("strategy did not recompute weights; aborting")

    if args.save_weights:
        import sqlite3
        from web_dashboard.backend import db

        conn = sqlite3.connect(str(ROOT / "data/sqlite/app.db"))
        try:
            db.ensure_schema(conn)
            db.set_config(conn, "strategy_params:capm_optimizer_v1",
                          {k: str(v) for k, v in strategy.get_params().items()})
            db.set_config(conn, "strategy_target_weights:capm_optimizer_v1",
                          {k: str(v) for k, v in weights.items()})
            print("persisted params + target weights to data/sqlite/app.db")
        finally:
            conn.close()

    auth = BybitHmacAuth(cfg.api_key, cfg.api_secret, cfg.recv_window_ms)
    session = aiohttp.ClientSession(proxy=args.proxy or None, timeout=aiohttp.ClientTimeout(total=15))
    rest = BybitRestClient(cfg, auth, session=session)
    trading = BybitLinearTrading(cfg, auth, rest=rest)
    try:
        balances = await trading.get_balances()
        usdt = next((b for b in balances if b.asset == "USDT"), None)
        cash = Decimal(str(usdt.free)) if usdt else Decimal("0")
        positions = await trading.get_positions()
        pos_by_canonical = {p.symbol.canonical: p for p in positions}
        unrealized = sum((p.unrealized_pnl for p in positions), Decimal("0"))
        equity = cash + unrealized
        if args.equity_cap > 0 and equity > Decimal(str(args.equity_cap)):
            equity = Decimal(str(args.equity_cap))
        print("USDT free:", cash, "unrealized PnL:", unrealized, "equity:", equity)

        rules = {b: await trading.get_trading_rules(symbols[b]) for b in bases}
        # Last close of the aligned window is the reference price for sizing.
        prices: dict[str, Decimal] = {}
        for base, sym in symbols.items():
            rows = fetch_klines(sym, args.interval, 2, min_rows=1)
            prices[base] = Decimal(str(rows[-1][4]))

        print("\n=== TARGET PORTFOLIO (capm_optimizer_v1) ===")
        print(f"{'SYM':<6} {'WEIGHT':>9} {'REF_PX':>12} {'TARGET_QTY':>14} {'CURR_QTY':>14} {'DELTA':>14} {'NOTIONAL':>14} {'STEP':>10}")
        plan = []
        for base in bases:
            sym = symbols[base]
            w = Decimal(str(weights[sym.canonical]))
            px = prices[base]
            spec = rules[base]
            step = spec.precision.quantity.step or Q8
            min_qty = spec.precision.quantity.min_value or step
            min_notional = spec.precision.min_notional or Decimal("0")
            target_qty = quantize_down(equity * w / px, step)
            cur = pos_by_canonical.get(sym.canonical)
            cur_qty = Decimal("0") if cur is None else (
                cur.quantity if cur.side == PositionSide.LONG else -cur.quantity
            )
            delta = (target_qty - cur_qty).quantize(Q8, rounding=ROUND_DOWN)
            notional = abs(delta) * px
            print(f"{base:<6} {float(w):>9.4f} {float(px):>12.2f} {target_qty:>14} {cur_qty:>14} {delta:>14} {float(notional):>14.2f} {step:>10}")
            if abs(delta) < min_qty or (min_notional > 0 and notional < min_notional):
                continue
            plan.append((sym, delta, notional, spec))

        gross_notional = sum(abs(v) for v in weights.values()) * equity
        net_notional = sum(Decimal(str(v)) for v in weights.values()) * equity
        print(f"\ngross exposure: {float(gross_notional):.2f} USDT | net exposure: {float(net_notional):.2f} USDT | orders: {len(plan)}")

        if args.execute and not args.dry_run:
            print("\n=== PLACING ORDERS ===")
            for sym, delta, notional, spec in plan:
                side = OrderSide.BUY if delta > 0 else OrderSide.SELL
                qty = abs(delta)
                coid = f"capm-v1-{side.value.lower()}-{sym.base.lower()}-{int(time.time())}"
                order = await trading.place_order(sym, side, OrderType.MARKET, qty, client_order_id=coid)
                print("SUBMITTED:", sym.base, side.value, qty, "orderLinkId=", order.client_order_id,
                      "orderId=", order.exchange_order_id)
                for i in range(8):
                    await asyncio.sleep(0.8)
                    try:
                        got = await trading.get_order(sym, client_order_id=coid)
                        if got.status in (OrderStatus.FILLED, OrderStatus.REJECTED, OrderStatus.CANCELED, OrderStatus.EXPIRED):
                            print("  ->", got.status.value, "filled=", got.filled_quantity, "avg=", got.average_fill_price)
                            break
                    except Exception as exc:  # noqa: BLE001
                        print("  poll error:", type(exc).__name__, str(exc)[:120])
            positions = await trading.get_positions()
            print("\n=== FINAL POSITIONS ===")
            for p in positions:
                print(p.symbol.canonical, p.side.value, p.quantity, "entry=", p.entry_price, "pnl=", p.unrealized_pnl)
        else:
            print("\nDRY RUN only. Re-run with --execute to place these orders.")
    finally:
        await trading.close()


asyncio.run(main())
