"""Hyperliquid MarketDataInterface implementations (spot + perpetual).

Transport: Hyperliquid pushes market data over one shared websocket
connection (``/ws``), with subscriptions distinguished by a ``type`` field
(``candle``, ``trades``, ``l2Book``, ``activeAssetCtx`` for funding) plus a
``coin`` identifying the instrument. One adapter instance owns one
``HyperliquidWebsocketClient`` and fans incoming channel messages out to the
registered per-symbol callbacks, exactly like the mock adapter's in-memory
fan-out but backed by a real socket.

Trading-rules / meta lookups use the public, unauthenticated ``POST /info``
REST endpoint (no AuthStrategy needed -- use ``exchange_interface.auth.NullAuth``
when constructing the REST client for market data only).

Both ``HyperliquidSpotMarketData`` and ``HyperliquidPerpMarketData`` share
nearly all of their logic (websocket plumbing, normalization); they differ
in how they resolve a ``Symbol`` to Hyperliquid's native coin/pair id and in
whether funding subscriptions are meaningful (spot: never; perpetual: yes).
"""
from __future__ import annotations

from decimal import Decimal
from typing import Any

from core.contract import ContractSpec, FundingSchedule, MarginMode, PerpetualDetails
from core.market_data import Candle, FundingEvent, OrderBookLevel, OrderBookSnapshot, Tick, TickSide
from core.precision import PrecisionRule, PrecisionSpec
from core.symbol import MarketType, Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import InvalidSymbolError
from exchange_interface.market_data_interface import (
    CandleCallback,
    ConnectionState,
    ConnectionStateCallback,
    FundingCallback,
    MarketDataInterface,
    OrderBookCallback,
    TickCallback,
)

from adapters.hyperliquid.http_client import HyperliquidRestClient
from adapters.hyperliquid.symbols import EXCHANGE_ID, PerpAssetInfo, SpotAssetInfo, SymbolRegistry
from adapters.hyperliquid.ws_client import HyperliquidWebsocketClient


