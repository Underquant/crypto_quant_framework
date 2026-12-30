"""Exchange / market-type factory & registry.

Strategy, risk, and execution code should not need to know "is this
Binance or Bybit" -- it should ask for "spot on binance" or "perpetual on
hyperliquid" and get back objects that satisfy
:class:`~exchange_interface.market_data_interface.MarketDataInterface` and
:class:`~exchange_interface.trading_interface.TradingInterface`. This
module is that lookup.

Usage
-----

>>> from exchange_interface.registry import create_adapter_pair
>>> pair = await create_adapter_pair("binance", "spot")
>>> await pair.market_data.connect()
>>> order = await pair.trading.place_order(...)

Credentials: every builder below defaults to building each adapter's own
``*Config.from_env()`` (so ``BINANCE_API_KEY`` / ``BYBIT_API_KEY`` /
``HYPERLIQUID_PRIVATE_KEY`` etc. are picked up exactly as documented in
each adapter's own README) -- this module adds no new credential-handling
behavior of its own, it only wires existing config/auth/client objects
together. Pass ``config=`` / ``auth=`` explicitly (every builder accepts
them as keyword overrides) to use test doubles or already-built objects,
exactly as the integration conformance suite
(``tests/integration/test_adapter_conformance.py``) does.

Safety note: none of this module makes a network call by itself.
Constructing an adapter pair never talks to an exchange; only calling
``market_data.connect()`` / any ``trading.*`` method does, and those
inherit each adapter's own testnet-by-default / double-confirmation-for-
mainnet gates unchanged (see each ``adapters/<exchange>/config.py``).
"""
from __future__ import annotations

from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any

from exchange_interface.market_data_interface import MarketDataInterface
from exchange_interface.trading_interface import TradingInterface

SPOT = "spot"
PERPETUAL = "perpetual"
_MARKET_ALIASES = {
    "spot": SPOT,
    "linear": PERPETUAL,
    "linear_perpetual": PERPETUAL,
    "perp": PERPETUAL,
    "perpetual": PERPETUAL,
    "futures": PERPETUAL,
}


@dataclass
class AdapterPair:
    """The two interface objects one (exchange, market) combination needs.

    Both objects are already wired to share whatever transport/auth/symbol
    state they need to share (e.g. the Hyperliquid pair shares one
    ``SymbolRegistry`` the way the adapter's own README documents) -- the
    caller never has to know the wiring details.
    """

    exchange: str
    market: str
    market_data: MarketDataInterface
    trading: TradingInterface


Builder = Callable[..., Awaitable[AdapterPair]]

_BUILDERS: dict[tuple[str, str], Builder] = {}


def _normalize_market(market: str) -> str:
    key = market.strip().lower()
    if key not in _MARKET_ALIASES:
        raise ValueError(f"unknown market type {market!r}; expected one of {sorted(set(_MARKET_ALIASES))}")
    return _MARKET_ALIASES[key]


def register(exchange: str, market: str) -> Callable[[Builder], Builder]:
    """Decorator used below to populate the registry. Not part of the public API."""

    def _decorator(fn: Builder) -> Builder:
        _BUILDERS[(exchange.strip().lower(), _normalize_market(market))] = fn
        return fn

    return _decorator


def available_adapters() -> list[tuple[str, str]]:
    """List every ``(exchange, market)`` pair this registry can build."""
    return sorted(_BUILDERS)


async def create_adapter_pair(exchange: str, market: str, **kwargs: Any) -> AdapterPair:
    """Build the (market_data, trading) pair for ``exchange`` + ``market``.

    Args:
        exchange: ``"mock"``, ``"paper"``, ``"binance"``, ``"bybit"``, or ``"hyperliquid"``.
        market: ``"spot"`` or ``"perpetual"`` (``"linear"``/``"futures"``/``"perp"``
            are accepted as synonyms for ``"perpetual"``).
        **kwargs: forwarded to the specific builder -- every builder accepts
            ``config=`` and/or ``auth=``/``rest=`` overrides for testing;
            see each builder function's body for exactly what it takes.

    Raises:
        ValueError: if no builder is registered for that combination.
    """
    key = (exchange.strip().lower(), _normalize_market(market))
    builder = _BUILDERS.get(key)
    if builder is None:
        raise ValueError(
            f"no adapter registered for exchange={exchange!r} market={market!r}; "
            f"available combinations: {available_adapters()}"
        )
    return await builder(**kwargs)


