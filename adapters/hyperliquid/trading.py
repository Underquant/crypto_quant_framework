"""Hyperliquid TradingInterface implementations (spot + perpetual).

Hyperliquid's trading REST surface (``POST /exchange`` for mutating calls,
``POST /info`` for reads) is organized around integer asset indices rather
than symbol strings -- see ``symbols.py``. This module translates the
unified ``TradingInterface`` contract into that shape and back.

Key Hyperliquid-specific mappings implemented here (documented shape, not
verified against a live round trip -- see README "Known limitations"):

* **Market orders**: Hyperliquid's order action always carries a limit
  price; there is no separate "true market order" type exposed the way
  Binance/Bybit have one. A ``MARKET`` order in this adapter is translated
  into an aggressively-priced IOC limit order (price = reference mid price
  +/- a slippage buffer), which is the standard way every Hyperliquid SDK
  implements "market order" semantics. The reference mid price comes from
  ``POST /info {"type": "allMids"}``.
* **Idempotency**: Hyperliquid supports a client order id (``cloid``, a
  16-byte hex string). This adapter derives it from ``client_order_id`` by
  hashing (not transmitting the caller's string directly, since Hyperliquid
  requires a fixed-width hex format) and keeps a local
  ``client_order_id -> (asset_index, cloid, Order)`` map so a resubmission
  with the same ``client_order_id`` is detected locally before hitting the
  network, mirroring the mock adapter's idempotency contract exactly (see
  ``exchange_interface/mock_adapter/mock_trading.py``).
* **Margin mode / leverage**: Hyperliquid has no separate "set margin mode"
  call; ``updateLeverage`` takes both the leverage value and an
  ``isCross`` boolean in one call. ``set_margin_mode`` is implemented by
  resubmitting the last-known leverage with the new cross/isolated flag
  (Hyperliquid requires both fields every time), and ``set_leverage``
  defaults to cross margin if no mode has been set yet.
"""
from __future__ import annotations

import hashlib
import uuid
from decimal import ROUND_DOWN, ROUND_UP, Decimal

from core.balance import Balance
from core.contract import ContractSpec, MarginMode
from core.order import Order, OrderSide, OrderStatus, OrderType, TimeInForce
from core.position import Position, PositionSide
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.auth import AuthStrategy
from exchange_interface.errors import (
    InvalidOrderParamsError,
    InvalidSymbolError,
    OrderNotFoundError,
)
from exchange_interface.trading_interface import TradingInterface

from adapters.hyperliquid.http_client import HyperliquidRestClient
from adapters.hyperliquid.symbols import SymbolRegistry

_DEFAULT_MARKET_SLIPPAGE = Decimal("0.05")  # 5%, matches common Hyperliquid SDK defaults
_MAX_SIG_FIGS = 5
_PERP_MAX_DECIMALS = 6
_SPOT_MAX_DECIMALS = 8


def _fmt_decimal(value: Decimal) -> str:
    """Hyperliquid wire format: plain notation, no trailing zeros (signing hashes the exact string)."""
    text = format(value.normalize(), "f")
    return "0" if text in ("-0", "") else text


def _round_price(price: Decimal, max_decimals: int, *, round_up: bool) -> Decimal:
    """Round to at most 5 significant figures and ``max_decimals`` decimals (Hyperliquid tick rules)."""
    if price <= 0:
        raise InvalidOrderParamsError(f"cannot round non-positive price {price}")
    rounding = ROUND_UP if round_up else ROUND_DOWN
    sig_exp = price.adjusted() - (_MAX_SIG_FIGS - 1)
    exp = max(sig_exp, -max(max_decimals, 0))
    rounded = price.quantize(Decimal(1).scaleb(exp), rounding=rounding)
    if rounded.adjusted() > price.adjusted() and rounded.adjusted() - (_MAX_SIG_FIGS - 1) > exp:
        # Rounding up carried into a new digit (e.g. 99999.5 -> 100000); re-quantize to keep 5 sig figs.
        rounded = rounded.quantize(Decimal(1).scaleb(rounded.adjusted() - (_MAX_SIG_FIGS - 1)), rounding=rounding)
    return rounded


