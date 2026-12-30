"""Fully automatic trading runner with human intervention (默认: 模拟盘 / paper).

CLI: ``python -m execution.auto_trader [--once]`` (settings: ``AutoTraderSettings.from_env``).

Every cycle (every ``AUTO_INTERVAL_SECONDS``, default 300, aligned to the interval
boundary + ``AUTO_ALIGN_OFFSET_SECONDS`` so it runs just after a bar closes):

1. kill switch (``execution/kill_switch.py``) engaged -> HALTED, nothing sent;
   mode ``PAUSED`` -> nothing sent.
2. Load the registered strategy + parameters from the SAME SQLite config the dashboard
   edits (``web_dashboard/backend/strategy_registry.load_strategy``), so a dashboard
   parameter change takes effect on the next cycle.
3. Fetch live quotes (and optionally the last closed candle), current positions and
   balances; the strategy computes target positions; ``execution.target_position``
   diffs them against current positions; dust below ``AUTO_MIN_TRADE_NOTIONAL`` / the
   exchange min notional / the strategy's ``rebalance_threshold_pct`` is skipped.
4. Batch risk pre-check (``risk.dashboard_risk_gate``); then per-order risk approval
   inside ``SqliteOrderExecutor`` (``execution.risk_gate.default_combined_approver``).
5. ``AUTO`` -> orders go through ``SqliteOrderExecutor`` with deterministic
   ``decision_id = auto:<cycle_id>:<symbol>``; the plan is stored with the cycle before
   any order is sent, so re-running the same cycle after a crash re-submits the
   identical intents and the executor's idempotent short-circuit prevents duplicates.
   ``APPROVAL`` -> a pending plan is stored for dashboard approval (expires after
   ``AUTO_APPROVAL_TTL_SECONDS``); it is executed by this runner only once approved.
6. Results go to ``auto_trader_cycles`` + ``config`` (status, paper account summary) and
   to the notification dispatcher (Feishu/DingTalk/...).

Between cycles the runner polls every ``AUTO_CONTROL_POLL_SECONDS`` for approved plans
and "flatten all" requests. ``AUTO_MAX_CONSECUTIVE_ERRORS`` consecutive failed cycles
switch the mode to ``PAUSED`` and send a CRITICAL alert. SIGINT/SIGTERM finish the
current cycle, then exit. A file lock prevents two runners on the same DB.

Safety: refuses any exchange other than ``paper``/``mock`` unless
``AUTO_TRADER_ALLOW_LIVE=true``; real adapters additionally keep their own
testnet-by-default / mainnet double-confirmation gates.
"""
from __future__ import annotations

import argparse
import asyncio
import importlib
import logging
import os
import signal
import time
from collections.abc import Callable
from dataclasses import dataclass, field
from decimal import Decimal
from pathlib import Path

from core.balance import Balance
from core.market_data import Tick, TickSide
from core.order import OrderSide, OrderType
from core.position import Position, PositionSide
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from execution import auto_trader_control as ctl
from execution import kill_switch, position_aggregator
from execution import storage as execution_storage
from execution.order_executor import ExecutorConfig, SqliteOrderExecutor
from execution.risk_gate import DashboardRiskGateApprover, RiskApprovalContext, RiskApprover, default_combined_approver
from execution.target_position import target_position_to_intent
from notifications.base import Severity
from risk.dashboard_risk_gate import PlannedOrder
from strategy.interfaces import MarketSnapshot, OrderIntent, PortfolioSnapshot, TargetPosition

try:
    import fcntl
except ImportError:  # pragma: no cover
    fcntl = None  # type: ignore[assignment]

logger = logging.getLogger(__name__)

SAFE_EXCHANGES = frozenset({"paper", "mock"})
_RERUNNABLE = {"RUNNING", "ERROR"}


def _env_bool(value: str | None, default: bool = False) -> bool:
    if value is None:
        return default
    return value.strip().lower() in {"1", "true", "yes", "on"}


def _default_db_path() -> str:
    return os.environ.get("AUTO_DB_PATH") or os.environ.get("DASHBOARD_SQLITE_PATH") or "data/sqlite/app.db"