# --------------------------------------------------------------------------
# Mock adapter (always available, no credentials/network, used for local
# strategy/execution development per the root README section 4).
# --------------------------------------------------------------------------


@register("mock", "spot")
@register("mock", "perpetual")
async def _build_mock(**kwargs: Any) -> AdapterPair:
    from exchange_interface.mock_adapter.mock_market_data import MockMarketDataAdapter
    from exchange_interface.mock_adapter.mock_state import MockExchangeState
    from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter

    state = kwargs.get("state") or MockExchangeState()
    return AdapterPair(
        exchange="mock",
        market="mock",
        market_data=MockMarketDataAdapter(state),
        trading=MockTradingAdapter(state),
    )


# --------------------------------------------------------------------------
# Paper trading (模拟盘): real public prices, simulated fills, persisted account.
# Never sends an authenticated request; see exchange_interface/paper_adapter/.
# Accepts ``config=PaperConfig(...)`` and ``price_source=...`` overrides.
# --------------------------------------------------------------------------


async def _build_paper(market: str, **kwargs: Any) -> AdapterPair:
    from exchange_interface.mock_adapter.mock_market_data import MockMarketDataAdapter
    from exchange_interface.mock_adapter.mock_state import MockExchangeState
    from exchange_interface.paper_adapter.paper_trading import PaperConfig, PaperTradingAdapter

    config = kwargs.get("config") or PaperConfig.from_env(market)
    trading = PaperTradingAdapter(config, price_source=kwargs.get("price_source"))
    # Paper trading polls prices through its PriceSource; there is no streaming feed,
    # so the market-data half is an inert mock adapter that satisfies the interface.
    return AdapterPair(
        exchange="paper",
        market=market,
        market_data=MockMarketDataAdapter(MockExchangeState()),
        trading=trading,
    )


@register("paper", "spot")
async def _build_paper_spot(**kwargs: Any) -> AdapterPair:
    return await _build_paper(SPOT, **kwargs)


@register("paper", "perpetual")
async def _build_paper_perpetual(**kwargs: Any) -> AdapterPair:
    return await _build_paper(PERPETUAL, **kwargs)


# --------------------------------------------------------------------------
# Binance
# --------------------------------------------------------------------------


@register("binance", "spot")
async def _build_binance_spot(**kwargs: Any) -> AdapterPair:
    from adapters.binance.auth import BinanceHmacAuth
    from adapters.binance.config import BinanceConfig
    from adapters.binance.spot_market_data import BinanceSpotMarketDataAdapter
    from adapters.binance.spot_trading import BinanceSpotTradingAdapter

    config = kwargs.get("config") or BinanceConfig.from_env()
    auth = kwargs.get("auth") or BinanceHmacAuth(config.api_key, config.api_secret)
    endpoints = config.spot_endpoints
    return AdapterPair(
        exchange="binance",
        market="spot",
        market_data=BinanceSpotMarketDataAdapter(endpoints, auth=auth),
        trading=BinanceSpotTradingAdapter(endpoints, auth),
    )


@register("binance", "perpetual")
async def _build_binance_perpetual(**kwargs: Any) -> AdapterPair:
    from adapters.binance.auth import BinanceHmacAuth
    from adapters.binance.config import BinanceConfig
    from adapters.binance.futures_market_data import BinanceFuturesMarketDataAdapter
    from adapters.binance.futures_trading import BinanceFuturesTradingAdapter

    config = kwargs.get("config") or BinanceConfig.from_env()
    auth = kwargs.get("auth") or BinanceHmacAuth(config.api_key, config.api_secret)
    endpoints = config.futures_endpoints
    return AdapterPair(
        exchange="binance",
        market="perpetual",
        market_data=BinanceFuturesMarketDataAdapter(endpoints, auth=auth),
        trading=BinanceFuturesTradingAdapter(endpoints, auth),
    )


# --------------------------------------------------------------------------
# Bybit
# --------------------------------------------------------------------------


