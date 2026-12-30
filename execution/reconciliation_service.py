"""Independent, long-running reconciliation service.

Wraps :class:`execution.reconciliation.Reconciler` (all comparison / kill-switch /
persistence logic lives there -- this module adds only scheduling, failure
counting, alert formatting and debouncing):

* every ``interval_seconds`` (default 60) runs ``Reconciler.reconcile_once()`` with
  ``compare_local_positions=True`` (exchange positions vs. positions derived from the
  local ``orders`` table via ``execution.position_aggregator``);
* on discrepancies the Reconciler flips the kill switch (if ``auto_halt``), and this
  service sends ONE bilingual (中文/English) alert with a per-item diff summary;
* if the exchange is unreachable ``failure_threshold`` (default 3) consecutive times,
  sends a reconciliation-failure alert;
* identical alerts are not re-sent within ``debounce_seconds`` (default 600).

CLI: ``python -m execution.reconciliation_service`` (see ``ServiceSettings.from_env``
and ``.env.example`` for the RECON_* variables).
"""
from __future__ import annotations

import argparse
import asyncio
import logging
import os
import time
from dataclasses import dataclass
from decimal import Decimal
from pathlib import Path
from typing import Callable

from execution.reconciliation import ReconciliationReport, Reconciler
from notifications.base import EventType, Severity

logger = logging.getLogger(__name__)

_MAX_ITEMS_IN_ALERT = 20


def _fmt_discrepancy(d: dict) -> str:
    t = d.get("type", "unknown")
    if t == "position_local_mismatch":
        return (f"- [仓位/position] {d['symbol_canonical']}: 本地/local={d['local_quantity']} "
                f"交易所/exchange={d['exchange_quantity']} 差额/diff={d['diff']}")
    if t == "position_mismatch":
        diff = Decimal(d["exchange_quantity"]) - Decimal(d["previous_recorded_quantity"])
        return (f"- [仓位快照/position vs snapshot] {d['symbol_canonical']}: 本地/local={d['previous_recorded_quantity']} "
                f"交易所/exchange={d['exchange_quantity']} 差额/diff={diff}")
    if t == "balance_mismatch":
        diff = Decimal(d["exchange_total"]) - Decimal(d["previous_recorded_total"])
        return (f"- [余额/balance] {d['asset']}: 本地/local={d['previous_recorded_total']} "
                f"交易所/exchange={d['exchange_total']} 差额/diff={diff}")
    if t == "order_state_mismatch":
        return (f"- [订单/order] {d['client_order_id']}: 本地/local={d['local_status']}({d['local_filled_quantity']}) "
                f"交易所/exchange={d['exchange_status']}({d['exchange_filled_quantity']})")
    if t == "order_unconfirmable":
        return f"- [订单无法确认/order unconfirmable] {d['client_order_id']}"
    return f"- [{t}]"


def _discrepancy_key(discrepancies: list[dict]) -> str:
    return "discrepancy:" + "|".join(sorted(_fmt_discrepancy(d) for d in discrepancies))


@dataclass
class ServiceSettings:
    exchange: str = "mock"
    db_path: str = "data/execution.sqlite"
    interval_seconds: float = 60.0
    position_abs_tolerance: Decimal = Decimal("0.00000001")
    position_rel_tolerance: Decimal = Decimal("0")
    balance_tolerance: Decimal = Decimal("0.00000001")
    auto_halt: bool = True
    failure_threshold: int = 3
    debounce_seconds: float = 600.0

    @classmethod
    def from_env(cls) -> "ServiceSettings":
        e = os.environ.get
        return cls(
            exchange=e("RECON_EXCHANGE", "mock"),
            db_path=e("RECON_DB_PATH", "data/execution.sqlite"),
            interval_seconds=float(e("RECON_INTERVAL_SECONDS", "60")),
            position_abs_tolerance=Decimal(e("RECON_POSITION_ABS_TOLERANCE", "0.00000001")),
            position_rel_tolerance=Decimal(e("RECON_POSITION_REL_TOLERANCE", "0")),
            balance_tolerance=Decimal(e("RECON_BALANCE_TOLERANCE", "0.00000001")),
            auto_halt=e("RECON_AUTO_HALT", "true").strip().lower() in {"1", "true", "yes", "on"},
            failure_threshold=int(e("RECON_FAILURE_THRESHOLD", "3")),
            debounce_seconds=float(e("RECON_ALERT_DEBOUNCE_SECONDS", "600")),
        )