@dataclass
class AutoTraderSettings:
    exchange: str = "paper"
    market: str = "spot"
    db_path: str = field(default_factory=_default_db_path)
    interval_seconds: float = 300.0
    align_to_interval: bool = True
    align_offset_seconds: float = 5.0
    min_trade_notional: Decimal = Decimal("10")
    approval_ttl_seconds: float = 600.0
    max_consecutive_errors: int = 3
    control_poll_seconds: float = 5.0
    default_mode: str = ctl.MODE_AUTO
    allow_live: bool = False
    lock_path: str | None = None
    candle_interval: str | None = None
    leverage: Decimal = Decimal("1")
    notify_no_action: bool = False
    symbols: list[str] = field(default_factory=list)
    """Optional ``BASE/QUOTE`` list; default = the strategy's ``target_weights`` keys
    whose exchange/market match this runner."""

    @classmethod
    def from_env(cls) -> "AutoTraderSettings":
        e = lambda name, default=None: os.environ.get(name) or default  # noqa: E731 - empty == unset
        return cls(
            exchange=e("AUTO_EXCHANGE", "paper").strip().lower(),
            market=e("AUTO_MARKET", "spot").strip().lower(),
            db_path=_default_db_path(),
            interval_seconds=float(e("AUTO_INTERVAL_SECONDS", "300")),
            align_to_interval=_env_bool(e("AUTO_ALIGN_TO_INTERVAL"), True),
            align_offset_seconds=float(e("AUTO_ALIGN_OFFSET_SECONDS", "5")),
            min_trade_notional=Decimal(e("AUTO_MIN_TRADE_NOTIONAL", "10")),
            approval_ttl_seconds=float(e("AUTO_APPROVAL_TTL_SECONDS", "600")),
            max_consecutive_errors=int(e("AUTO_MAX_CONSECUTIVE_ERRORS", "3")),
            control_poll_seconds=float(e("AUTO_CONTROL_POLL_SECONDS", "5")),
            default_mode=e("AUTO_DEFAULT_MODE", ctl.MODE_AUTO).strip().upper(),
            allow_live=_env_bool(e("AUTO_TRADER_ALLOW_LIVE"), False),
            lock_path=e("AUTO_LOCK_PATH") or None,
            candle_interval=e("AUTO_CANDLE_INTERVAL") or None,
            leverage=Decimal(e("PAPER_LEVERAGE", e("AUTO_LEVERAGE", "1"))),
            notify_no_action=_env_bool(e("AUTO_NOTIFY_NO_ACTION"), False),
            symbols=[s.strip().upper() for s in e("AUTO_SYMBOLS", "").split(",") if s.strip()],
        )

    @property
    def market_type(self) -> MarketType:
        return MarketType.SPOT if self.market == "spot" else MarketType.LINEAR_PERPETUAL


class LiveTradingRefused(RuntimeError):
    pass


def check_live_allowed(exchange: str, allow_live: bool) -> None:
    if exchange.strip().lower() in SAFE_EXCHANGES:
        return
    if not allow_live:
        raise LiveTradingRefused(
            f"拒绝启动：exchange={exchange!r} 是真实交易所。全自动交易默认只允许模拟盘(paper)；"
            "如确需真实交易，请显式设置 AUTO_TRADER_ALLOW_LIVE=true，并同时满足该适配器自身的主网双重确认。"
        )