class _HyperliquidMarketDataBase(MarketDataInterface):
    """Shared websocket plumbing + normalization for Hyperliquid market data."""

    def __init__(self, rest_client: HyperliquidRestClient, ws_url: str) -> None:
        self._rest = rest_client
        self._ws = HyperliquidWebsocketClient(ws_url)
        self._ws.set_message_handler(self._on_message)
        self.registry = SymbolRegistry()

        self._candle_subs: dict[tuple[str, str], list[CandleCallback]] = {}
        self._tick_subs: dict[str, list[TickCallback]] = {}
        self._orderbook_subs: dict[str, list[OrderBookCallback]] = {}
        self._funding_subs: dict[str, list[FundingCallback]] = {}
        self._coin_to_canonical: dict[str, str] = {}
        self._canonical_to_symbol: dict[str, Symbol] = {}

    # --- lifecycle -----------------------------------------------------

    async def connect(self) -> None:
        await self._ws.connect()

    async def disconnect(self) -> None:
        await self._ws.disconnect()

    def add_connection_state_callback(self, callback: ConnectionStateCallback) -> None:
        self._ws.add_state_callback(callback)

    # --- subscriptions ---------------------------------------------------

    def _native_coin(self, symbol: Symbol) -> str:
        raise NotImplementedError

    async def subscribe_candles(self, symbol: Symbol, interval: str, callback: CandleCallback) -> None:
        coin = self._native_coin(symbol)
        self._remember(symbol, coin)
        key = (coin, interval)
        is_new = key not in self._candle_subs
        self._candle_subs.setdefault(key, []).append(callback)
        if is_new:
            await self._ws.subscribe({"type": "candle", "coin": coin, "interval": interval})

    async def subscribe_ticks(self, symbol: Symbol, callback: TickCallback) -> None:
        coin = self._native_coin(symbol)
        self._remember(symbol, coin)
        is_new = coin not in self._tick_subs
        self._tick_subs.setdefault(coin, []).append(callback)
        if is_new:
            await self._ws.subscribe({"type": "trades", "coin": coin})

    async def subscribe_orderbook(self, symbol: Symbol, callback: OrderBookCallback, *, depth: int = 20) -> None:
        coin = self._native_coin(symbol)
        self._remember(symbol, coin)
        is_new = coin not in self._orderbook_subs
        self._orderbook_subs.setdefault(coin, []).append(callback)
        if is_new:
            await self._ws.subscribe({"type": "l2Book", "coin": coin, "nSigFigs": None, "mantissa": None})

    async def subscribe_funding(self, symbol: Symbol, callback: FundingCallback) -> None:
        raise InvalidSymbolError(f"{symbol.canonical} does not support funding subscriptions")

    async def unsubscribe(self, symbol: Symbol) -> None:
        coin = self._native_coin(symbol)
        for key in [k for k in self._candle_subs if k[0] == coin]:
            self._candle_subs.pop(key, None)
        self._tick_subs.pop(coin, None)
        self._orderbook_subs.pop(coin, None)
        self._funding_subs.pop(coin, None)
        await self._ws.unsubscribe({"type": "trades", "coin": coin})
        await self._ws.unsubscribe({"type": "l2Book", "coin": coin})

    def _remember(self, symbol: Symbol, coin: str) -> None:
        self._coin_to_canonical[coin] = symbol.canonical
        self._canonical_to_symbol[symbol.canonical] = symbol

    # --- message dispatch --------------------------------------------------

    async def _on_message(self, message: dict[str, Any]) -> None:
        channel = message.get("channel")
        data = message.get("data")
        if channel is None or data is None:
            return

        if channel == "candle":
            coin = data.get("s") or data.get("coin")
            symbol = self._resolve(coin)
            if symbol is None:
                return
            interval = data.get("i", "")
            candle = self.normalize_candle(data, symbol, interval)
            await self._deliver(self._candle_subs.get((coin, interval), []), candle)
        elif channel == "trades":
            for raw_trade in data if isinstance(data, list) else [data]:
                coin = raw_trade.get("coin")
                symbol = self._resolve(coin)
                if symbol is None:
                    continue
                tick = self.normalize_tick(raw_trade, symbol)
                await self._deliver(self._tick_subs.get(coin, []), tick)
        elif channel == "l2Book":
            coin = data.get("coin")
            symbol = self._resolve(coin)
            if symbol is None:
                return
            snapshot = self.normalize_orderbook(data, symbol)
            await self._deliver(self._orderbook_subs.get(coin, []), snapshot)
        elif channel == "activeAssetCtx":
            coin = data.get("coin")
            symbol = self._resolve(coin)
            if symbol is None:
                return
            event = self.normalize_funding(data, symbol)
            await self._deliver(self._funding_subs.get(coin, []), event)

    def _resolve(self, coin: str | None) -> Symbol | None:
        if coin is None:
            return None
        canonical = self._coin_to_canonical.get(coin)
        if canonical is None:
            return None
        return self._canonical_to_symbol.get(canonical)

    @staticmethod
    async def _deliver(callbacks: list[Any], message: Any) -> None:
        import asyncio

        for cb in callbacks:
            result = cb(message)
            if asyncio.iscoroutine(result):
                await result

    # --- normalization -------------------------------------------------
    # Field names below follow Hyperliquid's publicly documented websocket
    # payload shapes (candle: t/T/o/h/l/c/v/n ; trade: px/sz/side/time/tid ;
    # l2Book: levels as [[px,sz],...] for bids/asks). These have not been
    # cross-checked against a live feed in this environment -- see README.

    def normalize_candle(self, raw: dict[str, Any], symbol: Symbol, interval: str) -> Candle:
        return Candle(
            symbol=symbol,
            open_time=Timestamp.from_ms(int(raw["t"])),
            close_time=Timestamp.from_ms(int(raw["T"])),
            interval=interval,
            open=Decimal(str(raw["o"])),
            high=Decimal(str(raw["h"])),
            low=Decimal(str(raw["l"])),
            close=Decimal(str(raw["c"])),
            volume=Decimal(str(raw["v"])),
            trade_count=raw.get("n"),
            is_closed=True,
        )

    def normalize_tick(self, raw: dict[str, Any], symbol: Symbol) -> Tick:
        side = TickSide.BUY if raw.get("side") in ("B", "BUY", "buy") else TickSide.SELL
        return Tick(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(raw["time"])),
            price=Decimal(str(raw["px"])),
            quantity=Decimal(str(raw["sz"])),
            side=side,
            trade_id=str(raw.get("tid", raw.get("hash", ""))),
        )

    def normalize_orderbook(self, raw: dict[str, Any], symbol: Symbol) -> OrderBookSnapshot:
        levels = raw.get("levels", [[], []])
        raw_bids, raw_asks = (levels[0], levels[1]) if len(levels) == 2 else ([], [])
        bids = tuple(OrderBookLevel(Decimal(str(lvl["px"])), Decimal(str(lvl["sz"]))) for lvl in raw_bids)
        asks = tuple(OrderBookLevel(Decimal(str(lvl["px"])), Decimal(str(lvl["sz"]))) for lvl in raw_asks)
        return OrderBookSnapshot(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(raw.get("time", 0))),
            bids=bids,
            asks=asks,
            is_snapshot=True,
        )

    def normalize_funding(self, raw: dict[str, Any], symbol: Symbol) -> FundingEvent:
        funding_rate = raw.get("funding") or raw.get("fundingRate") or "0"
        next_funding = raw.get("nextFundingTime")
        return FundingEvent(
            symbol=symbol,
            timestamp=Timestamp.from_ms(int(raw.get("time", 0))),
            funding_rate=Decimal(str(funding_rate)),
            is_settled=raw.get("isSettled", True),
            next_funding_time=Timestamp.from_ms(int(next_funding)) if next_funding is not None else None,
        )