class ReconciliationService:
    def __init__(
        self,
        trading,
        *,
        exchange: str,
        db_path: Path | str,
        interval_seconds: float = 60.0,
        position_abs_tolerance: Decimal = Decimal("0.00000001"),
        position_rel_tolerance: Decimal = Decimal("0"),
        balance_tolerance: Decimal = Decimal("0.00000001"),
        auto_halt: bool = True,
        failure_threshold: int = 3,
        debounce_seconds: float = 600.0,
        dispatcher=None,
        clock: Callable[[], float] = time.monotonic,
    ) -> None:
        self.exchange = exchange
        self.interval_seconds = interval_seconds
        self.failure_threshold = max(1, failure_threshold)
        self.debounce_seconds = debounce_seconds
        self._dispatcher = dispatcher
        self._clock = clock
        self.reconciler = Reconciler(
            trading,
            exchange=exchange,
            db_path=db_path,
            balance_tolerance=balance_tolerance,
            position_tolerance=position_abs_tolerance,
            position_rel_tolerance=position_rel_tolerance,
            compare_local_positions=True,
            auto_halt=auto_halt,
            notify=False,
        )
        self.consecutive_failures = 0
        self._last_sent: dict[str, float] = {}
        self._stop = asyncio.Event()

    @classmethod
    def from_settings(cls, trading, settings: ServiceSettings, **kwargs) -> "ReconciliationService":
        return cls(
            trading,
            exchange=settings.exchange,
            db_path=settings.db_path,
            interval_seconds=settings.interval_seconds,
            position_abs_tolerance=settings.position_abs_tolerance,
            position_rel_tolerance=settings.position_rel_tolerance,
            balance_tolerance=settings.balance_tolerance,
            auto_halt=settings.auto_halt,
            failure_threshold=settings.failure_threshold,
            debounce_seconds=settings.debounce_seconds,
            **kwargs,
        )

    def _get_dispatcher(self):
        if self._dispatcher is not None:
            return self._dispatcher
        from notifications.config import get_dispatcher

        return get_dispatcher()

    def _alert(self, key: str, **notify_kwargs) -> bool:
        """Send unless an identical alert (same ``key``) was sent within the debounce
        window. Never raises. Returns True if an alert was dispatched."""
        now = self._clock()
        last = self._last_sent.get(key)
        if last is not None and now - last < self.debounce_seconds:
            logger.info("reconciliation alert debounced (sent %.0fs ago)", now - last)
            return False
        self._last_sent[key] = now
        try:
            self._get_dispatcher().notify(**notify_kwargs)
        except Exception:  # noqa: BLE001 - alerting must never break the loop
            logger.exception("reconciliation alert dispatch failed")
        return True

    async def run_once(self) -> ReconciliationReport | None:
        """One reconciliation pass. Returns the report, or ``None`` if the pass failed
        (e.g. exchange unreachable). Never raises (except on cancellation)."""
        try:
            report = await self.reconciler.reconcile_once()
        except Exception as exc:  # noqa: BLE001
            self.consecutive_failures += 1
            logger.warning(
                "reconciliation pass failed (%d consecutive) for %s: %s",
                self.consecutive_failures, self.exchange, type(exc).__name__,
            )
            if self.consecutive_failures >= self.failure_threshold:
                self._alert(
                    f"failure:{type(exc).__name__}",
                    event_type=EventType.RECONCILIATION_FAILURE,
                    title=f"对账失败 / Reconciliation failing ({self.exchange})",
                    message=(
                        f"连续 {self.consecutive_failures} 次无法完成对账（交易所不可达？）\n"
                        f"Reconciliation failed {self.consecutive_failures} consecutive times "
                        f"(exchange unreachable?). Last error: {type(exc).__name__}"
                    ),
                    severity=Severity.CRITICAL,
                    context={"exchange": self.exchange, "consecutive_failures": self.consecutive_failures},
                )
            return None

        self.consecutive_failures = 0
        if not report.is_clean:
            lines = [_fmt_discrepancy(d) for d in report.discrepancies]
            if len(lines) > _MAX_ITEMS_IN_ALERT:
                lines = lines[:_MAX_ITEMS_IN_ALERT] + [f"... (+{len(lines) - _MAX_ITEMS_IN_ALERT})"]
            halt_line = (
                "已触发 Kill Switch，新订单暂停 / Kill switch ENGAGED, new orders paused"
                if report.halted
                else "未自动暂停交易 (auto_halt=False) / trading NOT halted"
            )
            self._alert(
                _discrepancy_key(report.discrepancies),
                event_type=EventType.RECONCILIATION_DISCREPANCY,
                title=f"对账偏差 / Reconciliation mismatch ({self.exchange})",
                message=f"共 {len(report.discrepancies)} 处偏差 / {len(report.discrepancies)} discrepancy(ies):\n"
                + "\n".join(lines) + f"\n{halt_line}",
                severity=Severity.CRITICAL,
                context={"exchange": self.exchange, "discrepancy_count": len(report.discrepancies), "halted": report.halted},
            )
        return report

    async def run(self) -> None:
        """Loop until :meth:`stop` is called."""
        self._stop.clear()
        while not self._stop.is_set():
            await self.run_once()
            try:
                await asyncio.wait_for(self._stop.wait(), timeout=self.interval_seconds)
            except asyncio.TimeoutError:
                pass

    def stop(self) -> None:
        self._stop.set()


async def _build_trading(exchange: str, market: str):
    import importlib

    from exchange_interface import registry

    try:  # real adapters register themselves on import
        importlib.import_module(f"adapters.{exchange}")
    except ImportError:
        pass
    pair = await registry.create_adapter_pair(exchange, market)
    return pair.trading


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Periodic exchange-vs-local reconciliation service")
    parser.add_argument("--once", action="store_true", help="run a single pass and exit")
    args = parser.parse_args(argv)
    logging.basicConfig(level=os.environ.get("LOG_LEVEL", "INFO"))
    settings = ServiceSettings.from_env()

    async def _main() -> int:
        trading = await _build_trading(settings.exchange, os.environ.get("RECON_MARKET", "perpetual"))
        service = ReconciliationService.from_settings(trading, settings)
        if args.once:
            report = await service.run_once()
            return 0 if report is not None and report.is_clean else 1
        try:
            await service.run()
        except asyncio.CancelledError:
            service.stop()
        return 0

    try:
        return asyncio.run(_main())
    except KeyboardInterrupt:
        return 0


if __name__ == "__main__":
    raise SystemExit(main())
