"""Binance exchange adapter (Spot + USDT-M Linear Perpetual Futures).

Implements the abstract interfaces defined in ``exchange_interface``:

* :class:`exchange_interface.auth.AuthStrategy` -> :class:`.auth.BinanceHmacAuth`
* :class:`exchange_interface.trading_interface.TradingInterface` ->
  :class:`.spot_trading.BinanceSpotTradingAdapter`,
  :class:`.futures_trading.BinanceFuturesTradingAdapter`
* :class:`exchange_interface.market_data_interface.MarketDataInterface` ->
  :class:`.spot_market_data.BinanceSpotMarketDataAdapter`,
  :class:`.futures_market_data.BinanceFuturesMarketDataAdapter`

See ``adapters/binance/README.md`` for configuration, scope, and known
limitations. Everything defaults to Binance's public testnets
(testnet.binance.vision / testnet.binancefuture.com); switching to mainnet
requires an explicit ``BINANCE_USE_MAINNET=true`` environment variable (see
``config.py``) on top of ``BINANCE_TESTNET=false`` -- never flip to mainnet
by accident.
"""