def _derive_cloid(client_order_id: str) -> str:
    """Map an arbitrary caller-supplied client_order_id to Hyperliquid's 16-byte hex cloid format."""
    digest = hashlib.sha256(client_order_id.encode()).digest()[:16]
    return "0x" + digest.hex()


class _HyperliquidTradingBase(TradingInterface):
    """Shared order bookkeeping + REST calls for Hyperliquid spot/perp trading."""

    def __init__(self, rest_client: HyperliquidRestClient, auth: AuthStrategy, registry: SymbolRegistry) -> None:
        self._rest = rest_client
        self._auth = auth
        self.registry = registry
        # client_order_id -> Order, mirrors the mock adapter's idempotency map.
        self._orders_by_coid: dict[str, Order] = {}
        self._cloid_to_coid: dict[str, str] = {}
        self._leverage_state: dict[str, tuple[Decimal, bool]] = {}  # symbol.canonical -> (leverage, is_cross)

    def _asset_index(self, symbol: Symbol) -> int:
        raise NotImplementedError

    def _max_price_decimals(self, symbol: Symbol) -> int:
        raise NotImplementedError

    def _user_address(self) -> str:
        return self._auth.identity()

    async def _reference_mid_price(self, symbol: Symbol) -> Decimal:
        payload = await self._rest.post_info({"type": "allMids"})
        mid = payload.get(symbol.native_symbol)
        if mid is None:
            raise InvalidOrderParamsError(
                f"no reference mid price available for {symbol.canonical}; cannot size a market order"
            )
        return Decimal(str(mid))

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
        if quantity <= 0:
            raise InvalidOrderParamsError("quantity must be positive")

        coid = client_order_id or f"hl-{uuid.uuid4().hex[:16]}"
        if coid in self._orders_by_coid:
            return self._orders_by_coid[coid]  # idempotent resubmission, mirrors mock adapter contract

        asset_index = self._asset_index(symbol)  # raises InvalidSymbolError for unknown symbols

        is_market = order_type == OrderType.MARKET
        if is_market:
            mid = await self._reference_mid_price(symbol)
            slip = _DEFAULT_MARKET_SLIPPAGE
            is_buy = side == OrderSide.BUY
            raw_price = mid * (Decimal("1") + slip) if is_buy else mid * (Decimal("1") - slip)
            order_price = _round_price(raw_price, self._max_price_decimals(symbol), round_up=is_buy)
            tif = "Ioc"
        else:
            if price is None:
                raise InvalidOrderParamsError("price is required for LIMIT orders")
            if time_in_force == TimeInForce.FOK:
                raise InvalidOrderParamsError("Hyperliquid does not support FOK time-in-force")
            order_price = price
            tif = {TimeInForce.GTC: "Gtc", TimeInForce.IOC: "Ioc"}[time_in_force]

        cloid = _derive_cloid(coid)
        order_payload = {
            "a": asset_index,
            "b": side == OrderSide.BUY,
            "p": _fmt_decimal(order_price),
            "s": _fmt_decimal(quantity),
            "r": reduce_only,
            "t": {"limit": {"tif": tif}},
            "c": cloid,
        }
        action = {"type": "order", "orders": [order_payload], "grouping": "na"}

        response = await self._rest.post_exchange(action)
        exchange_order_id, status, rejection, fill = self._parse_order_response(response)

        order = Order(
            client_order_id=coid,
            symbol=symbol,
            side=side,
            order_type=order_type,
            quantity=quantity,
            price=None if is_market else price,
            time_in_force=time_in_force,
            reduce_only=reduce_only,
            exchange_order_id=exchange_order_id,
            rejection_reason=rejection,
        )
        if status == OrderStatus.FILLED and fill is not None:
            self._apply_fill(order, fill[0], fill[1], is_ioc=is_market or tif == "Ioc")
        elif status is not None and status != order.status:
            order.transition_to(status)

        self._orders_by_coid[coid] = order
        if exchange_order_id is not None:
            self._cloid_to_coid[exchange_order_id] = coid
        return order

    @staticmethod
    def _apply_fill(order: Order, total_sz: Decimal, avg_px: Decimal | None, *, is_ioc: bool) -> None:
        order.filled_quantity = total_sz
        order.average_fill_price = avg_px
        if total_sz >= order.quantity:
            order.transition_to(OrderStatus.FILLED)
            return
        if total_sz > 0:
            order.transition_to(OrderStatus.PARTIALLY_FILLED)
        if is_ioc:
            # IOC remainder is canceled by the exchange immediately.
            order.transition_to(OrderStatus.CANCELED)

    @staticmethod
    def _parse_order_response(
        response: object,
    ) -> tuple[str | None, OrderStatus | None, str | None, tuple[Decimal, Decimal | None] | None]:
        """Parse Hyperliquid's /exchange order-placement response.

        Documented shape: ``{"status": "ok", "response": {"type": "order",
        "data": {"statuses": [{"resting": {"oid": 123}} | {"filled": {...}} |
        {"error": "..."}]}}}``. Defensive against missing keys since this
        has not been cross-checked against a live response in this
        environment.
        """
        if not isinstance(response, dict):
            return None, None, None, None
        statuses = (
            response.get("response", {}).get("data", {}).get("statuses", [])
            if isinstance(response.get("response"), dict)
            else []
        )
        if not statuses:
            return None, None, None, None
        entry = statuses[0]
        if "resting" in entry:
            return str(entry["resting"].get("oid")), OrderStatus.NEW, None, None
        if "filled" in entry:
            filled = entry["filled"] if isinstance(entry["filled"], dict) else {}
            total_sz = Decimal(str(filled.get("totalSz", "0")))
            avg_raw = filled.get("avgPx")
            avg_px = Decimal(str(avg_raw)) if avg_raw is not None and Decimal(str(avg_raw)) != 0 else None
            oid = filled.get("oid")
            return (str(oid) if oid is not None else None), OrderStatus.FILLED, None, (total_sz, avg_px)
        if "error" in entry:
            return None, OrderStatus.REJECTED, str(entry["error"]), None
        return None, None, None, None

    async def cancel_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        order = self._find_order(client_order_id, exchange_order_id)
        if order.is_terminal:
            raise OrderNotFoundError(f"order {order.client_order_id} is already terminal, cannot cancel")

        if not order.exchange_order_id:
            raise OrderNotFoundError(
                f"order {order.client_order_id} has no Hyperliquid oid; cannot cancel"
            )
        asset_index = self._asset_index(order.symbol)
        action = {"type": "cancel", "cancels": [{"a": asset_index, "o": int(order.exchange_order_id)}]}
        response = await self._rest.post_exchange(action)
        statuses = (
            response.get("response", {}).get("data", {}).get("statuses", [])
            if isinstance(response, dict) and isinstance(response.get("response"), dict)
            else []
        )
        if statuses and isinstance(statuses[0], str) and statuses[0].lower() != "success":
            raise OrderNotFoundError(f"Hyperliquid rejected cancel: {statuses[0]}")

        order.transition_to(OrderStatus.CANCELED)
        return order

    async def get_order(
        self, symbol: Symbol, *, client_order_id: str | None = None, exchange_order_id: str | None = None
    ) -> Order:
        return self._find_order(client_order_id, exchange_order_id)

    def _find_order(self, client_order_id: str | None, exchange_order_id: str | None) -> Order:
        if client_order_id and client_order_id in self._orders_by_coid:
            return self._orders_by_coid[client_order_id]
        if exchange_order_id and exchange_order_id in self._cloid_to_coid:
            return self._orders_by_coid[self._cloid_to_coid[exchange_order_id]]
        raise OrderNotFoundError("order not found for given identifiers")

    async def get_open_orders(self, symbol: Symbol | None = None) -> list[Order]:
        payload = await self._rest.post_info({"type": "openOrders", "user": self._user_address()})
        results: list[Order] = []
        for raw in payload if isinstance(payload, list) else []:
            coid = self._cloid_to_coid.get(str(raw.get("oid")))
            if coid and coid in self._orders_by_coid:
                results.append(self._orders_by_coid[coid])
        if symbol is not None:
            results = [o for o in results if o.symbol.canonical == symbol.canonical]
        return [o for o in results if not o.is_terminal]

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        raise NotImplementedError


