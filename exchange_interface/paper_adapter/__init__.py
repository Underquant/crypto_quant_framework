"""Paper-trading (模拟盘) adapter: real public prices, simulated fills, persisted account.

See README.md section "全自动交易与模拟盘" and ``paper_trading.py`` for semantics.
"""
from exchange_interface.paper_adapter.paper_trading import PaperConfig, PaperTradingAdapter
from exchange_interface.paper_adapter.price_source import (
    BinancePublicPriceSource,
    PriceSource,
    Quote,
    StaticPriceSource,
    price_source_from_env,
)

__all__ = [
    "BinancePublicPriceSource",
    "PaperConfig",
    "PaperTradingAdapter",
    "PriceSource",
    "Quote",
    "StaticPriceSource",
    "price_source_from_env",
]