class SingleInstanceLock:
    """Non-blocking exclusive ``fcntl`` lock; a second runner fails fast."""

    def __init__(self, path: Path | str) -> None:
        self.path = Path(path)
        self._fh = None

    def acquire(self) -> bool:
        if fcntl is None:  # pragma: no cover
            return True
        self.path.parent.mkdir(parents=True, exist_ok=True)
        fh = open(self.path, "a+")
        try:
            fcntl.flock(fh, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            fh.close()
            return False
        fh.seek(0)
        fh.truncate()
        fh.write(str(os.getpid()))
        fh.flush()
        self._fh = fh
        return True

    def release(self) -> None:
        if self._fh is not None:
            fcntl.flock(self._fh, fcntl.LOCK_UN)
            self._fh.close()
            self._fh = None


def _default_strategy_loader(conn):
    # Strategy + params live in the dashboard's config store (same SQLite file); lazy
    # import keeps execution/ importable without the web layer.
    from web_dashboard.backend import strategy_registry

    return strategy_registry.load_strategy(conn)


def _signed(pos: Position | None) -> Decimal:
    if pos is None:
        return Decimal("0")
    if pos.side == PositionSide.SHORT:
        return -pos.quantity
    if pos.side == PositionSide.FLAT:
        return Decimal("0")
    return pos.quantity


def _symbol_to_dict(s: Symbol) -> dict:
    return {"base": s.base, "quote": s.quote, "market_type": s.market_type.value, "exchange": s.exchange, "native_symbol": s.native_symbol}


def _symbol_from_dict(d: dict) -> Symbol:
    return Symbol(base=d["base"], quote=d["quote"], market_type=MarketType(d["market_type"]), exchange=d["exchange"], native_symbol=d["native_symbol"])


class AutoTrader:
    def __init__(
        self,
        trading,
        settings: AutoTraderSettings,
        *,
        price_source=None,
        strategy_loader: Callable | None = None,
        risk_approver: RiskApprover | None = None,
        dispatcher=None,
        executor_config: ExecutorConfig | None = None,
        clock: Callable[[], float] = time.time,
    ) -> None:
        self.trading = trading
        self.settings = settings
        if price_source is None:
            price_source = getattr(trading, "price_source", None)
        if price_source is None:
            from exchange_interface.paper_adapter.price_source import price_source_from_env

            price_source = price_source_from_env(settings.market)
        self.price_source = price_source
        self._strategy_loader = strategy_loader or _default_strategy_loader
        self._dispatcher = dispatcher
        self._clock = clock
        self.executor = SqliteOrderExecutor(
            trading,
            db_path=settings.db_path,
            risk_approver=risk_approver or default_combined_approver(settings.exchange),
            config=executor_config or ExecutorConfig(exchange=settings.exchange),
        )
        with self._conn() as conn:
            ctl.ensure_schema(conn)

    # -- plumbing ----------------------------------------------------------------

    def _conn(self):
        return execution_storage.connect(self.settings.db_path)

    def _notify(self, title: str, message: str, severity: Severity = Severity.INFO, event_type: str = "auto_trader", context: dict | None = None) -> None:
        try:
            if self._dispatcher is not None:
                dispatcher = self._dispatcher
            else:
                from notifications.config import get_dispatcher

                dispatcher = get_dispatcher()
            dispatcher.notify(event_type=event_type, title=title, message=message, severity=severity, context=context or {})
        except Exception:  # noqa: BLE001 - alerting must never break trading
            logger.exception("auto trader notification failed")

    def cycle_bucket(self, ts: float | None = None) -> int:
        ts = self._clock() if ts is None else ts
        offset = self.settings.align_offset_seconds if self.settings.align_to_interval else 0.0
        return int((ts - offset) // self.settings.interval_seconds)

    def cycle_id_for(self, ts: float | None = None) -> str:
        start = self.cycle_bucket(ts) * self.settings.interval_seconds
        stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(start))
        return f"{self.settings.exchange}:{self.settings.market}:{int(self.settings.interval_seconds)}s:{stamp}"

    def next_cycle_time(self, ts: float | None = None) -> float:
        ts = self._clock() if ts is None else ts
        offset = self.settings.align_offset_seconds if self.settings.align_to_interval else 0.0
        return (self.cycle_bucket(ts) + 1) * self.settings.interval_seconds + offset

    def _symbol(self, base: str, quote: str) -> Symbol:
        return Symbol(base=base, quote=quote, market_type=self.settings.market_type, exchange=self.settings.exchange, native_symbol=f"{base}{quote}")

    def _strategy_symbols(self, strategy) -> list[Symbol]:
        if self.settings.symbols:
            return [self._symbol(*pair.split("/")) for pair in self.settings.symbols]
        out = []
        for key in sorted(getattr(strategy, "target_weights", {}) or {}):
            try:
                exchange, pair, market_type = key.split(":")
                base, quote = pair.split("/")
            except ValueError:
                continue
            if exchange.lower() == self.settings.exchange and market_type == self.settings.market_type.value:
                out.append(self._symbol(base, quote))
        return out

    # -- planning ----------------------------------------------------------------

    async def compute_plan(self) -> list[dict]:
        with self._conn() as conn:
            strategy = self._strategy_loader(conn)
        symbols = self._strategy_symbols(strategy)
        if not symbols:
            logger.warning("auto trader: strategy has no symbols for %s/%s (check STRATEGY_EXCHANGE / weight:<exchange>:... params)", self.settings.exchange, self.settings.market)
            return []
        if hasattr(self.trading, "sync"):
            await self.trading.sync()
        positions = {p.symbol.canonical: p for p in await self.trading.get_positions()}
        balances = await self.trading.get_balances()
        quotes = {s.canonical: await self.price_source.get_quote(s) for s in symbols}

        quote_asset = symbols[0].quote
        cash = sum((b.total for b in balances if b.asset == quote_asset), Decimal("0"))
        if self.settings.market == "spot":
            marks = {c: (quotes[c].mid if c in quotes else p.entry_price) for c, p in positions.items()}
            equity = cash + sum((p.quantity * marks[c] for c, p in positions.items()), Decimal("0"))
        else:
            equity = cash + sum((p.unrealized_pnl for p in positions.values()), Decimal("0"))

        from strategy.target_weight_strategy import TargetWeightStrategy

        threshold = getattr(strategy, "rebalance_threshold_pct", None)
        plan: list[dict] = []
        for sym in symbols:
            q = quotes[sym.canonical]
            pos = positions.get(sym.canonical)
            tick = Tick(symbol=sym, timestamp=Timestamp.from_ms(q.timestamp_ms), price=q.mid, quantity=Decimal("0"), side=TickSide.BUY, trade_id="auto-trader-quote")
            candle = None
            if self.settings.candle_interval:
                try:
                    candle = await self.price_source.get_latest_candle(sym, self.settings.candle_interval)
                except Exception as exc:  # noqa: BLE001 - candles are optional context
                    logger.warning("candle fetch failed for %s: %s", sym.canonical, exc)
            if isinstance(strategy, TargetWeightStrategy):
                # Mark-to-market equity view: TargetWeightStrategy values cash + only its
                # own symbol's position, so hand it a synthetic cash balance that makes
                # cash + own notional == true account equity (prevents churn when several
                # symbols are held, and is correct for perpetual margin accounts).
                own = pos.quantity * q.mid if pos else Decimal("0")
                portfolio = PortfolioSnapshot(
                    positions=(pos,) if pos else (),
                    balances=(Balance(asset=quote_asset, free=equity - own, locked=Decimal("0"), updated_at=Timestamp.now()),),
                )
            else:
                portfolio = PortfolioSnapshot(positions=tuple(positions.values()), balances=tuple(balances))
            outputs = strategy.on_market_data(MarketSnapshot(symbol=sym, latest_candle=candle, latest_tick=tick, latest_orderbook=None), portfolio)

            spec = await self.trading.get_trading_rules(sym)
            current = _signed(pos)
            for out in outputs or []:
                if isinstance(out, TargetPosition):
                    target = out.target_quantity
                    if self.settings.market == "spot" and target < 0:
                        target = Decimal("0")
                    intent = target_position_to_intent(TargetPosition(symbol=sym, target_quantity=target), current_quantity=current)
                    if intent is not None and target != 0 and threshold:
                        if abs(target - current) / abs(target) <= Decimal(str(threshold)):
                            continue
                elif isinstance(out, OrderIntent):
                    intent, target = out, None
                else:
                    continue
                if intent is None:
                    continue
                qty = spec.precision.quantity.round_down(intent.quantity)
                if self.settings.market == "spot" and intent.side == OrderSide.SELL:
                    qty = min(qty, max(current, Decimal("0")))
                min_notional = max(self.settings.min_trade_notional, spec.precision.min_notional or Decimal("0"))
                if qty <= 0 or qty * q.mid < min_notional:
                    continue
                plan.append({
                    "symbol": _symbol_to_dict(sym),
                    "symbol_canonical": sym.canonical,
                    "side": intent.side.value,
                    "quantity": str(qty),
                    "reference_price": str(q.mid),
                    "current_quantity": str(current),
                    "target_quantity": str(target) if target is not None else None,
                    "reduce_only": bool(intent.reduce_only),
                    "estimated_notional": str((qty * q.mid).quantize(Decimal("0.01"))),
                })
        # Exposure-reducing orders first, so freed cash/margin is available for buys.
        plan.sort(key=lambda o: 0 if abs(Decimal(o["current_quantity"]) + (Decimal(o["quantity"]) if o["side"] == "BUY" else -Decimal(o["quantity"]))) < abs(Decimal(o["current_quantity"])) else 1)
        # Stateful cross-sectional strategies: publish their latest target weights
        # so the (separate-process) dashboard shows the same targets.
        if hasattr(strategy, "has_history"):
            from web_dashboard.backend import strategy_registry

            with self._conn() as conn:
                strategy_registry.persist_target_weights(conn, strategy)
        return plan

    def _batch_risk_check(self, plan: list[dict]) -> tuple[bool, str | None]:
        planned = [
            PlannedOrder(exchange=self.settings.exchange, symbol_canonical=o["symbol_canonical"], side=o["side"],
                         quantity=Decimal(o["quantity"]), reference_price=Decimal(o["reference_price"]))
            for o in plan
        ]
        with self._conn() as conn:
            gate = DashboardRiskGateApprover._load_gate(conn)
        result = gate.evaluate_rebalance(planned)
        return result.passed, result.reason

    # -- execution ---------------------------------------------------------------

    async def execute_plan(self, plan: list[dict], *, decision_prefix: str, respect_pause: bool = True) -> tuple[list[dict], list[str]]:
        results: list[dict] = []
        errors: list[str] = []
        ref_prices: dict[str, Decimal] = {o["symbol_canonical"]: Decimal(o["reference_price"]) for o in plan}
        try:
            for pos in await self.trading.get_positions():
                try:
                    ref_prices[pos.symbol.canonical] = (await self.price_source.get_quote(pos.symbol)).mid
                except Exception:  # noqa: BLE001 - entry price is an acceptable fallback reference
                    ref_prices.setdefault(pos.symbol.canonical, pos.entry_price)
        except Exception as exc:  # noqa: BLE001
            logger.warning("could not load positions for reference prices: %s", exc)
        # The executor's account-wide aggregation (orders table, per exchange name) may
        # contain symbols this account does not report (e.g. another market under the
        # same exchange name); AccountNotionalLimitRule needs a price for each of them.
        try:
            with self._conn() as conn:
                aggregated = position_aggregator.aggregate_account_positions(conn, exchange=self.settings.exchange)
            for canonical, pos in aggregated.items():
                if canonical in ref_prices or pos.quantity == 0:
                    continue
                try:
                    ref_prices[canonical] = (await self.price_source.get_quote(pos.symbol)).mid
                except Exception:  # noqa: BLE001
                    ref_prices[canonical] = pos.entry_price
        except Exception as exc:  # noqa: BLE001
            logger.warning("could not aggregate local positions for reference prices: %s", exc)
        for item in plan:
            with self._conn() as conn:
                halted = kill_switch.is_halted(conn)
                mode = ctl.get_control(conn, default_mode=self.settings.default_mode)["mode"]
            if halted:
                errors.append("kill switch 已启用：剩余订单未提交 / kill switch engaged, remaining orders skipped")
                break
            if respect_pause and mode == ctl.MODE_PAUSED:
                errors.append("模式已切换为 PAUSED：剩余订单未提交 / paused, remaining orders skipped")
                break
            symbol = _symbol_from_dict(item["symbol"])
            reference = Decimal(item["reference_price"])
            ts = Timestamp.now()
            try:
                q = await self.price_source.get_quote(symbol)
                reference, ts = q.mid, Timestamp.from_ms(q.timestamp_ms)
            except Exception as exc:  # noqa: BLE001 - fall back to the plan's price; staleness rule judges it
                logger.warning("quote refresh failed for %s, using plan reference price: %s", symbol.canonical, exc)
                ts = None
            try:
                spec = await self.trading.get_trading_rules(symbol)
                pos_list = await self.trading.get_positions(symbol)
            except Exception as exc:  # noqa: BLE001
                errors.append(f"{symbol.canonical}: {type(exc).__name__}: {exc}")
                continue
            position_before = pos_list[0] if pos_list else None
            is_perp = spec.perpetual is not None
            if is_perp and position_before is None:
                # Flat: no liquidation exposure yet -- a FLAT placeholder lets the
                # liquidation-distance rule evaluate instead of failing closed.
                position_before = Position(symbol=symbol, side=PositionSide.FLAT, quantity=Decimal("0"), entry_price=reference,
                                           updated_at=Timestamp.now(), leverage=self.settings.leverage, liquidation_price=Decimal("0"))
            margin_ratio = self.trading.margin_ratio() if is_perp and hasattr(self.trading, "margin_ratio") else None
            ctx = RiskApprovalContext(
                contract_spec=spec,
                requested_leverage=self.settings.leverage if is_perp else None,
                position_before=position_before,
                market_data_timestamp=ts,
                mark_price=reference,
                margin_ratio=margin_ratio,
                reference_prices_by_symbol={**ref_prices, symbol.canonical: reference},
            )
            intent = OrderIntent(symbol=symbol, side=OrderSide(item["side"]), order_type=OrderType.MARKET,
                                 quantity=Decimal(item["quantity"]), reduce_only=bool(item.get("reduce_only")))
            try:
                res = await self.executor.execute(intent, decision_id=f"{decision_prefix}:{symbol.canonical}", reference_price=reference, risk_context=ctx)
            except Exception as exc:  # noqa: BLE001
                errors.append(f"{symbol.canonical}: {type(exc).__name__}: {exc}")
                continue
            order = res.order
            results.append({
                "symbol_canonical": symbol.canonical,
                "side": item["side"],
                "quantity": item["quantity"],
                "client_order_id": order.client_order_id if order else None,
                "status": order.status.value if order else None,
                "filled_quantity": str(order.filled_quantity) if order else "0",
                "average_fill_price": str(order.average_fill_price) if order and order.average_fill_price is not None else None,
                "error": res.error,
            })
            if res.error:
                errors.append(f"{symbol.canonical}: {res.error}")
        return results, errors

    async def _account_summary(self) -> dict | None:
        try:
            if hasattr(self.trading, "account_summary"):
                summary = await self.trading.account_summary()
            else:
                balances = await self.trading.get_balances()
                positions = await self.trading.get_positions()
                summary = {
                    "exchange": self.settings.exchange, "market": self.settings.market,
                    "balances": [{"asset": b.asset, "total": str(b.total)} for b in balances],
                    "unrealized_pnl": str(sum((p.unrealized_pnl for p in positions), Decimal("0"))),
                    "updated_at_ms": ctl.now_ms(),
                }
        except Exception as exc:  # noqa: BLE001
            logger.warning("account summary failed: %s", exc)
            return None
        with self._conn() as conn:
            execution_storage.set_config(conn, ctl.account_key(self.settings.exchange, self.settings.market), summary)
        return summary

    def _record_outcome(self, summary: dict, *, error: bool) -> None:
        """Update status + consecutive error counter; auto-pause past the threshold."""
        with self._conn() as conn:
            status = ctl.get_status(conn)
            consecutive = int(status.get("consecutive_errors", 0)) + 1 if error else 0
            ctl.update_status(conn, last_cycle=summary, consecutive_errors=consecutive, heartbeat_ms=ctl.now_ms(),
                              exchange=self.settings.exchange, market=self.settings.market, pid=os.getpid())
            paused = False
            if error and consecutive >= self.settings.max_consecutive_errors:
                current = ctl.get_control(conn, default_mode=self.settings.default_mode)
                if current["mode"] != ctl.MODE_PAUSED:
                    ctl.set_mode(conn, ctl.MODE_PAUSED, actor="auto_trader", reason=f"连续 {consecutive} 次周期出错，自动暂停")
                    paused = True
        if paused:
            self._notify(
                "自动交易已自动暂停 / Auto trader PAUSED",
                f"连续 {consecutive} 个周期出错（阈值 {self.settings.max_consecutive_errors}），模式已切换为 PAUSED，请人工检查后在看板恢复。\n"
                f"最近错误：{'; '.join(summary.get('errors', [])[:5])}",
                Severity.CRITICAL, "auto_trader_paused",
                {"exchange": self.settings.exchange, "consecutive_errors": consecutive},
            )

    def _notify_cycle(self, summary: dict) -> None:
        orders = summary.get("orders", [])
        errors = summary.get("errors", [])
        if not orders and not errors and summary["status"] not in {"PLAN_CREATED", "RISK_REJECTED"} and not self.settings.notify_no_action:
            return
        lines = [f"周期 {summary['cycle_id']} 状态={summary['status']} 模式={summary['mode']}"]
        for o in orders:
            lines.append(f"- {o['side']} {o['quantity']} {o['symbol_canonical']} -> {o.get('status')} 成交 {o.get('filled_quantity')} @ {o.get('average_fill_price')}")
        for p in summary.get("plan", []) if summary["status"] == "PLAN_CREATED" else []:
            lines.append(f"- 待审批 {p['side']} {p['quantity']} {p['symbol_canonical']} ≈{p['estimated_notional']}")
        acct = summary.get("account") or {}
        if acct.get("equity") is not None:
            lines.append(f"权益 {acct['equity']} 总盈亏 {acct.get('total_pnl')} 已实现 {acct.get('realized_pnl')} 手续费 {acct.get('fees_paid')}")
        if summary.get("risk_reason"):
            lines.append(f"风控：{summary['risk_reason']}")
        for err in errors[:5]:
            lines.append(f"错误：{err}")
        severity = Severity.WARNING if errors or summary["status"] == "RISK_REJECTED" else Severity.INFO
        self._notify(f"自动交易周期 / Auto trading cycle ({self.settings.exchange}/{self.settings.market})", "\n".join(lines), severity,
                     "auto_trader_cycle", {"cycle_id": summary["cycle_id"], "status": summary["status"]})

    # -- one cycle ---------------------------------------------------------------

    async def run_cycle(self, *, ts: float | None = None) -> dict:
        cycle_id = self.cycle_id_for(ts)
        started = ctl.now_ms()
        with self._conn() as conn:
            existing = ctl.get_cycle(conn, cycle_id)
            control = ctl.get_control(conn, default_mode=self.settings.default_mode)
            halted = kill_switch.is_halted(conn)
        mode = control["mode"]
        if existing and existing["status"] not in _RERUNNABLE:
            return {"cycle_id": cycle_id, "status": "SKIPPED", "reason": f"cycle already {existing['status']}", "mode": mode, "orders": [], "errors": []}

        summary: dict = {"cycle_id": cycle_id, "mode": mode, "started_at_ms": started, "orders": [], "errors": [], "plan": []}
        error = False
        if halted:
            summary["status"] = "HALTED"
        elif mode == ctl.MODE_PAUSED:
            summary["status"] = "PAUSED"
        else:
            try:
                stored_plan = existing.get("plan") if existing else None
                if stored_plan is not None and mode == ctl.MODE_AUTO:
                    plan = stored_plan  # crash recovery: identical intents -> executor dedupes
                else:
                    plan = await self.compute_plan()
                summary["plan"] = plan
                if not plan:
                    summary["status"] = "NO_ACTION"
                else:
                    passed, reason = self._batch_risk_check(plan)
                    if not passed:
                        summary["status"] = "RISK_REJECTED"
                        summary["risk_reason"] = reason
                    elif mode == ctl.MODE_APPROVAL:
                        self._create_pending_plan(cycle_id, plan)
                        summary["status"] = "PLAN_CREATED"
                    else:
                        with self._conn() as conn:
                            ctl.upsert_cycle(conn, cycle_id=cycle_id, exchange=self.settings.exchange, market=self.settings.market,
                                             mode=mode, status="RUNNING", started_at_ms=started, plan=plan)
                        results, errors = await self.execute_plan(plan, decision_prefix=f"auto:{cycle_id}")
                        summary["orders"], summary["errors"] = results, errors
                        summary["status"] = "ERROR" if errors else "COMPLETED"
                        error = bool(errors)
            except Exception as exc:  # noqa: BLE001 - one failed cycle must not kill the runner
                logger.exception("auto trader cycle %s failed", cycle_id)
                summary["status"] = "ERROR"
                summary["errors"].append(f"{type(exc).__name__}: {exc}")
                error = True

        summary["account"] = await self._account_summary()
        summary["finished_at_ms"] = ctl.now_ms()
        with self._conn() as conn:
            ctl.upsert_cycle(conn, cycle_id=cycle_id, exchange=self.settings.exchange, market=self.settings.market, mode=mode,
                             status=summary["status"], started_at_ms=started, finished_at_ms=summary["finished_at_ms"],
                             plan=summary["plan"] or None, summary=summary)
        self._record_outcome(summary, error=error)
        self._notify_cycle(summary)
        return summary

    def _create_pending_plan(self, cycle_id: str, plan: list[dict]) -> dict:
        now = ctl.now_ms()
        with self._conn() as conn:
            previous = ctl.get_plan(conn)
            if previous and previous.get("status") == ctl.PLAN_PENDING:
                previous["status"] = ctl.PLAN_SUPERSEDED
                previous["decided_at_ms"] = now
                ctl.save_plan(conn, previous)
            pending = {
                "plan_id": cycle_id,
                "cycle_id": cycle_id,
                "exchange": self.settings.exchange,
                "market": self.settings.market,
                "status": ctl.PLAN_PENDING,
                "created_at_ms": now,
                "expires_at_ms": now + int(self.settings.approval_ttl_seconds * 1000),
                "orders": plan,
            }
            ctl.save_plan(conn, pending)
        return pending

    # -- human-intervention polling ------------------------------------------------

    async def poll_control(self) -> None:
        with self._conn() as conn:
            flatten = ctl.get_flatten(conn)
            plan = ctl.expire_plan_if_needed(conn)
        if (flatten and flatten.get("status") == ctl.FLATTEN_REQUESTED
                and flatten.get("exchange") == self.settings.exchange and flatten.get("market") == self.settings.market):
            await self.flatten_all(flatten["request_id"])
        if (plan and plan.get("status") == ctl.PLAN_APPROVED
                and plan.get("exchange") == self.settings.exchange and plan.get("market") == self.settings.market):
            await self.execute_approved_plan(plan)

    async def execute_approved_plan(self, plan: dict) -> dict:
        cycle_id = plan["cycle_id"]
        with self._conn() as conn:
            halted = kill_switch.is_halted(conn)
            mode = ctl.get_control(conn, default_mode=self.settings.default_mode)["mode"]
        if halted or mode == ctl.MODE_PAUSED:
            return {"status": "WAITING", "reason": "halted" if halted else "paused"}
        started = ctl.now_ms()
        with self._conn() as conn:
            ctl.upsert_cycle(conn, cycle_id=cycle_id, exchange=self.settings.exchange, market=self.settings.market,
                             mode=ctl.MODE_APPROVAL, status="RUNNING", started_at_ms=started, plan=plan["orders"])
        results, errors = await self.execute_plan(plan["orders"], decision_prefix=f"auto:{cycle_id}")
        summary = {"cycle_id": cycle_id, "mode": ctl.MODE_APPROVAL, "status": "ERROR" if errors else "COMPLETED",
                   "orders": results, "errors": errors, "plan": plan["orders"], "approved_by": plan.get("decided_by"),
                   "started_at_ms": started}
        summary["account"] = await self._account_summary()
        summary["finished_at_ms"] = ctl.now_ms()
        with self._conn() as conn:
            current = ctl.get_plan(conn)
            if current and current.get("plan_id") == plan["plan_id"]:
                current.update(status=ctl.PLAN_EXECUTED, executed_at_ms=summary["finished_at_ms"], result={"orders": results, "errors": errors})
                ctl.save_plan(conn, current)
            ctl.upsert_cycle(conn, cycle_id=cycle_id, exchange=self.settings.exchange, market=self.settings.market,
                             mode=ctl.MODE_APPROVAL, status=summary["status"], started_at_ms=started,
                             finished_at_ms=summary["finished_at_ms"], summary=summary)
        self._record_outcome(summary, error=bool(errors))
        self._notify_cycle(summary)
        return summary

    async def flatten_all(self, request_id: str) -> dict:
        """Cancel open orders and close every position with market orders (risk gate +
        kill switch still apply). Mode is already PAUSED by the dashboard request."""
        errors: list[str] = []
        try:
            for order in await self.trading.get_open_orders():
                res = await self.executor.cancel_with_retry(order)
                if res.error:
                    errors.append(res.error)
            positions = await self.trading.get_positions()
            is_spot = self.settings.market == "spot"
            plan = []
            for pos in positions:
                if pos.quantity <= 0 or pos.side == PositionSide.FLAT:
                    continue
                plan.append({
                    "symbol": _symbol_to_dict(pos.symbol), "symbol_canonical": pos.symbol.canonical,
                    "side": "SELL" if pos.side == PositionSide.LONG else "BUY", "quantity": str(pos.quantity),
                    "reference_price": str(pos.entry_price), "current_quantity": str(_signed(pos)), "target_quantity": "0",
                    "reduce_only": not is_spot, "estimated_notional": str(pos.quantity * pos.entry_price),
                })
            results, exec_errors = await self.execute_plan(plan, decision_prefix=f"auto-flatten:{request_id}", respect_pause=False)
            errors.extend(exec_errors)
        except Exception as exc:  # noqa: BLE001
            results = []
            errors.append(f"{type(exc).__name__}: {exc}")
        result = {"orders": results, "errors": errors}
        with self._conn() as conn:
            ctl.finish_flatten(conn, request_id, ok=not errors, result=result)
        account = await self._account_summary()
        self._notify(
            "一键平仓已执行 / Flatten all executed" if not errors else "一键平仓部分失败 / Flatten all had errors",
            "\n".join([f"- {o['side']} {o['quantity']} {o['symbol_canonical']} -> {o['status']}" for o in results] + [f"错误：{e}" for e in errors[:5]]
                      + ([f"权益 {account.get('equity')}"] if account else [])),
            Severity.WARNING if errors else Severity.INFO, "auto_trader_flatten", {"request_id": request_id},
        )
        return result

    # -- loop --------------------------------------------------------------------

    async def run(self, stop_event: asyncio.Event) -> None:
        with self._conn() as conn:
            ctl.update_status(conn, running=True, pid=os.getpid(), exchange=self.settings.exchange, market=self.settings.market,
                              started_at_ms=ctl.now_ms(), heartbeat_ms=ctl.now_ms(), interval_seconds=self.settings.interval_seconds)
        try:
            while not stop_event.is_set():
                await self.run_cycle()
                next_at = self.next_cycle_time()
                with self._conn() as conn:
                    ctl.update_status(conn, next_cycle_at_ms=int(next_at * 1000), heartbeat_ms=ctl.now_ms())
                while not stop_event.is_set() and self._clock() < next_at:
                    try:
                        await self.poll_control()
                    except Exception:  # noqa: BLE001
                        logger.exception("auto trader control poll failed")
                    remaining = next_at - self._clock()
                    if remaining <= 0:
                        break
                    try:
                        await asyncio.wait_for(stop_event.wait(), timeout=min(self.settings.control_poll_seconds, remaining))
                    except asyncio.TimeoutError:
                        pass
                    with self._conn() as conn:
                        ctl.update_status(conn, heartbeat_ms=ctl.now_ms())
        finally:
            with self._conn() as conn:
                ctl.update_status(conn, running=False, stopped_at_ms=ctl.now_ms())


async def build_trading(exchange: str, market: str):
    from exchange_interface import registry

    try:  # real adapters register themselves on import
        importlib.import_module(f"adapters.{exchange}")
    except ImportError:
        pass
    pair = await registry.create_adapter_pair(exchange, market)
    return pair.trading


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Fully automatic trading runner (default: paper trading)")
    parser.add_argument("--once", action="store_true", help="run one cycle (plus pending approvals/flatten) and exit")
    args = parser.parse_args(argv)
    logging.basicConfig(level=os.environ.get("LOG_LEVEL", "INFO"), format="%(asctime)s %(levelname)s %(name)s: %(message)s")
    settings = AutoTraderSettings.from_env()
    try:
        check_live_allowed(settings.exchange, settings.allow_live)
    except LiveTradingRefused as exc:
        logger.error("%s", exc)
        return 3
    lock = SingleInstanceLock(settings.lock_path or f"{settings.db_path}.auto_trader.lock")
    if not lock.acquire():
        logger.error("另一个 auto_trader 实例已在运行（锁文件 %s）/ another runner holds the lock", lock.path)
        return 2

    async def _main() -> int:
        trading = await build_trading(settings.exchange, settings.market)
        trader = AutoTrader(trading, settings)
        logger.info("auto trader started: exchange=%s market=%s db=%s interval=%ss", settings.exchange, settings.market, settings.db_path, settings.interval_seconds)
        if args.once:
            await trader.poll_control()
            summary = await trader.run_cycle()
            logger.info("cycle %s -> %s", summary["cycle_id"], summary["status"])
            return 0 if summary["status"] != "ERROR" else 1
        stop = asyncio.Event()
        loop = asyncio.get_running_loop()
        for sig in (signal.SIGINT, signal.SIGTERM):
            try:
                loop.add_signal_handler(sig, stop.set)
            except (NotImplementedError, RuntimeError):  # pragma: no cover - non-POSIX
                pass
        await trader.run(stop)
        logger.info("auto trader stopped gracefully")
        return 0

    try:
        return asyncio.run(_main())
    except KeyboardInterrupt:
        return 0
    finally:
        lock.release()


if __name__ == "__main__":
    raise SystemExit(main())
