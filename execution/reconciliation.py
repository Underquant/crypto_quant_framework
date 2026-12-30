"""Startup + periodic reconciliation: compare exchange truth against local SQLite state.

Call ``reconcile_once()`` once at process startup (before accepting any new order
submissions through ``SqliteOrderExecutor.execute()``, ideally) and again on whatever
periodic schedule the deployment chooses -- this module does not start its own timer.
``run_periodically()`` is an optional convenience loop; see ``execution/README.md`` for
how to wire this into the ``agent_management`` skill's scheduler, a cron job, or a
simple ``asyncio`` task instead, none of which this module decides for the caller.

Known limitation (restated in execution/README.md): :class:`~exchange_interface.trading_interface.TradingInterface`
exposes no "recent trade history" method -- only ``get_open_orders``, ``get_positions``,
``get_balances``, and ``get_order``. There is no independent exchange-side fills feed to
cross-check local fills against. Fill reconciliation here is therefore limited to
comparing each locally-open order's recorded ``filled_quantity`` against what
``get_order()`` reports *right now*, not against an independent list of
exchange-reported fills. This is a real, intentional gap, not an oversight: closing it
would require a new ``TradingInterface`` method, implemented and tested against a real
exchange trade-history endpoint -- out of scope for this delivery, which has no network
access to verify such a thing against a real exchange anyway (see root
``DELIVERY_NOTES.md``).
"""
from __future__ import annotations

import asyncio
import logging
from dataclasses import dataclass, field
from decimal import Decimal
from pathlib import Path

from core.timestamp import Timestamp
from exchange_interface.trading_interface import TradingInterface
from execution import kill_switch as execution_kill_switch
from execution import storage as execution_storage
from notifications.base import EventType, Severity
from notifications.config import get_dispatcher

logger = logging.getLogger(__name__)


@dataclass
class ReconciliationReport:
    at_ms: int
    discrepancies: list[dict] = field(default_factory=list)
    halted: bool = False

    @property
    def is_clean(self) -> bool:
        return not self.discrepancies


