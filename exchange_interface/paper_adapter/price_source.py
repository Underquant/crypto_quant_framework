"""Price sources for the paper-trading adapter.

``BinancePublicPriceSource`` polls Binance's *public, unauthenticated* REST endpoints
(``bookTicker`` / ``klines``) through the existing ``adapters.binance.rest_client.
BinanceRestClient`` with ``NullAuth`` -- no API key is ever needed or sent. Several base
URLs can be configured; they are tried in order until one answers (useful where
``api.binance.com`` is blocked, e.g. mainland China networks: ``data-api.binance.vision``
serves the same public spot market data).

``StaticPriceSource`` is an in-memory source for tests / offline demos.
"""
from __future__ import annotations

import os
import time
from abc import ABC, abstractmethod
from dataclasses import dataclass
from decimal import Decimal

from core.market_data import Candle
from core.symbol import Symbol
from core.timestamp import Timestamp
from exchange_interface.errors import InvalidSymbolError, NetworkError

DEFAULT_SPOT_BASE_URL = "https://api.binance.com"
DEFAULT_SPOT_FALLBACK_BASE_URLS = "https://data-api.binance.vision"
DEFAULT_FUTURES_BASE_URL = "https://fapi.binance.com"


@dataclass(frozen=True, slots=True)
class Quote:
    bid: Decimal
    ask: Decimal
    timestamp_ms: int

    @property
    def mid(self) -> Decimal:
        return (self.bid + self.ask) / 2


def native_symbol(symbol: Symbol) -> str:
    return f"{symbol.base}{symbol.quote}".upper()


class PriceSource(ABC):
    @abstractmethod
    async def get_quote(self, symbol: Symbol) -> Quote:
        """Best bid/ask for ``symbol``. Raises an ``ExchangeError`` subclass on failure."""

    async def get_latest_candle(self, symbol: Symbol, interval: str) -> Candle | None:
        """Most recent *closed* candle, or ``None`` if this source has no candles."""
        return None

    async def close(self) -> None:
        return None


class StaticPriceSource(PriceSource):
    """In-memory prices keyed by native symbol (``"BTCUSDT"``). For tests/offline use."""

    def __init__(self, prices: dict[str, Decimal | str | int | float] | None = None, *, spread_bps: Decimal = Decimal("0")) -> None:
        self._quotes: dict[str, Quote] = {}
        self._spread_bps = Decimal(str(spread_bps))
        self.error: Exception | None = None
        self.calls = 0
        for key, price in (prices or {}).items():
            self.set_price(key, price)

    def set_price(self, key: str, price=None, *, bid=None, ask=None) -> None:
        if price is not None:
            p = Decimal(str(price))
            half = p * self._spread_bps / Decimal("20000")
            bid, ask = p - half, p + half
        self._quotes[key.upper()] = Quote(bid=Decimal(str(bid)), ask=Decimal(str(ask)), timestamp_ms=int(time.time() * 1000))

    async def get_quote(self, symbol: Symbol) -> Quote:
        self.calls += 1
        if self.error is not None:
            raise self.error
        q = self._quotes.get(native_symbol(symbol))
        if q is None:
            raise InvalidSymbolError(f"no static price for {native_symbol(symbol)}")
        return Quote(bid=q.bid, ask=q.ask, timestamp_ms=int(time.time() * 1000))