class HyperliquidSpotMarketData(_HyperliquidMarketDataBase):
    """Spot market data: candles/trades/orderbook. No funding (spot has none)."""

    def _native_coin(self, symbol: Symbol) -> str:
        if symbol.market_type != MarketType.SPOT:
            raise InvalidSymbolError(f"{symbol.canonical} is not a spot symbol")
        return symbol.native_symbol

    async def fetch_spot_universe(self) -> list[SpotAssetInfo]:
        """POST /info {"type": "spotMeta"} and populate self.registry + trading-rule cache.

        Returns the parsed list for callers (e.g. get_trading_rules in trading.py)
        that need precision/min-size info per asset.
        """
        payload = await self._rest.post_info({"type": "spotMeta"})
        infos: list[SpotAssetInfo] = []
        tokens = {t["index"]: t for t in payload.get("tokens", [])}
        for i, pair in enumerate(payload.get("universe", [])):
            token_indices = pair.get("tokens", [])
            if len(token_indices) != 2:
                continue
            base_tok = tokens.get(token_indices[0], {})
            quote_tok = tokens.get(token_indices[1], {})
            native_name = pair.get("name", f"@{i}")
            info = SpotAssetInfo(
                asset_index=10000 + i,
                base=base_tok.get("name", "?"),
                quote=quote_tok.get("name", "USDC"),
                native_pair_name=native_name,
                sz_decimals=base_tok.get("szDecimals", 8),
            )
            infos.append(info)
            self.registry.register_spot(info)
        return infos


class HyperliquidPerpMarketData(_HyperliquidMarketDataBase):
    """Perpetual market data: candles/trades/orderbook + funding (activeAssetCtx)."""

    def _native_coin(self, symbol: Symbol) -> str:
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a perpetual symbol")
        return symbol.native_symbol

    async def subscribe_funding(self, symbol: Symbol, callback: FundingCallback) -> None:
        if symbol.market_type != MarketType.LINEAR_PERPETUAL:
            raise InvalidSymbolError(f"{symbol.canonical} is not a perpetual symbol; funding not applicable")
        coin = self._native_coin(symbol)
        self._remember(symbol, coin)
        is_new = coin not in self._funding_subs
        self._funding_subs.setdefault(coin, []).append(callback)
        if is_new:
            await self._ws.subscribe({"type": "activeAssetCtx", "coin": coin})

    async def fetch_perp_universe(self) -> list[PerpAssetInfo]:
        """POST /info {"type": "meta"} and populate self.registry with the perp universe."""
        payload = await self._rest.post_info({"type": "meta"})
        infos: list[PerpAssetInfo] = []
        for i, entry in enumerate(payload.get("universe", [])):
            info = PerpAssetInfo(asset_index=i, coin=entry["name"], sz_decimals=entry.get("szDecimals", 4))
            infos.append(info)
            self.registry.register_perp(info)
        return infos

    async def fetch_funding_contract_spec(self, symbol: Symbol, precision: PrecisionSpec) -> ContractSpec:
        """Build a ContractSpec for a perp symbol using meta's maintenance margin / leverage fields.

        Hyperliquid's ``meta.universe[i]`` entries carry ``maxLeverage`` and
        implicit maintenance-margin conventions (half of the max-leverage's
        implied initial margin, per Hyperliquid's documented risk model) --
        this is a simplification; verify against the live ``meta``/``metaAndAssetCtxs``
        response shape before using these numbers for real risk calculations.
        """
        payload = await self._rest.post_info({"type": "meta"})
        entry = next((e for e in payload.get("universe", []) if e["name"] == symbol.native_symbol), None)
        if entry is None:
            raise InvalidSymbolError(f"unknown Hyperliquid perp coin: {symbol.native_symbol}")
        max_leverage = Decimal(str(entry.get("maxLeverage", 1)))
        return ContractSpec(
            symbol=symbol,
            precision=precision,
            is_active=not entry.get("isDelisted", False),
            perpetual=PerpetualDetails(
                contract_multiplier=Decimal("1"),
                default_margin_mode=MarginMode.CROSS,
                max_leverage=max_leverage,
                funding=FundingSchedule(interval_hours=1),  # Hyperliquid settles funding hourly
                maintenance_margin_rate=(Decimal("1") / max_leverage / Decimal("2")) if max_leverage else Decimal("0.5"),
                liquidation_fee_rate=Decimal("0.0"),  # Hyperliquid's liquidation fee model differs; see README
            ),
        )
