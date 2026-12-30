"""Environment-driven configuration for the Bybit adapter.

Credentials are read **only** from environment variables -- never hardcode
an API key/secret anywhere in this package. Testnet is the default;
mainnet requires an explicit second confirmation flag so a missing or
forgotten env var can never silently send real orders to mainnet.

Environment variables
----------------------
BYBIT_API_KEY            API key (required for any authenticated call).
BYBIT_API_SECRET          API secret (required for any authenticated call).
BYBIT_TESTNET             "true"/"1"/"yes" (default) selects
                          ``api-testnet.bybit.com`` / the testnet
                          websocket hosts. Set to "false" to target
                          mainnet, but see BYBIT_USE_MAINNET below.
BYBIT_USE_MAINNET         Must ALSO be "true" for mainnet base URLs to be
                          used even when BYBIT_TESTNET=false. This is a
                          deliberate double-confirmation: one flag alone
                          is never enough to point this adapter at
                          mainnet / real funds.
BYBIT_RECV_WINDOW_MS      Optional override for the recv_window sent with
                          every signed request (default 5000).
BYBIT_DEMO                "true"/"1"/"yes" selects Bybit Demo Trading
                          (``api-demo.bybit.com``), which uses its own
                          separate API keys (ccxt's ``enableDemoTrading(True)``
                          / Nautilus ``BybitEnvironment.DEMO``). Takes
                          precedence over the testnet/mainnet flags.
"""
from __future__ import annotations

import os
from dataclasses import dataclass

from exchange_interface.common.env import env_bool


@dataclass(frozen=True)
class BybitEndpoints:
    """Base URLs for one Bybit network (testnet or mainnet)."""

    rest_base_url: str
    ws_public_spot_url: str
    ws_public_linear_url: str
    ws_private_url: str


# Public, documented Bybit V5 endpoints.
MAINNET = BybitEndpoints(
    rest_base_url="https://api.bybit.com",
    ws_public_spot_url="wss://stream.bybit.com/v5/public/spot",
    ws_public_linear_url="wss://stream.bybit.com/v5/public/linear",
    ws_private_url="wss://stream.bybit.com/v5/private",
)
TESTNET = BybitEndpoints(
    rest_base_url="https://api-testnet.bybit.com",
    ws_public_spot_url="wss://stream-testnet.bybit.com/v5/public/spot",
    ws_public_linear_url="wss://stream-testnet.bybit.com/v5/public/linear",
    ws_private_url="wss://stream-testnet.bybit.com/v5/private",
)
# Bybit Demo Trading (ccxt enableDemoTrading(True) / Nautilus BybitEnvironment.DEMO).
# Uses its own API keys, separate from both testnet and mainnet.
DEMO = BybitEndpoints(
    rest_base_url="https://api-demo.bybit.com",
    ws_public_spot_url="wss://stream-demo.bybit.com/v5/public/spot",
    ws_public_linear_url="wss://stream-demo.bybit.com/v5/public/linear",
    ws_private_url="wss://stream-demo.bybit.com/v5/private",
)


@dataclass(frozen=True)
class BybitConfig:
    """Resolved runtime configuration for the Bybit adapter."""

    api_key: str | None
    api_secret: str | None
    is_testnet: bool
    recv_window_ms: int
    is_demo: bool = False

    @staticmethod
    def from_env() -> "BybitConfig":
        is_demo = env_bool("BYBIT_DEMO", default=False)
        is_testnet_flag = env_bool("BYBIT_TESTNET", default=True)
        use_mainnet_confirmed = env_bool("BYBIT_USE_MAINNET", default=False)
        # Mainnet is only ever selected when BOTH BYBIT_TESTNET=false AND
        # BYBIT_USE_MAINNET=true are set. Any other combination (including
        # the all-defaults case) resolves to testnet.
        is_testnet = True if (is_testnet_flag or not use_mainnet_confirmed) else False
        recv_window = int(os.environ.get("BYBIT_RECV_WINDOW_MS", "5000"))
        return BybitConfig(
            api_key=os.environ.get("BYBIT_API_KEY"),
            api_secret=os.environ.get("BYBIT_API_SECRET"),
            is_testnet=is_testnet,
            recv_window_ms=recv_window,
            is_demo=is_demo,
        )

    @property
    def endpoints(self) -> BybitEndpoints:
        if self.is_demo:
            return DEMO
        return TESTNET if self.is_testnet else MAINNET
