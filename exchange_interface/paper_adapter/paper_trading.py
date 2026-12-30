"""Paper-trading (模拟盘) ``TradingInterface``: real public prices, simulated fills.

Semantics
---------
* Prices come from an injectable :class:`~exchange_interface.paper_adapter.price_source.PriceSource`
  (default: Binance public REST ``bookTicker``, no API key).
* MARKET orders fill immediately: BUY at ``ask * (1 + slippage)``, SELL at
  ``bid * (1 - slippage)``, charged the taker fee (in the quote asset).
* LIMIT orders that are marketable on arrival fill immediately as taker (at the better
  of limit and touch price); otherwise they rest (funds/margin reserved) and fill at the
  limit price, maker fee, on a later poll (``get_order`` / ``get_open_orders`` /
  ``get_positions`` / ``get_balances`` / ``sync``) once the touch crosses them
  (BUY: ``ask <= limit``; SELL: ``bid >= limit``). IOC/FOK that cannot fill now EXPIRE.
* Spot: one wallet per asset, no shorting; a holding is also reported as a LONG
  ``Position`` (avg entry + realized PnL) so risk/reconciliation/dashboard code works.
* Perpetual (linear, USDT-margined, simplified cross margin): signed net position,
  realized PnL on reduce/flip, initial margin = notional / leverage, approximate
  liquidation price ``entry * (1 -/+ 1/leverage +/- mmr)``. No funding payments.
* State (balances, positions, orders, fees, PnL) is persisted to a JSON file (atomic
  replace, guarded by an ``fcntl`` file lock and re-read on every call) so restarts
  keep the paper account and several processes (auto trader, reconciliation service,
  dashboard) can share one paper account. ``state_path=None`` keeps it in memory.
"""
from __future__ import annotations

import json
import logging
import os
import time
from contextlib import contextmanager
from dataclasses import dataclass, field
from decimal import Decimal
from pathlib import Path
from typing import Iterator

from core.balance import Balance
from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import Position, PositionSide
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import (
    ExchangeError,
    InsufficientBalanceError,
    InvalidOrderParamsError,
    InvalidSymbolError,
    OrderNotFoundError,
)
from exchange_interface.paper_adapter.price_source import PriceSource, Quote, price_source_from_env
from exchange_interface.trading_interface import TradingInterface

try:  # POSIX only; on other platforms cross-process locking is skipped.
    import fcntl
except ImportError:  # pragma: no cover
    fcntl = None  # type: ignore[assignment]

logger = logging.getLogger(__name__)

_ZERO = Decimal("0")
_BPS = Decimal("10000")
_MAX_TRADES_KEPT = 2000


def _d(value) -> Decimal:
    return Decimal(str(value)) if value is not None else _ZERO


@dataclass
class PaperConfig:
    market: str = "spot"
    """``"spot"`` or ``"perpetual"``."""
    exchange_name: str = "paper"
    state_path: Path | None = None
    initial_quote: Decimal = Decimal("3000")
    quote_asset: str = "USDT"
    taker_fee_rate: Decimal = Decimal("0.001")
    maker_fee_rate: Decimal = Decimal("0.001")
    slippage_bps: Decimal = Decimal("2")
    leverage: Decimal = Decimal("1")
    maintenance_margin_rate: Decimal = Decimal("0.005")
    max_leverage: Decimal = Decimal("20")
    price_step: Decimal = Decimal("0.00000001")
    quantity_step: Decimal = Decimal("0.00001")
    min_notional: Decimal = Decimal("5")
    extra: dict = field(default_factory=dict)

    @classmethod
    def from_env(cls, market: str) -> "PaperConfig":
        e = lambda name, default=None: os.environ.get(name) or default  # noqa: E731 - empty == unset
        is_spot = market == "spot"
        default_dir = Path(e("PAPER_STATE_DIR", "data/paper"))
        path = e("PAPER_STATE_PATH_SPOT" if is_spot else "PAPER_STATE_PATH_PERPETUAL") or str(default_dir / f"paper_{market}.json")
        return cls(
            market=market,
            state_path=Path(path),
            initial_quote=Decimal(e("PAPER_INITIAL_USDT", "3000")),
            quote_asset=e("PAPER_QUOTE_ASSET", "USDT"),
            taker_fee_rate=Decimal(e("PAPER_TAKER_FEE_RATE", "0.001" if is_spot else "0.0005")),
            maker_fee_rate=Decimal(e("PAPER_MAKER_FEE_RATE", "0.001" if is_spot else "0.0002")),
            slippage_bps=Decimal(e("PAPER_SLIPPAGE_BPS", "2")),
            leverage=Decimal(e("PAPER_LEVERAGE", "1")),
            quantity_step=Decimal(e("PAPER_QTY_STEP", "0.00001")),
            min_notional=Decimal(e("PAPER_MIN_NOTIONAL", "5")),
        )


