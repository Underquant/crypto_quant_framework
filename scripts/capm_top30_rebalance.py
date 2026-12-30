#!/usr/bin/env python3
"""Top30/Top10 CAPM index-beta + price forecast + weight optimization + demo rebalance.

Data source: Bybit Demo public market endpoints (same venue as execution),
so universe, klines and contract specs are consistent. Credentials are loaded
from local ``.env.bybit`` only and are never printed or echoed. The endpoint is
forced to ``https://api-demo.bybit.com`` before any signed request.

Default mode is DRY RUN; pass ``--execute`` to place the rebalance orders.
"""
from __future__ import annotations

import argparse
import asyncio
import os
import sqlite3
import sys
import time
from decimal import Decimal, ROUND_DOWN
from pathlib import Path

import aiohttp

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT))

from adapters.bybit.auth import BybitHmacAuth  # noqa: E402
from adapters.bybit.config import BybitConfig  # noqa: E402
from adapters.bybit.rest_client import BybitRestClient  # noqa: E402
from adapters.bybit.trading import BybitLinearTrading  # noqa: E402
from exchange_interface.errors import ExchangeError  # noqa: E402
from core.order import OrderSide, OrderStatus, OrderType  # noqa: E402
from core.position import PositionSide  # noqa: E402
from core.symbol import MarketType, Symbol  # noqa: E402
from strategy.top30_capm import run_top30_capm  # noqa: E402

DEMO_BASE = "https://api-demo.bybit.com"
DEFAULT_PROXY = "http://127.0.0.1:3067"
RESTRICTED_FILE = ROOT / "data/bybit_demo_restricted.json"
Q8 = Decimal("0.00000001")


def load_restricted() -> set[str]:
    import json

    if not RESTRICTED_FILE.exists():
        return set()
    try:
        return set(json.loads(RESTRICTED_FILE.read_text(encoding="utf-8")))
    except (ValueError, OSError):
        return set()


def save_restricted(names: set[str]) -> None:
    import json

    RESTRICTED_FILE.write_text(json.dumps(sorted(names), indent=2) + "\n", encoding="utf-8")


def load_local_env() -> None:
    env_file = ROOT / ".env.bybit"
    if not env_file.exists():
        raise SystemExit(f"missing {env_file}")
    for line in env_file.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        k, v = line.split("=", 1)
        os.environ[k.strip()] = v.strip().strip('"').strip("'")
    os.environ["BYBIT_DEMO"] = "true"
    os.environ["BYBIT_TESTNET"] = "true"
    os.environ["BYBIT_USE_MAINNET"] = "false"
    if not os.environ.get("BYBIT_API_KEY") or not os.environ.get("BYBIT_API_SECRET"):
        raise SystemExit("BYBIT_API_KEY / BYBIT_API_SECRET not set in .env.bybit")


def bybit_symbol(base: str) -> Symbol:
    return Symbol(
        base=base,
        quote="USDT",
        market_type=MarketType.LINEAR_PERPETUAL,
        exchange="bybit",
        native_symbol=f"{base}USDT",
    )


async def fetch_market_data(session: aiohttp.ClientSession, top_n: int, kline_limit: int):
    async with session.get(f"{DEMO_BASE}/v5/market/tickers", params={"category": "linear"}) as resp:
        tickers = (await resp.json()).get("result", {}).get("list", [])
    perps = [
        x for x in tickers
        if x["symbol"].endswith("USDT") and x.get("turnover24h") and float(x["turnover24h"]) > 0
    ]
    perps.sort(key=lambda x: float(x["turnover24h"]), reverse=True)
    top = perps[:top_n]
    names = [x["symbol"][:-4] for x in top]
    turnovers = {x["symbol"][:-4]: float(x["turnover24h"]) for x in top}
    last_px = {x["symbol"][:-4]: float(x["lastPrice"]) for x in top}

    async def kline(base: str):
        async with session.get(
            f"{DEMO_BASE}/v5/market/kline",
            params={"category": "linear", "symbol": f"{base}USDT", "interval": "60", "limit": kline_limit},
        ) as resp:
            rows = (await resp.json()).get("result", {}).get("list", [])
        return base, sorted((int(r[0]), float(r[4])) for r in rows if float(r[4]) > 0)

    raw = dict(await asyncio.gather(*(kline(b) for b in names)))
    ts_sets = [set(ts for ts, _ in raw[b]) for b in names]
    common = sorted(set.intersection(*ts_sets)) if ts_sets else []
    closes = {b: [px for ts, px in raw[b] if ts in set(common)] for b in names}
    # All Top30 names from tickers are candidates; restricted (agreement-gated)
    # contracts are excluded via the 110126 blacklist, not instruments-info.
    return names, turnovers, last_px, closes, len(common), set(names)