class Reconciler:
    """Compares exchange-reported balances/positions/open-orders against the local
    SQLite record for one (exchange, trading-account) pair, and persists a snapshot +
    an append-only log entry on every pass. Any discrepancy flips the shared kill switch
    (``execution/kill_switch.py``) -- discrepancies are never silently logged and
    ignored; new order submission is paused until a human clears the switch.
    """

    def __init__(
        self,
        trading: TradingInterface,
        *,
        exchange: str,
        db_path: Path | str,
        balance_tolerance: Decimal = Decimal("0.00000001"),
        position_tolerance: Decimal = Decimal("0.00000001"),
        position_rel_tolerance: Decimal = Decimal("0"),
        compare_local_positions: bool = False,
        auto_halt: bool = True,
        notify: bool = True,
    ) -> None:
        """``compare_local_positions=True`` additionally compares every exchange
        position against the locally-derived account position
        (``execution.position_aggregator.aggregate_account_positions``, i.e. what this
        process's own recorded fills say the position should be), not only against the
        previous snapshot. A position diff counts only if it exceeds BOTH
        ``position_tolerance`` (absolute) and ``position_rel_tolerance`` x
        max(|local|, |exchange|). ``auto_halt=False`` records/alerts discrepancies
        without flipping the kill switch. ``notify=False`` suppresses this class's own
        discrepancy alert (used by ``execution.reconciliation_service``, which sends its
        own debounced alert instead).
        """
        self._trading = trading
        self._exchange = exchange
        self._db_path = Path(db_path)
        self._balance_tolerance = balance_tolerance
        self._position_tolerance = position_tolerance
        self._position_rel_tolerance = position_rel_tolerance
        self._compare_local_positions = compare_local_positions
        self._auto_halt = auto_halt
        self._notify = notify

    def _position_diff_exceeds(self, a: Decimal, b: Decimal) -> bool:
        diff = abs(a - b)
        if diff <= self._position_tolerance:
            return False
        return diff > self._position_rel_tolerance * max(abs(a), abs(b))

    @staticmethod
    def _signed_qty(pos) -> Decimal:
        side = getattr(pos.side, "value", pos.side)
        return -pos.quantity if side == "SHORT" else pos.quantity

    async def reconcile_once(self) -> ReconciliationReport:
        at_ms = Timestamp.now().epoch_ms
        discrepancies: list[dict] = []

        balances = await self._trading.get_balances()
        positions = await self._trading.get_positions()
        open_orders = await self._trading.get_open_orders()
        open_orders_by_coid = {o.client_order_id: o for o in open_orders}

        with execution_storage.connect(self._db_path) as conn:
            # --- Orders: every locally-open order must match the exchange's live view --
            local_open_rows = execution_storage.list_open_order_rows(conn, exchange=self._exchange)
            for row in local_open_rows:
                coid = row["client_order_id"]
                local_order = execution_storage.row_to_order(row)
                exchange_order = open_orders_by_coid.get(coid)
                if exchange_order is None:
                    # Not in the open-orders list -- it may simply have reached a
                    # terminal state since we last recorded it (filled/canceled/
                    # rejected/expired), not actually be missing. Confirm with a direct
                    # query before calling this a discrepancy.
                    try:
                        exchange_order = await self._trading.get_order(local_order.symbol, client_order_id=coid)
                    except Exception as exc:  # noqa: BLE001 - any failure here IS the discrepancy
                        discrepancies.append(
                            {
                                "type": "order_unconfirmable",
                                "client_order_id": coid,
                                "detail": f"local status={local_order.status.value}, exchange query failed: {exc}",
                            }
                        )
                        continue
                execution_storage.upsert_order(conn, exchange_order, exchange=self._exchange)
                if (
                    exchange_order.status != local_order.status
                    or exchange_order.filled_quantity != local_order.filled_quantity
                ):
                    discrepancies.append(
                        {
                            "type": "order_state_mismatch",
                            "client_order_id": coid,
                            "local_status": local_order.status.value,
                            "exchange_status": exchange_order.status.value,
                            "local_filled_quantity": str(local_order.filled_quantity),
                            "exchange_filled_quantity": str(exchange_order.filled_quantity),
                        }
                    )

            # --- Balances & positions: compare against the last local snapshot, if any --
            previous_snapshot = execution_storage.get_latest_account_snapshot(conn, exchange=self._exchange)
            # Balances/positions legitimately move when this account traded since the
            # previous snapshot (e.g. execution/auto_trader.py running between passes);
            # only an UNEXPLAINED change -- no local order activity since then -- is a
            # discrepancy. Traded positions are still checked against the locally derived
            # positions below (compare_local_positions).
            traded_since_snapshot = previous_snapshot is not None and conn.execute(
                "SELECT 1 FROM orders WHERE exchange = ? AND updated_at_ms >= ? LIMIT 1",
                (self._exchange, int(previous_snapshot["snapshot_at_ms"])),
            ).fetchone() is not None
            if previous_snapshot is not None and not traded_since_snapshot:
                prev_balances = {
                    b["asset"]: Decimal(b["free"]) + Decimal(b["locked"]) for b in previous_snapshot["balances_json"]
                }
                for bal in balances:
                    prev_total = prev_balances.get(bal.asset)
                    if prev_total is not None and abs(bal.total - prev_total) > self._balance_tolerance:
                        discrepancies.append(
                            {
                                "type": "balance_mismatch",
                                "asset": bal.asset,
                                "previous_recorded_total": str(prev_total),
                                "exchange_total": str(bal.total),
                            }
                        )
                prev_positions = {
                    p["symbol_canonical"]: Decimal(p["quantity"]) for p in previous_snapshot["positions_json"]
                }
                for pos in positions:
                    prev_qty = prev_positions.get(pos.symbol.canonical)
                    if prev_qty is not None and self._position_diff_exceeds(pos.quantity, prev_qty):
                        discrepancies.append(
                            {
                                "type": "position_mismatch",
                                "symbol_canonical": pos.symbol.canonical,
                                "previous_recorded_quantity": str(prev_qty),
                                "exchange_quantity": str(pos.quantity),
                            }
                        )
            if self._compare_local_positions:
                from execution import position_aggregator

                local_positions = {
                    canonical: self._signed_qty(p)
                    for canonical, p in position_aggregator.aggregate_account_positions(conn, exchange=self._exchange).items()
                }
                exchange_positions: dict[str, Decimal] = {}
                for pos in positions:
                    exchange_positions[pos.symbol.canonical] = (
                        exchange_positions.get(pos.symbol.canonical, Decimal("0")) + self._signed_qty(pos)
                    )
                for canonical in sorted(set(local_positions) | set(exchange_positions)):
                    local_qty = local_positions.get(canonical, Decimal("0"))
                    exch_qty = exchange_positions.get(canonical, Decimal("0"))
                    if self._position_diff_exceeds(local_qty, exch_qty):
                        discrepancies.append(
                            {
                                "type": "position_local_mismatch",
                                "symbol_canonical": canonical,
                                "local_quantity": str(local_qty),
                                "exchange_quantity": str(exch_qty),
                                "diff": str(exch_qty - local_qty),
                            }
                        )

            # Note: an *absent* previous snapshot (first run ever for this exchange)
            # intentionally produces no balance/position discrepancies -- there is
            # nothing stale to compare against yet. The snapshot taken below becomes
            # the baseline the next pass compares against.

            # Persist this pass's balances/positions as the new ``account_snapshots``
            # baseline. This is the only writer of that table in the whole project (see
            # execution/README.md "Reconciliation" and web_dashboard/README.md's
            # allocation section for why that makes this call load-bearing for the
            # dashboard's account_notional_cap, not just a bookkeeping nicety).
            #
            # Deliberately wrapped in its own try/except, separate from the
            # discrepancy-detection code above and the kill-switch/log-append code
            # below: a failure writing this snapshot (disk full, a JSON-encoding edge
            # case, whatever) must never prevent this pass's already-computed
            # discrepancies from flipping the kill switch and being logged/alerted --
            # that core job (reconcile_once's actual safety responsibility) does not
            # depend on this write succeeding. The cost of a failed write here is only
            # that the *next* pass's balance/position comparison has nothing fresh to
            # compare against (same as a first-ever run, see the comment above) and
            # that account_notional_cap stays stale/unavailable until a later pass
            # succeeds -- a degraded dashboard feature, not a masked trading risk.
            try:
                execution_storage.upsert_account_snapshot(
                    conn, exchange=self._exchange, at_ms=at_ms, balances=balances, positions=positions
                )
            except Exception:  # noqa: BLE001 - never let this block halt/log below
                logger.exception(
                    "failed to persist account_snapshots row for exchange=%r at_ms=%d; "
                    "reconciliation's discrepancy detection/kill-switch result above is unaffected, "
                    "but account_notional_cap and the next pass's balance/position baseline stay stale "
                    "until a later reconcile_once() call succeeds",
                    self._exchange,
                    at_ms,
                )

            halted = False
            if discrepancies and self._auto_halt:
                halted = True
                execution_kill_switch.set_halted(
                    conn,
                    True,
                    reason=(
                        f"reconciliation at {at_ms} found {len(discrepancies)} discrepancy(ies) "
                        "for exchange="
                        f"{self._exchange!r}; new order submission paused pending manual review"
                    ),
                )
            execution_storage.append_reconciliation_log(
                conn, exchange=self._exchange, at_ms=at_ms, discrepancies=discrepancies, triggered_halt=halted
            )

        if discrepancies:
            logger.warning(
                "reconciliation found %d discrepancy(ies) for %s: %s", len(discrepancies), self._exchange, discrepancies
            )
            if self._notify:
                self._notify_discrepancies(at_ms, discrepancies)

        return ReconciliationReport(at_ms=at_ms, discrepancies=discrepancies, halted=halted)

    async def run_periodically(self, interval_seconds: float, *, stop_event: asyncio.Event | None = None) -> None:
        """Optional convenience loop: calls ``reconcile_once()`` every ``interval_seconds``,
        forever (or until ``stop_event`` is set). Not started automatically by anything in
        this package -- the caller (a long-running execution process, or a task wired
        through the ``agent_management`` skill / an external cron) decides whether and how
        to run this at all.

        A pass that *finds discrepancies* is not an exception -- it is reported via the
        normal ``reconcile_once()`` return value and logged, exactly like a manually
        triggered call. Only an unexpected exception (e.g. a programming error, or every
        exchange call itself raising) is caught here, logged, and swallowed so that one
        bad pass does not kill the whole loop.
        """
        while stop_event is None or not stop_event.is_set():
            try:
                await self.reconcile_once()
            except Exception:  # noqa: BLE001
                logger.exception("reconcile_once() raised; will retry on the next interval")
            await asyncio.sleep(interval_seconds)

    def _notify_discrepancies(self, at_ms: int, discrepancies: list[dict]) -> None:
        """Best-effort alert carrying a *summary* of what reconciliation found --
        deliberately not the raw discrepancy dicts verbatim: those already contain
        nothing resembling an API key/secret (they are order ids/quantities/statuses,
        see the dict literals built above), but a summary keeps the message short and
        readable in a chat client regardless, rather than dumping a potentially long
        JSON blob into someone's phone notification. ``execution.kill_switch.set_halted``
        (called above, when ``halted`` is True) already fires its own generic
        "kill switch triggered" alert -- this is a second, more specific one carrying
        the actual discrepancy breakdown, per this task's objective asking for the
        reconciliation alert to include a detail summary.

        Wrapped in its own broad ``try/except`` so a notification problem can never
        affect reconciliation itself -- the snapshot/log rows above are already
        committed by the time this runs.
        """
        try:
            type_counts: dict[str, int] = {}
            for d in discrepancies:
                t = str(d.get("type", "unknown"))
                type_counts[t] = type_counts.get(t, 0) + 1
            summary_lines = [f"- {t}: {count}" for t, count in sorted(type_counts.items())]
            message = (
                f"\u4ea4\u6613\u6240={self._exchange} \u5bf9\u8d26\u65f6\u95f4={at_ms} "
                f"\u5171\u53d1\u73b0 {len(discrepancies)} \u5904\u504f\u5dee\uff1a\n" + "\n".join(summary_lines)
            )
            get_dispatcher().notify(
                event_type=EventType.RECONCILIATION_DISCREPANCY,
                title=f"\u5bf9\u8d26\u53d1\u73b0\u504f\u5dee\uff08{self._exchange}\uff09",
                message=message,
                severity=Severity.CRITICAL,
                context={"exchange": self._exchange, "discrepancy_count": len(discrepancies), "types": type_counts},
            )
        except Exception:  # noqa: BLE001 - never let a notification problem affect reconciliation
            logger.exception("notification dispatch failed after reconciliation discrepancies; reconciliation result was already persisted")