class BinancePublicPriceSource(PriceSource):
    """Unauthenticated Binance public REST price source (spot or USDT-M futures)."""

    def __init__(self, market: str, base_urls: list[str], *, timeout_seconds: float = 10.0) -> None:
        if not base_urls:
            raise ValueError("at least one base URL is required")
        self._futures = market != "spot"
        prefix = "/fapi/v1" if self._futures else "/api/v3"
        self._book_path = f"{prefix}/ticker/bookTicker"
        self._klines_path = f"{prefix}/klines"
        self._time_path = f"{prefix}/time"
        self._base_urls = [u.rstrip("/") for u in base_urls]
        self._timeout = timeout_seconds
        self._clients: dict = {}

    def _client(self, base_url: str):
        client = self._clients.get(base_url)
        if client is None:
            # Lazy import: aiohttp is only required when real public prices are used.
            from adapters.binance.rest_client import BinanceRestClient
            from exchange_interface.auth import NullAuth

            client = BinanceRestClient(base_url, NullAuth(), server_time_path=self._time_path, timeout_seconds=self._timeout)
            self._clients[base_url] = client
        return client

    async def _get(self, path: str, params: dict):
        last: Exception | None = None
        for url in self._base_urls:
            try:
                return await self._client(url).request("GET", path, params=params, signed=False)
            except NetworkError as exc:  # includes timeouts: try the next base URL
                last = exc
        raise NetworkError(f"all price base URLs failed ({', '.join(self._base_urls)}): {last}")

    async def get_quote(self, symbol: Symbol) -> Quote:
        data = await self._get(self._book_path, {"symbol": native_symbol(symbol)})
        bid, ask = Decimal(str(data["bidPrice"])), Decimal(str(data["askPrice"]))
        if bid <= 0 or ask <= 0:
            raise NetworkError(f"invalid book ticker for {native_symbol(symbol)}: {data}")
        return Quote(bid=bid, ask=ask, timestamp_ms=int(time.time() * 1000))

    async def get_latest_candle(self, symbol: Symbol, interval: str) -> Candle | None:
        rows = await self._get(self._klines_path, {"symbol": native_symbol(symbol), "interval": interval, "limit": 2})
        now_ms = int(time.time() * 1000)
        closed = [r for r in rows or [] if int(r[6]) < now_ms]
        if not closed:
            return None
        r = closed[-1]
        return Candle(
            symbol=symbol,
            open_time=Timestamp.from_ms(int(r[0])),
            close_time=Timestamp.from_ms(int(r[6])),
            interval=interval,
            open=Decimal(str(r[1])),
            high=Decimal(str(r[2])),
            low=Decimal(str(r[3])),
            close=Decimal(str(r[4])),
            volume=Decimal(str(r[5])),
            quote_volume=Decimal(str(r[7])),
            trade_count=int(r[8]),
            is_closed=True,
        )

    async def close(self) -> None:
        for client in self._clients.values():
            await client.close()
        self._clients.clear()


def _split(value: str) -> list[str]:
    return [v.strip() for v in value.split(",") if v.strip()]


def price_source_from_env(market: str) -> PriceSource:
    """``PAPER_PRICE_BASE_URL`` (+ ``PAPER_PRICE_FALLBACK_BASE_URLS``) for spot,
    ``PAPER_FUTURES_PRICE_BASE_URL`` (+ ``PAPER_FUTURES_PRICE_FALLBACK_BASE_URLS``) for
    perpetual. ``PAPER_PRICE_SOURCE=static`` with ``PAPER_STATIC_PRICES=BTCUSDT=60000,...``
    gives an offline source (demos only)."""
    e = lambda name, default=None: os.environ.get(name) or default  # noqa: E731 - empty == unset
    if e("PAPER_PRICE_SOURCE", "binance").strip().lower() == "static":
        prices = {}
        for item in _split(e("PAPER_STATIC_PRICES", "")):
            k, _, v = item.partition("=")
            prices[k.strip()] = Decimal(v.strip())
        return StaticPriceSource(prices)
    timeout = float(e("PAPER_PRICE_TIMEOUT_SECONDS", "10"))
    if market == "spot":
        urls = [e("PAPER_PRICE_BASE_URL", DEFAULT_SPOT_BASE_URL)] + _split(e("PAPER_PRICE_FALLBACK_BASE_URLS", DEFAULT_SPOT_FALLBACK_BASE_URLS))
    else:
        urls = [e("PAPER_FUTURES_PRICE_BASE_URL", DEFAULT_FUTURES_BASE_URL)] + _split(e("PAPER_FUTURES_PRICE_FALLBACK_BASE_URLS", ""))
    deduped = list(dict.fromkeys(u for u in urls if u))
    return BinancePublicPriceSource(market, deduped, timeout_seconds=timeout)


__all__ = ["BinancePublicPriceSource", "PriceSource", "Quote", "StaticPriceSource", "native_symbol", "price_source_from_env"]