MAX_SINGLE_ORDER_QTY = Decimal("400000")  # conservative cap for small-price perps (Bybit max_qty varies by contract)


def quantize_down(qty: Decimal, step: Decimal) -> Decimal:
    if step <= 0:
        return qty.quantize(Q8, rounding=ROUND_DOWN)
    return (qty // step) * step


def split_qty(qty: Decimal, step: Decimal, cap: Decimal = MAX_SINGLE_ORDER_QTY) -> list[Decimal]:
    if qty <= cap:
        return [qty]
    import math

    n = math.ceil(qty / cap)
    part = quantize_down(qty / Decimal(n), step)
    if part <= 0:
        return [qty]
    chunks = [part] * (n - 1)
    chunks.append((qty - part * Decimal(n - 1)).quantize(Q8, rounding=ROUND_DOWN))
    return [c for c in chunks if c > 0]


async def main() -> None:
    ap = argparse.ArgumentParser(description="Top30/Top10 CAPM beta + forecast + demo rebalance")
    ap.add_argument("--execute", action="store_true", help="place orders (default: dry run)")
    ap.add_argument("--dry-run", action="store_true")
    ap.add_argument("--top-n", type=int, default=30)
    ap.add_argument("--index-n", type=int, default=10)
    ap.add_argument("--timewindow", type=int, default=120)
    ap.add_argument("--kline-limit", type=int, default=200)
    ap.add_argument("--method", choices=("min_variance", "max_sharpe"), default="min_variance")
    ap.add_argument("--gross", type=float, default=1.0)
    ap.add_argument("--net", type=float, default=0.0)
    ap.add_argument("--max-single", type=float, default=0.10)
    ap.add_argument("--mu-shrinkage", type=float, default=0.0)
    ap.add_argument("--cutoff", type=float, default=0.01)
    ap.add_argument("--damping", type=float, default=0.0)
    ap.add_argument("--rf", type=float, default=0.0437)
    ap.add_argument("--equity-cap", type=float, default=0.0)
    ap.add_argument("--save-weights", action="store_true")
    ap.add_argument("--exclude-bases", default="", help="comma-separated contract bases to exclude from optimization")
    ap.add_argument("--proxy", default=os.environ.get("BYBIT_PROXY", DEFAULT_PROXY))
    args = ap.parse_args()

    load_local_env()
    cfg = BybitConfig.from_env()
    assert cfg.is_demo and cfg.endpoints.rest_base_url == DEMO_BASE, "REFUSING: not demo"

    session = aiohttp.ClientSession(proxy=args.proxy or None, timeout=aiohttp.ClientTimeout(total=20))
    try:
        names, turnovers, last_px, closes, n_aligned, tradable = await fetch_market_data(
            session, args.top_n, args.kline_limit
        )
    finally:
        await session.close()
    restricted = load_restricted() | {b.strip().upper() for b in args.exclude_bases.split(",") if b.strip()}
    excluded = [b for b in names if b not in tradable or b in restricted]
    opt_names = [b for b in names if b in tradable and b not in restricted]
    print("endpoint:", DEMO_BASE, "proxy:", args.proxy or "none")
    print(f"universe: top {len(names)} USDT perps by 24h turnover | aligned 1h closes: {n_aligned}")
    print("top10 market proxy:", ", ".join(names[: args.index_n]))
    print(f"tradable: {len(opt_names)} | excluded (TradFi / agreement required): {', '.join(excluded) or 'none'}")
    if n_aligned < args.timewindow + 1:
        raise SystemExit(f"only {n_aligned} aligned bars, need {args.timewindow + 1}")

    res = run_top30_capm(
        closes,
        turnovers,
        top_n=args.top_n,
        index_n=args.index_n,
        timewindow=args.timewindow,
        periods_per_year=8760,
        risk_free_rate=args.rf,
        method=args.method,
        max_single_weight=args.max_single,
        max_gross_leverage=args.gross,
        net_exposure_target=args.net,
        mu_shrinkage=args.mu_shrinkage,
        weight_cutoff=args.cutoff,
        weight_damping=args.damping,
        tradable=opt_names,
    )

    print("\n=== INDEX BETAS (1h returns, window=%d) ===" % args.timewindow)
    labels = {
        "top30_eq_on_top10_eq": "Top30 等权指数  ~ Top10 等权指数 (notebook 市场代理)",
        "top10_eq_on_top30_eq": "Top10 等权指数  ~ Top30 等权指数",
        "top30_tw_on_top10_tw": "Top30 成交额加权 ~ Top10 成交额加权",
        "top10_tw_on_top30_tw": "Top10 成交额加权 ~ Top30 成交额加权",
        "top30_eq_on_top10_tw": "Top30 等权指数  ~ Top10 成交额加权",
    }
    for k, label in labels.items():
        print(f"  {label:<62} beta = {res.index_betas[k]:>8.4f}")
    print(f"  Top10 市场代理年化预期收益 (CAPM E[r_M]): {res.market_expected_return_annual:+.2%}"
          f" | 年化无风险利率: {res.risk_free_annual:.2%}")

    print(f"\n=== TOP30 BETA & CAPM 1h/24h PRICE FORECAST ({res.method}) ===")
    print(f"{'#':>2} {'SYM':<10} {'TURNOVER_M':>11} {'BETA':>8} {'R2':>6} {'E[RET]_ANN':>11} "
          f"{'LAST':>11} {'PRED_1H':>11} {'PRED_24H':>11} {'1H_BAND':>21}")
    w_map = {f"{s}USDT": w for s, w in res.weights.items()}
    for row in res.betas:
        mark = "*" if f"{row.symbol}USDT" in w_map and abs(w_map[f"{row.symbol}USDT"]) >= args.cutoff else " "
        print(f"{row.rank:>2}{mark}{row.symbol:<10} {row.turnover_24h/1e6:>11.1f} {row.beta:>8.3f} "
              f"{row.r2:>6.3f} {row.expected_return_annual:>+10.2%} "
              f"{row.last_price:>11.6g} {row.predicted_price_1h:>11.6g} "
              f"{row.predicted_price_24h:>11.6g} "
              f"[{row.pred_low_1h:.6g},{row.pred_high_1h:.6g}]")
    print("  (* = selected by optimizer)  NOTE: CAPM conditional mean forecast, not a price guarantee.")

    print("\n=== OPTIMAL WEIGHTS (capm_top30_v1) ===")
    longs = [(s, w) for s, w in sorted(res.weights.items(), key=lambda kv: -kv[1]) if w > 0]
    shorts = [(s, w) for s, w in sorted(res.weights.items(), key=lambda kv: kv[1]) if w < 0]
    print("  LONG :", ", ".join(f"{s}+{w:.4f}" for s, w in longs) or "(none)")
    print("  SHORT:", ", ".join(f"{s}{w:.4f}" for s, w in shorts) or "(none)")
    print(f"  gross={res.gross:.4f} net={res.net:+.4f} portfolio_beta_to_top10={res.portfolio_beta:+.4f}"
          f" | positions={len(res.weights)}")

    if args.save_weights:
        conn = sqlite3.connect(str(ROOT / "data/sqlite/app.db"))
        try:
            from web_dashboard.backend import db
            db.ensure_schema(conn)
            db.set_config(conn, "strategy_params:capm_top30_v1", {
                "top_n": args.top_n, "index_n": args.index_n, "timewindow": args.timewindow,
                "method": args.method, "max_gross_leverage": args.gross, "net_exposure_target": args.net,
                "max_single_weight": args.max_single, "risk_free_rate": args.rf,
            })
            db.set_config(conn, "strategy_target_weights:capm_top30_v1",
                          {f"bybit:{s}/USDT:LINEAR_PERPETUAL": str(w) for s, w in res.weights.items()})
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
        pos_by_base = {p.symbol.base: p for p in positions}
        unrealized = sum((p.unrealized_pnl for p in positions), Decimal("0"))
        equity = cash + unrealized
        if args.equity_cap > 0 and equity > Decimal(str(args.equity_cap)):
            equity = Decimal(str(args.equity_cap))
        print(f"\nACCOUNT: USDT free={cash} unrealized={unrealized} equity={equity}")

        # Close any existing position outside the new universe too (target weight 0).
        all_bases = sorted(set(opt_names) | set(pos_by_base))
        target_qty: dict[str, Decimal] = {}
        spec_by_base: dict[str, object] = {}
        for base in all_bases:
            w = Decimal(str(res.weights.get(base, 0.0)))
            if base not in opt_names:
                target_qty[base] = Decimal("0")  # close legacy position in non-tradable contract
                continue
            if w == 0 and base not in pos_by_base:
                continue
            sym = bybit_symbol(base)
            spec = await trading.get_trading_rules(sym)
            spec_by_base[base] = spec
            step = spec.precision.quantity.step or Q8
            px = Decimal(str(last_px.get(base, closes[base][-1] if base in closes else 0)))
            if px <= 0:
                target_qty[base] = Decimal("0")
                continue
            target_qty[base] = quantize_down(equity * w / px, step) if w != 0 else Decimal("0")

        print("\n=== REBALANCE PLAN (market orders) ===")
        print(f"{'SYM':<10} {'WEIGHT':>9} {'REF_PX':>12} {'CURR_QTY':>14} {'TARGET_QTY':>14} {'DELTA':>14} {'NOTIONAL':>13}")
        plan = []
        for base in all_bases:
            cur = pos_by_base.get(base)
            cur_qty = Decimal("0") if cur is None else (
                cur.quantity if cur.side == PositionSide.LONG else -cur.quantity
            )
            tgt = target_qty.get(base, Decimal("0"))
            delta = (tgt - cur_qty).quantize(Q8, rounding=ROUND_DOWN)
            w = float(res.weights.get(base, 0.0))
            px = Decimal(str(last_px.get(base, closes[base][-1] if base in closes else 0)))
            notional = abs(delta) * px
            if delta == 0:
                continue
            print(f"{base:<10} {w:>9.4f} {float(px):>12.6g} {cur_qty:>14} {tgt:>14} {delta:>14} {float(notional):>13.2f}")
            spec = spec_by_base.get(base)
            if spec is None:
                continue
            min_qty = spec.precision.quantity.min_value or Q8
            min_notional = spec.precision.min_notional or Decimal("0")
            if abs(delta) < min_qty or (min_notional > 0 and notional < min_notional):
                print(f"  skip {base}: below minQty({min_qty}) / minNotional({min_notional})")
                continue
            plan.append((base, delta, notional))

        # Close positions leaving the universe first so freed margin is available.
        plan.sort(key=lambda item: 0 if target_qty.get(item[0], Decimal("0")) == 0 else 1)
        print(f"\norders: {len(plan)} | estimated turnover: {float(sum(p[2] for p in plan)):.2f} USDT")

        if args.execute and not args.dry_run:
            print("\n=== PLACING ORDERS ===")
            for base, delta, _ in plan:
                sym = bybit_symbol(base)
                side = OrderSide.BUY if delta > 0 else OrderSide.SELL
                spec = spec_by_base.get(base)
                step = spec.precision.quantity.step or Q8 if spec is not None else Q8
                chunks = split_qty(abs(delta), step)
                for chunk in chunks:
                    coid = f"capm30-{side.value.lower()}-{base.lower()}-{int(time.time() * 1000)}"
                    try:
                        order = await trading.place_order(sym, side, OrderType.MARKET, chunk, client_order_id=coid)
                    except ExchangeError as exc:
                        if exc.raw_code == 110126:
                            restricted.add(base)
                            save_restricted(restricted)
                            print("  SKIP 110126 (contract agreement required):", base)
                            break
                        if exc.raw_code == 10001 and "max_qty:" in str(exc):
                            # Bybit max_qty is scaled by 1e8; split this chunk once more.
                            import re

                            m = re.search(r"max_qty:(\d+)", str(exc))
                            cap = Decimal(m.group(1)) / Decimal("100000000") if m else chunk / 2
                            for sub in split_qty(chunk, step, cap * Decimal("0.95")):
                                sub_coid = f"capm30-{side.value.lower()}-{base.lower()}-{int(time.time() * 1000)}"
                                sub_order = await trading.place_order(sym, side, OrderType.MARKET, sub, client_order_id=sub_coid)
                                print("SUBMITTED (split):", base, side.value, sub, "orderLinkId=", sub_order.client_order_id)
                                for _ in range(8):
                                    await asyncio.sleep(0.8)
                                    try:
                                        got = await trading.get_order(sym, client_order_id=sub_coid)
                                        if got.status in (OrderStatus.FILLED, OrderStatus.REJECTED, OrderStatus.CANCELED, OrderStatus.EXPIRED):
                                            print("  ->", got.status.value, "filled=", got.filled_quantity, "avg=", got.average_fill_price)
                                            break
                                    except Exception as poll_exc:  # noqa: BLE001
                                        print("  poll error:", type(poll_exc).__name__, str(poll_exc)[:120])
                            continue
                        raise
                    print("SUBMITTED:", base, side.value, chunk, "orderLinkId=", order.client_order_id,
                          "orderId=", order.exchange_order_id)
                    for _ in range(8):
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