# ---------------------------------------------------------------------------
# Persistence
# ---------------------------------------------------------------------------


class _StateStore:
    def __init__(self, path: Path | None, initial: dict) -> None:
        self._path = Path(path) if path is not None else None
        self._initial = initial
        self._memory: dict | None = None

    def _fresh(self) -> dict:
        return json.loads(json.dumps(self._initial))

    def _load(self) -> dict:
        if self._path is None:
            if self._memory is None:
                self._memory = self._fresh()
            return self._memory
        if self._path.exists():
            with self._path.open("r", encoding="utf-8") as fh:
                return json.load(fh)
        return self._fresh()

    def _save(self, state: dict) -> None:
        if self._path is None:
            self._memory = state
            return
        self._path.parent.mkdir(parents=True, exist_ok=True)
        tmp = self._path.with_suffix(self._path.suffix + ".tmp")
        with tmp.open("w", encoding="utf-8") as fh:
            json.dump(state, fh, indent=1, sort_keys=True)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(tmp, self._path)

    @contextmanager
    def transaction(self, *, write: bool = True) -> Iterator[dict]:
        """Exclusive, synchronous (never spans an await) read-modify-write."""
        lock_fh = None
        if self._path is not None and fcntl is not None:
            self._path.parent.mkdir(parents=True, exist_ok=True)
            lock_fh = open(str(self._path) + ".lock", "a+")
            fcntl.flock(lock_fh, fcntl.LOCK_EX)
        try:
            state = self._load()
            yield state
            if write:
                self._save(state)
        finally:
            if lock_fh is not None:
                fcntl.flock(lock_fh, fcntl.LOCK_UN)
                lock_fh.close()


def _symbol_to_dict(symbol: Symbol) -> dict:
    return {
        "base": symbol.base,
        "quote": symbol.quote,
        "market_type": symbol.market_type.value,
        "exchange": symbol.exchange,
        "native_symbol": symbol.native_symbol,
    }


def _symbol_from_dict(d: dict) -> Symbol:
    return Symbol(
        base=d["base"], quote=d["quote"], market_type=MarketType(d["market_type"]),
        exchange=d["exchange"], native_symbol=d["native_symbol"],
    )


def _order_to_dict(order: Order, fee: Decimal = _ZERO) -> dict:
    return {
        "client_order_id": order.client_order_id,
        "exchange_order_id": order.exchange_order_id,
        "symbol": _symbol_to_dict(order.symbol),
        "side": order.side.value,
        "order_type": order.order_type.value,
        "quantity": str(order.quantity),
        "price": str(order.price) if order.price is not None else None,
        "time_in_force": order.time_in_force.value,
        "reduce_only": order.reduce_only,
        "status": order.status.value,
        "filled_quantity": str(order.filled_quantity),
        "average_fill_price": str(order.average_fill_price) if order.average_fill_price is not None else None,
        "created_at_ms": order.created_at.epoch_ms,
        "updated_at_ms": order.updated_at.epoch_ms,
        "rejection_reason": order.rejection_reason,
        "fee": str(fee),
    }


def _order_from_dict(d: dict) -> Order:
    return Order(
        client_order_id=d["client_order_id"],
        symbol=_symbol_from_dict(d["symbol"]),
        side=OrderSide(d["side"]),
        order_type=OrderType(d["order_type"]),
        quantity=Decimal(d["quantity"]),
        price=Decimal(d["price"]) if d.get("price") is not None else None,
        time_in_force=TimeInForce(d["time_in_force"]),
        reduce_only=bool(d.get("reduce_only", False)),
        exchange_order_id=d.get("exchange_order_id"),
        status=OrderStatus(d["status"]),
        filled_quantity=Decimal(d["filled_quantity"]),
        average_fill_price=Decimal(d["average_fill_price"]) if d.get("average_fill_price") is not None else None,
        created_at=Timestamp.from_ms(int(d["created_at_ms"])),
        updated_at=Timestamp.from_ms(int(d["updated_at_ms"])),
        rejection_reason=d.get("rejection_reason"),
    )


