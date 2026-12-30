"""Environment-driven configuration for the Binance adapter.

Credentials are read **only** from environment variables -- never hardcode
an API key/secret anywhere in this package. Testnet is the default; mainnet
requires an explicit second confirmation flag so a missing/forgotten env
var can never silently send real orders to mainnet.

Environment variables
----------------------
BINANCE_API_KEY            API key (required for any authenticated call).
BINANCE_API_SECRET         API secret (required for any authenticated call).
BINANCE_TESTNET            "true"/"1"/"yes" (default) selects the public
                            testnets. Set to "false" to target mainnet, but
                            see BINANCE_USE_MAINNET below.
BINANCE_USE_MAINNET        Must ALSO be "true" for mainnet base URLs to be
                            used even when BINANCE_TESTNET=false. This is a
                            deliberate double-confirmation: one flag alone
                            is not enough to point this adapter at mainnet.
BINANCE_RECV_WINDOW_MS     Optional override for the recvWindow parameter
                            sent with every signed request (default 5000).
"""
from __future__ import annotations

import os
from dataclasses import dataclass

from exchange_interface.common.env import env_bool


@dataclass(frozen=True)
class BinanceEndpoints:
    """Base URLs for one Binance market (spot or USDT-M futures)."""

    rest_base_url: str
    ws_base_url: str


# Public, documented Binance endpoints.
SPOT_MAINNET = BinanceEndpoints(
    rest_base_url="https://api.binance.com",
    ws_base_url="wss://stream.binance.com:9443",
)
SPOT_TESTNET = BinanceEndpoints(
    rest_base_url="https://testnet.binance.vision",
    ws_base_url="wss://testnet.binance.vision",
)
FUTURES_MAINNET = BinanceEndpoints(
    rest_base_url="https://fapi.binance.com",
    ws_base_url="wss://fstream.binance.com",
)
FUTURES_TESTNET = BinanceEndpoints(
    rest_base_url="https://testnet.binancefuture.com",
    ws_base_url="wss://stream.binancefuture.com",
)


@dataclass(frozen=True)
class BinanceConfig:
    """Resolved runtime configuration for the Binance adapter."""

    api_key: str | None
    api_secret: str | None
    is_testnet: bool
    recv_window_ms: int

    @staticmethod
    def from_env() -> "BinanceConfig":
        is_testnet_flag = env_bool("BINANCE_TESTNET", default=True)
        use_mainnet_confirmed = env_bool("BINANCE_USE_MAINNET", default=False)
        # Mainnet is only ever selected when BOTH BINANCE_TESTNET=false AND
        # BINANCE_USE_MAINNET=true are set. Any other combination (including
        # the all-defaults case) resolves to testnet.
        is_testnet = True if (is_testnet_flag or not use_mainnet_confirmed) else False
        recv_window = int(os.environ.get("BINANCE_RECV_WINDOW_MS", "5000"))
        return BinanceConfig(
            api_key=os.environ.get("BINANCE_API_KEY"),
            api_secret=os.environ.get("BINANCE_API_SECRET"),
            is_testnet=is_testnet,
            recv_window_ms=recv_window,
        )

    @property
    def spot_endpoints(self) -> BinanceEndpoints:
        return SPOT_TESTNET if self.is_testnet else SPOT_MAINNET

    @property
    def futures_endpoints(self) -> BinanceEndpoints:
        return FUTURES_TESTNET if self.is_testnet else FUTURES_MAINNET