class HyperliquidSpotTrading(_HyperliquidTradingBase):
    """Spot trading: order/cancel/query + spot wallet balances. No positions/leverage."""

    def _asset_index(self, symbol: Symbol) -> int:
        if symbol.market_type != MarketType.SPOT:
            raise InvalidSymbolError(f"{symbol.canonical} is not a spot symbol")
        return self.registry.spot_asset_index(symbol)

    def _max_price_decimals(self, symbol: Symbol) -> int:
        info = self.registry.spot_info(symbol.native_symbol)
        return _SPOT_MAX_DECIMALS - (info.sz_decimals if info is not None else 0)

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        return []  # spot has no leveraged positions; exposure is a wallet balance

    async def get_balances(self) -> list[Balance]:
        payload = await self._rest.post_info({"type": "spotClearinghouseState", "user": self._user_address()})
        balances: list[Balance] = []
        for raw in payload.get("balances", []) if isinstance(payload, dict) else []:
            total = Decimal(str(raw.get("total", "0")))
            hold = Decimal(str(raw.get("hold", "0")))
            balances.append(
                Balance(asset=raw.get("coin", "?"), free=total - hold, locked=hold, updated_at=Timestamp.now())
            )
        return balances

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        info = self.registry.spot_info(symbol.native_symbol)
        if info is None:
            raise InvalidSymbolError(f"unknown Hyperliquid spot pair: {symbol.native_symbol}")
        step = Decimal("1").scaleb(-info.sz_decimals)
        precision = PrecisionSpec(
            price=PrecisionRule(step=Decimal("0.0001")),
            quantity=PrecisionRule(step=step, min_value=step),
            min_notional=Decimal("10"),
        )
        return ContractSpec(symbol=symbol, precision=precision, is_active=True, perpetual=None)