_OPEN = {OrderStatus.NEW.value, OrderStatus.PARTIALLY_FILLED.value}


class PaperTradingAdapter(TradingInterface):
    """Simulated exchange account driven by real (or injected) prices."""

    def __init__(self, config: PaperConfig | None = None, *, price_source: PriceSource | None = None) -> None:
        self.config = config or PaperConfig()
        if self.config.market not in {"spot", "perpetual"}:
            raise ValueError(f"unsupported paper market {self.config.market!r}")
        self.price_source = price_source or price_source_from_env(self.config.market)
        self._store = _StateStore(
            self.config.state_path,
            {
                "version": 1,
                "market": self.config.market,
                "quote_asset": self.config.quote_asset,
                "initial_quote": str(self.config.initial_quote),
                "cash": {self.config.quote_asset: str(self.config.initial_quote)},
                "positions": {},
                "orders": {},
                "next_order_id": 1,
                "realized_pnl": "0",
                "fees_paid": "0",
                "last_prices": {},
                "trades": [],
                "created_at_ms": int(time.time() * 1000),
            },
        )

    # -- helpers ---------------------------------------------------------------

    @property
    def is_spot(self) -> bool:
        return self.config.market == "spot"

    def _check_symbol(self, symbol: Symbol) -> None:
        expected = MarketType.SPOT if self.is_spot else MarketType.LINEAR_PERPETUAL
        if symbol.market_type != expected:
            raise InvalidSymbolError(f"paper {self.config.market} account cannot trade {symbol.canonical}")
        if symbol.quote != self.config.quote_asset:
            raise InvalidSymbolError(f"paper account only supports {self.config.quote_asset}-quoted symbols, got {symbol.canonical}")

    def _slip(self) -> Decimal:
        return self.config.slippage_bps / _BPS

    def _locked(self, state: dict) -> dict[str, Decimal]:
        """Funds reserved by resting orders, derived from the open orders themselves."""
        locked: dict[str, Decimal] = {}
        quote = self.config.quote_asset
        for od in state["orders"].values():
            if od["status"] not in _OPEN or od.get("price") is None:
                continue
            remaining = Decimal(od["quantity"]) - Decimal(od["filled_quantity"])
            price = Decimal(od["price"])
            if self.is_spot:
                if od["side"] == OrderSide.BUY.value:
                    locked[quote] = locked.get(quote, _ZERO) + remaining * price * (1 + self.config.maker_fee_rate)
                else:
                    base = od["symbol"]["base"]
                    locked[base] = locked.get(base, _ZERO) + remaining
            else:
                locked[quote] = locked.get(quote, _ZERO) + remaining * price / self.config.leverage
        return locked

    def _position_qty(self, state: dict, canonical: str) -> Decimal:
        pos = state["positions"].get(canonical)
        return _d(pos["qty"]) if pos else _ZERO

    def _unrealized(self, state: dict) -> Decimal:
        total = _ZERO
        for canonical, pos in state["positions"].items():
            q = _d(pos["qty"])
            mark = state["last_prices"].get(canonical)
            if q != 0 and mark is not None:
                total += (Decimal(mark) - _d(pos["entry"])) * q
        return total

    def _used_margin(self, state: dict) -> Decimal:
        return sum(
            (abs(_d(p["qty"])) * _d(p["entry"]) / self.config.leverage for p in state["positions"].values()),
            _ZERO,
        )

    # -- fills -----------------------------------------------------------------

    def _apply_fill(self, state: dict, od: dict, qty: Decimal, price: Decimal, *, is_maker: bool) -> None:
        symbol = od["symbol"]
        canonical = _symbol_from_dict(symbol).canonical
        quote = self.config.quote_asset
        cash = state["cash"]
        fee = qty * price * (self.config.maker_fee_rate if is_maker else self.config.taker_fee_rate)
        buy = od["side"] == OrderSide.BUY.value
        pos = state["positions"].setdefault(canonical, {"symbol": symbol, "qty": "0", "entry": "0", "realized_pnl": "0"})
        q, entry = _d(pos["qty"]), _d(pos["entry"])
        realized = _ZERO

        if self.is_spot:
            base = symbol["base"]
            if buy:
                cash[quote] = str(_d(cash.get(quote)) - qty * price - fee)
                cash[base] = str(_d(cash.get(base)) + qty)
                new_q = q + qty
                entry = (q * entry + qty * price) / new_q if new_q else _ZERO
            else:
                cash[base] = str(_d(cash.get(base)) - qty)
                cash[quote] = str(_d(cash.get(quote)) + qty * price - fee)
                realized = (price - entry) * qty
                new_q = q - qty
                if new_q == 0:
                    entry = _ZERO
        else:
            delta = qty if buy else -qty
            new_q = q + delta
            if q == 0 or (q > 0) == (delta > 0):
                entry = (abs(q) * entry + qty * price) / abs(new_q)
            else:
                closed = min(abs(delta), abs(q))
                realized = (price - entry) * closed * (1 if q > 0 else -1)
                if new_q == 0:
                    entry = _ZERO
                elif (new_q > 0) != (q > 0):
                    entry = price  # flipped: the remainder opened at this fill price
            cash[quote] = str(_d(cash.get(quote)) + realized - fee)

        pos["qty"], pos["entry"] = str(new_q), str(entry)
        pos["realized_pnl"] = str(_d(pos.get("realized_pnl")) + realized)
        if new_q == 0 and _d(pos["realized_pnl"]) == 0:
            state["positions"].pop(canonical, None)
        state["realized_pnl"] = str(_d(state["realized_pnl"]) + realized)
        state["fees_paid"] = str(_d(state["fees_paid"]) + fee)

        prev_filled = _d(od["filled_quantity"])
        prev_avg = _d(od.get("average_fill_price"))
        filled = prev_filled + qty
        od["average_fill_price"] = str((prev_filled * prev_avg + qty * price) / filled)
        od["filled_quantity"] = str(filled)
        od["fee"] = str(_d(od.get("fee")) + fee)
        od["status"] = OrderStatus.FILLED.value if filled >= _d(od["quantity"]) else OrderStatus.PARTIALLY_FILLED.value
        now_ms = int(time.time() * 1000)
        od["updated_at_ms"] = now_ms
        state["trades"].append({
            "client_order_id": od["client_order_id"], "symbol_canonical": canonical, "side": od["side"],
            "quantity": str(qty), "price": str(price), "fee": str(fee), "fee_asset": quote,
            "is_maker": is_maker, "realized_pnl": str(realized), "timestamp_ms": now_ms,
        })
        del state["trades"][:-_MAX_TRADES_KEPT]

    def _taker_price(self, side: OrderSide, quote: Quote) -> Decimal:
        if side == OrderSide.BUY:
            return quote.ask * (1 + self._slip())
        return quote.bid * (1 - self._slip())

    def _try_fill_resting(self, state: dict, od: dict, quote: Quote) -> None:
        limit = Decimal(od["price"])
        remaining = _d(od["quantity"]) - _d(od["filled_quantity"])
        if remaining <= 0:
            return
        if od["side"] == OrderSide.BUY.value and quote.ask <= limit:
            self._apply_fill(state, od, remaining, limit, is_maker=True)
        elif od["side"] == OrderSide.SELL.value and quote.bid >= limit:
            self._apply_fill(state, od, remaining, limit, is_maker=True)

    # -- validation ------------------------------------------------------------

    def _validate(self, state: dict, symbol: Symbol, side: OrderSide, order_type: OrderType, quantity: Decimal,
                  price: Decimal | None, reduce_only: bool, quote: Quote) -> None:
        if quantity <= 0:
            raise InvalidOrderParamsError("quantity must be positive")
        step = self.config.quantity_step
        if step > 0 and (quantity / step) != (quantity / step).to_integral_value():
            raise InvalidOrderParamsError(f"quantity {quantity} is not a multiple of lot step {step}")
        if order_type == OrderType.LIMIT and (price is None or price <= 0):
            raise InvalidOrderParamsError("LIMIT order requires a positive price")
        ref = price if order_type == OrderType.LIMIT else self._taker_price(side, quote)
        canonical = symbol.canonical
        pos_q = self._position_qty(state, canonical)
        closes_all = pos_q != 0 and quantity == abs(pos_q) and ((pos_q > 0) == (side == OrderSide.SELL))
        if quantity * ref < self.config.min_notional and not closes_all:
            raise InvalidOrderParamsError(f"order notional {quantity * ref} below min notional {self.config.min_notional}")
        locked = self._locked(state)
        quote_asset = self.config.quote_asset
        if self.is_spot:
            if side == OrderSide.SELL:
                free_base = _d(state["cash"].get(symbol.base)) - locked.get(symbol.base, _ZERO)
                if quantity > free_base:
                    raise InsufficientBalanceError(f"paper spot: sell {quantity} {symbol.base} exceeds free {free_base}")
            else:
                fee_rate = max(self.config.taker_fee_rate, self.config.maker_fee_rate)
                cost = quantity * ref * (1 + fee_rate)
                free_quote = _d(state["cash"].get(quote_asset)) - locked.get(quote_asset, _ZERO)
                if cost > free_quote:
                    raise InsufficientBalanceError(f"paper spot: buy cost {cost} exceeds free {quote_asset} {free_quote}")
            return
        delta = quantity if side == OrderSide.BUY else -quantity
        new_abs, cur_abs = abs(pos_q + delta), abs(pos_q)
        if reduce_only and (pos_q == 0 or (pos_q > 0) == (delta > 0) or quantity > cur_abs):
            raise InvalidOrderParamsError("reduce_only order would open or increase a position")
        if new_abs > cur_abs:
            added = (new_abs - cur_abs) if (pos_q + delta == 0 or (pos_q >= 0) == (pos_q + delta > 0)) else new_abs
            required = added * ref / self.config.leverage + quantity * ref * self.config.taker_fee_rate
            available = _d(state["cash"].get(quote_asset)) + self._unrealized(state) - self._used_margin(state) - locked.get(quote_asset, _ZERO)
            if required > available:
                raise InsufficientBalanceError(f"paper perpetual: required margin {required} exceeds available {available}")

    # -- TradingInterface ------------------------------------------------------

    async def place_order(
        self,
        symbol: Symbol,
        side: OrderSide,
        order_type: OrderType,
        quantity: Decimal,
        *,
        price: Decimal | None = None,
        time_in_force: TimeInForce = TimeInForce.GTC,
        client_order_id: str | None = None,
        reduce_only: bool = False,
    ) -> Order:
        self._check_symbol(symbol)
        if client_order_id:
            with self._store.transaction(write=False) as state:
                existing = state["orders"].get(client_order_id)
            if existing is not None:
                return _order_from_dict(existing)  # clientOrderId dedupe, like a real exchange
        quote = await self.price_source.get_quote(symbol)

        with self._store.transaction() as state:
            coid = client_order_id or f"paper-{state['next_order_id']}"
            if coid in state["orders"]:
                return _order_from_dict(state["orders"][coid])
            state["last_prices"][symbol.canonical] = str(quote.mid)
            self._validate(state, symbol, side, order_type, quantity, price, reduce_only, quote)
            order = Order(
                client_order_id=coid, symbol=symbol, side=side, order_type=order_type, quantity=quantity,
                price=price, time_in_force=time_in_force, reduce_only=reduce_only,
                exchange_order_id=f"P{state['next_order_id']}",
            )
            state["next_order_id"] += 1
            od = _order_to_dict(order)
            state["orders"][coid] = od
            if order_type == OrderType.MARKET:
                self._apply_fill(state, od, quantity, self._taker_price(side, quote), is_maker=False)
            else:
                touch = quote.ask if side == OrderSide.BUY else quote.bid
                marketable = touch <= price if side == OrderSide.BUY else touch >= price
                if marketable:
                    taker = self._taker_price(side, quote)
                    fill_price = min(price, taker) if side == OrderSide.BUY else max(price, taker)
                    self._apply_fill(state, od, quantity, fill_price, is_maker=False)
                elif time_in_force in (TimeInForce.IOC, TimeInForce.FOK):
                    od["status"] = OrderStatus.EXPIRED.value
            return _order_from_dict(od)

    async def cancel_order(self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None) -> Order:
        with self._store.transaction() as state:
            od = self._find(state, client_order_id, exchange_order_id)
            if od["status"] not in _OPEN:
                raise OrderNotFoundError(f"order {od['client_order_id']} is already terminal, cannot cancel")
            od["status"] = OrderStatus.CANCELED.value
            od["updated_at_ms"] = int(time.time() * 1000)
            return _order_from_dict(od)

    @staticmethod
    def _find(state: dict, client_order_id: str | None, exchange_order_id: str | None) -> dict:
        if client_order_id and client_order_id in state["orders"]:
            return state["orders"][client_order_id]
        if exchange_order_id:
            for od in state["orders"].values():
                if od.get("exchange_order_id") == exchange_order_id:
                    return od
        raise OrderNotFoundError("paper order not found for given identifiers")

    async def _match_open_orders(self, symbols: set[str] | None = None, *, refresh: set[str] | None = None) -> None:
        """Fetch quotes (outside the lock) and fill crossing resting orders / refresh marks."""
        with self._store.transaction(write=False) as state:
            wanted: dict[str, Symbol] = {}
            for od in state["orders"].values():
                if od["status"] in _OPEN:
                    sym = _symbol_from_dict(od["symbol"])
                    if symbols is None or sym.canonical in symbols:
                        wanted[sym.canonical] = sym
            for canonical in refresh or set():
                pos = state["positions"].get(canonical)
                if pos is not None:
                    wanted[canonical] = _symbol_from_dict(pos["symbol"])
        if not wanted:
            return
        quotes: dict[str, Quote] = {}
        for canonical, sym in wanted.items():
            try:
                quotes[canonical] = await self.price_source.get_quote(sym)
            except ExchangeError as exc:
                logger.warning("paper: quote for %s unavailable, resting orders not matched this poll: %s", canonical, exc)
        if not quotes:
            return
        with self._store.transaction() as state:
            for canonical, q in quotes.items():
                state["last_prices"][canonical] = str(q.mid)
            for od in state["orders"].values():
                if od["status"] in _OPEN and od.get("price") is not None:
                    canonical = _symbol_from_dict(od["symbol"]).canonical
                    if canonical in quotes:
                        self._try_fill_resting(state, od, quotes[canonical])

    async def sync(self) -> None:
        """Refresh marks for every held position and match every resting order."""
        with self._store.transaction(write=False) as state:
            held = {c for c, p in state["positions"].items() if _d(p["qty"]) != 0}
        await self._match_open_orders(None, refresh=held)

    async def get_order(self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None) -> Order:
        with self._store.transaction(write=False) as state:
            od = self._find(state, client_order_id, exchange_order_id)
            is_open = od["status"] in _OPEN
        if is_open:
            await self._match_open_orders({_symbol_from_dict(od["symbol"]).canonical})
            with self._store.transaction(write=False) as state:
                od = self._find(state, client_order_id, exchange_order_id)
        return _order_from_dict(od)

    async def get_open_orders(self, symbol: Symbol | None = None) -> list[Order]:
        await self._match_open_orders({symbol.canonical} if symbol is not None else None)
        with self._store.transaction(write=False) as state:
            return [
                _order_from_dict(od) for od in state["orders"].values()
                if od["status"] in _OPEN and (symbol is None or _symbol_from_dict(od["symbol"]).canonical == symbol.canonical)
            ]

    def _position_obj(self, state: dict, canonical: str, pos: dict) -> Position | None:
        q, entry = _d(pos["qty"]), _d(pos["entry"])
        if q == 0:
            return None
        mark = state["last_prices"].get(canonical)
        upnl = (Decimal(mark) - entry) * q if mark is not None else _ZERO
        lev = self.config.leverage
        liq = None
        if not self.is_spot:
            mmr = self.config.maintenance_margin_rate
            liq = entry * (1 - 1 / lev + mmr) if q > 0 else entry * (1 + 1 / lev - mmr)
            liq = max(liq, _ZERO)
        return Position(
            symbol=_symbol_from_dict(pos["symbol"]),
            side=PositionSide.LONG if q > 0 else PositionSide.SHORT,
            quantity=abs(q),
            entry_price=entry,
            updated_at=Timestamp.now(),
            unrealized_pnl=upnl,
            realized_pnl=_d(pos.get("realized_pnl")),
            leverage=None if self.is_spot else lev,
            margin_mode=None if self.is_spot else MarginMode.CROSS,
            liquidation_price=liq,
        )

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        await self._match_open_orders()
        with self._store.transaction(write=False) as state:
            out = []
            for canonical, pos in state["positions"].items():
                if symbol is not None and canonical != symbol.canonical:
                    continue
                p = self._position_obj(state, canonical, pos)
                if p is not None:
                    out.append(p)
            return out

    async def get_balances(self) -> list[Balance]:
        await self._match_open_orders()
        now = Timestamp.now()
        with self._store.transaction(write=False) as state:
            locked = self._locked(state)
            quote = self.config.quote_asset
            if not self.is_spot:
                wallet = _d(state["cash"].get(quote))
                reserved = self._used_margin(state) + locked.get(quote, _ZERO)
                return [Balance(asset=quote, free=wallet - reserved, locked=reserved, updated_at=now)]
            out = []
            for asset, total in sorted(state["cash"].items()):
                total_d = _d(total)
                if total_d == 0 and asset != quote:
                    continue
                lk = locked.get(asset, _ZERO)
                out.append(Balance(asset=asset, free=total_d - lk, locked=lk, updated_at=now))
            return out

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        self._check_symbol(symbol)
        precision = PrecisionSpec(
            price=PrecisionRule(step=self.config.price_step),
            quantity=PrecisionRule(step=self.config.quantity_step, min_value=self.config.quantity_step),
            min_notional=self.config.min_notional,
        )
        perpetual = None
        if not self.is_spot:
            perpetual = PerpetualDetails(
                contract_multiplier=Decimal("1"),
                default_margin_mode=MarginMode.CROSS,
                max_leverage=self.config.max_leverage,
                funding=FundingSchedule(interval_hours=8),
                maintenance_margin_rate=self.config.maintenance_margin_rate,
                liquidation_fee_rate=Decimal("0"),
            )
        return ContractSpec(symbol=symbol, precision=precision, is_active=True, perpetual=perpetual)

    async def set_leverage(self, symbol: Symbol, leverage: Decimal) -> None:
        if self.is_spot:
            return None
        if leverage <= 0 or leverage > self.config.max_leverage:
            raise InvalidOrderParamsError(f"leverage {leverage} outside (0, {self.config.max_leverage}]")
        self.config.leverage = Decimal(str(leverage))
        return None

    # -- paper-only extras -----------------------------------------------------

    async def account_summary(self, *, refresh: bool = True) -> dict:
        """Equity / PnL / fees snapshot (JSON-friendly strings)."""
        if refresh:
            try:
                await self.sync()
            except ExchangeError as exc:  # stale marks are acceptable for a summary
                logger.warning("paper: account summary using stale marks: %s", exc)
        with self._store.transaction(write=False) as state:
            quote = self.config.quote_asset
            cash = _d(state["cash"].get(quote))
            unrealized = self._unrealized(state)
            if self.is_spot:
                holdings = sum(
                    (_d(p["qty"]) * Decimal(state["last_prices"].get(c, p["entry"])) for c, p in state["positions"].items()),
                    _ZERO,
                )
                equity = cash + holdings
            else:
                equity = cash + unrealized
            initial = _d(state["initial_quote"])
            positions = []
            for c, p in state["positions"].items():
                obj = self._position_obj(state, c, p)
                if obj is not None:
                    positions.append({
                        "symbol_canonical": c, "side": obj.side.value, "quantity": str(obj.quantity),
                        "entry_price": str(obj.entry_price), "mark_price": state["last_prices"].get(c),
                        "unrealized_pnl": str(obj.unrealized_pnl), "realized_pnl": str(obj.realized_pnl),
                    })
            return {
                "exchange": self.config.exchange_name,
                "market": self.config.market,
                "quote_asset": quote,
                "initial_equity": str(initial),
                "cash": str(cash),
                "equity": str(equity),
                "total_pnl": str(equity - initial),
                "realized_pnl": state["realized_pnl"],
                "unrealized_pnl": str(unrealized),
                "fees_paid": state["fees_paid"],
                "positions": positions,
                "open_orders": sum(1 for od in state["orders"].values() if od["status"] in _OPEN),
                "trade_count": len(state["trades"]),
                "updated_at_ms": int(time.time() * 1000),
            }

    def margin_ratio(self) -> Decimal | None:
        """Equity / gross notional (higher is safer); ``None`` for spot. Flat -> large value."""
        if self.is_spot:
            return None
        with self._store.transaction(write=False) as state:
            gross = sum(
                (abs(_d(p["qty"])) * Decimal(state["last_prices"].get(c, p["entry"])) for c, p in state["positions"].items()),
                _ZERO,
            )
            equity = _d(state["cash"].get(self.config.quote_asset)) + self._unrealized(state)
        if gross == 0:
            return Decimal("999")
        return equity / gross