@register("bybit", "spot")
async def _build_bybit_spot(**kwargs: Any) -> AdapterPair:
    from adapters.bybit.auth import BybitHmacAuth
    from adapters.bybit.config import BybitConfig
    from adapters.bybit.market_data import BybitSpotMarketData
    from adapters.bybit.rest_client import BybitRestClient
    from adapters.bybit.trading import BybitSpotTrading

    config = kwargs.get("config") or BybitConfig.from_env()
    auth = kwargs.get("auth") or BybitHmacAuth(config.api_key, config.api_secret, config.recv_window_ms)
    rest = kwargs.get("rest") or BybitRestClient(config, auth)
    return AdapterPair(
        exchange="bybit",
        market="spot",
        market_data=BybitSpotMarketData(config, rest=rest),
        trading=BybitSpotTrading(config, auth, rest=rest),
    )


@register("bybit", "perpetual")
async def _build_bybit_perpetual(**kwargs: Any) -> AdapterPair:
    from adapters.bybit.auth import BybitHmacAuth
    from adapters.bybit.config import BybitConfig
    from adapters.bybit.market_data import BybitLinearMarketData
    from adapters.bybit.rest_client import BybitRestClient
    from adapters.bybit.trading import BybitLinearTrading

    config = kwargs.get("config") or BybitConfig.from_env()
    auth = kwargs.get("auth") or BybitHmacAuth(config.api_key, config.api_secret, config.recv_window_ms)
    rest = kwargs.get("rest") or BybitRestClient(config, auth)
    return AdapterPair(
        exchange="bybit",
        market="perpetual",
        market_data=BybitLinearMarketData(config, rest=rest),
        trading=BybitLinearTrading(config, auth, rest=rest),
    )


# --------------------------------------------------------------------------
# Hyperliquid
# --------------------------------------------------------------------------
#
# Hyperliquid's market-data and trading adapters share one SymbolRegistry
# (see adapters/hyperliquid/README.md's construction example) that is
# populated by an async "fetch universe" REST call -- so, unlike
# Binance/Bybit, building a usable Hyperliquid pair genuinely requires one
# network round trip (or, in tests, one call against a fake REST double)
# at construction time. Callers that only want the objects constructed
# without populating the registry yet can pass populate_registry=False and
# call ``market_data.fetch_spot_universe()`` / ``fetch_perp_universe()``
# themselves later.


@register("hyperliquid", "spot")
async def _build_hyperliquid_spot(**kwargs: Any) -> AdapterPair:
    from adapters.hyperliquid.auth import HyperliquidWalletAuth
    from adapters.hyperliquid.config import HyperliquidConfig
    from adapters.hyperliquid.http_client import HyperliquidRestClient
    from adapters.hyperliquid.market_data import HyperliquidSpotMarketData
    from adapters.hyperliquid.trading import HyperliquidSpotTrading

    config = kwargs.get("config") or HyperliquidConfig.from_env()
    auth = kwargs.get("auth") or HyperliquidWalletAuth(
        config.private_key_hex, signature_chain_id=config.signature_chain_id
    )
    rest = kwargs.get("rest") or HyperliquidRestClient(config.rest_url, auth)
    market_data = HyperliquidSpotMarketData(rest, config.ws_url)
    if kwargs.get("populate_registry", True):
        await market_data.fetch_spot_universe()
    trading = HyperliquidSpotTrading(rest, auth, market_data.registry)
    return AdapterPair(exchange="hyperliquid", market="spot", market_data=market_data, trading=trading)


@register("hyperliquid", "perpetual")
async def _build_hyperliquid_perpetual(**kwargs: Any) -> AdapterPair:
    from adapters.hyperliquid.auth import HyperliquidWalletAuth
    from adapters.hyperliquid.config import HyperliquidConfig
    from adapters.hyperliquid.http_client import HyperliquidRestClient
    from adapters.hyperliquid.market_data import HyperliquidPerpMarketData
    from adapters.hyperliquid.trading import HyperliquidPerpTrading

    config = kwargs.get("config") or HyperliquidConfig.from_env()
    auth = kwargs.get("auth") or HyperliquidWalletAuth(
        config.private_key_hex, signature_chain_id=config.signature_chain_id
    )
    rest = kwargs.get("rest") or HyperliquidRestClient(config.rest_url, auth)
    market_data = HyperliquidPerpMarketData(rest, config.ws_url)
    if kwargs.get("populate_registry", True):
        await market_data.fetch_perp_universe()
    trading = HyperliquidPerpTrading(rest, auth, market_data.registry)
    return AdapterPair(exchange="hyperliquid", market="perpetual", market_data=market_data, trading=trading)