class HyperliquidPerpTrading(_HyperliquidTradingBase):
    """Perpetual trading: order/cancel/query + positions/leverage. Margin model: cross/isolated per-asset."""

    def _asset_index(self, symbol: Symbol) -> int:
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a perpetual symbol")
        return self.registry.perp_asset_index(symbol)

    def _max_price_decimals(self, symbol: Symbol) -> int:
        info = self.registry.perp_info(symbol.native_symbol)
        return _PERP_MAX_DECIMALS - (info.sz_decimals if info is not None else 0)

    async def get_positions(self, symbol: Symbol | None = None) -> list[Position]:
        payload = await self._rest.post_info({"type": "clearinghouseState", "user": self._user_address()})
        positions: list[Position] = []
        for raw in payload.get("assetPositions", []) if isinstance(payload, dict) else []:
            pos_data = raw.get("position", {})
            coin = pos_data.get("coin")
            if not coin:
                continue
            size = Decimal(str(pos_data.get("szi", "0")))
            if size == 0:
                continue
            side = PositionSide.LONG if size > 0 else PositionSide.SHORT
            leverage_info = pos_data.get("leverage", {})
            sym = Symbol(base=coin, quote="USDC", market_type=MarketType.LINEAR_PERPETUAL, exchange="hyperliquid", native_symbol=coin)
            if symbol is not None and sym.canonical != symbol.canonical:
                continue
            positions.append(
                Position(
                    symbol=sym,
                    side=side,
                    quantity=abs(size),
                    entry_price=Decimal(str(pos_data.get("entryPx", "0"))),
                    updated_at=Timestamp.now(),
                    unrealized_pnl=Decimal(str(pos_data.get("unrealizedPnl", "0"))),
                    leverage=Decimal(str(leverage_info.get("value", "1"))),
                    margin_mode=MarginMode.CROSS if leverage_info.get("type") == "cross" else MarginMode.ISOLATED,
                    liquidation_price=(
                        Decimal(str(pos_data["liquidationPx"])) if pos_data.get("liquidationPx") is not None else None
                    ),
                    unrealized_funding=None,
                )
            )
        return positions

    async def get_balances(self) -> list[Balance]:
        payload = await self._rest.post_info({"type": "clearinghouseState", "user": self._user_address()})
        margin_summary = payload.get("marginSummary", {}) if isinstance(payload, dict) else {}
        account_value = Decimal(str(margin_summary.get("accountValue", "0")))
        used_margin = Decimal(str(margin_summary.get("totalMarginUsed", "0")))
        return [
            Balance(asset="USDC", free=account_value - used_margin, locked=used_margin, updated_at=Timestamp.now())
        ]

    async def get_trading_rules(self, symbol: Symbol) -> ContractSpec:
        info = self.registry.perp_info(symbol.native_symbol)
        if info is None:
            raise InvalidSymbolError(f"unknown Hyperliquid perp coin: {symbol.native_symbol}")
        step = Decimal("1").scaleb(-info.sz_decimals)
        precision = PrecisionSpec(
            price=PrecisionRule(step=Decimal("0.01")),
            quantity=PrecisionRule(step=step, min_value=step),
            min_notional=Decimal("10"),
        )
        from core.contract import FundingSchedule, PerpetualDetails

        return ContractSpec(
            symbol=symbol,
            precision=precision,
            is_active=True,
            perpetual=PerpetualDetails(
                contract_multiplier=Decimal("1"),
                default_margin_mode=MarginMode.CROSS,
                max_leverage=Decimal("50"),
                funding=FundingSchedule(interval_hours=1),
                maintenance_margin_rate=Decimal("0.01"),
                liquidation_fee_rate=Decimal("0.0"),
            ),
        )

    async def set_leverage(self, symbol: Symbol, leverage: Decimal) -> None:
        """Hyperliquid's updateLeverage requires BOTH leverage and isCross in one call.

        If set_margin_mode was never called for this symbol, defaults to
        cross margin (Hyperliquid's own default for new positions).
        """
        _, is_cross = self._leverage_state.get(symbol.canonical, (Decimal("1"), True))
        await self._update_leverage(symbol, leverage, is_cross)

    async def set_margin_mode(self, symbol: Symbol, margin_mode: MarginMode) -> None:
        """Maps the unified CROSS/ISOLATED concept onto Hyperliquid's per-call isCross flag.

        Hyperliquid has no standalone "set margin mode" action independent
        of leverage -- both are set together via updateLeverage. This
        resubmits the last-known leverage (or 1x if never set) with the new
        mode, which is the closest honest mapping of the unified interface
        semantics onto Hyperliquid's actual API shape.
        """
        leverage, _ = self._leverage_state.get(symbol.canonical, (Decimal("1"), True))
        await self._update_leverage(symbol, leverage, margin_mode == MarginMode.CROSS)

    async def _update_leverage(self, symbol: Symbol, leverage: Decimal, is_cross: bool) -> None:
        asset_index = self._asset_index(symbol)
        action = {"type": "updateLeverage", "asset": asset_index, "isCross": is_cross, "leverage": int(leverage)}
        await self._rest.post_exchange(action)
        self._leverage_state[symbol.canonical] = (leverage, is_cross)
