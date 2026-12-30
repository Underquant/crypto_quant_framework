"""Hyperliquid endpoint configuration and environment-variable wiring.

Testnet is the default and the only mode this adapter will use unless the
caller explicitly opts into mainnet via an environment variable -- this is
intentional (see README "Safety defaults").
"""
from __future__ import annotations

import os
from dataclasses import dataclass

TESTNET_REST_URL = "https://api.hyperliquid-testnet.xyz"
TESTNET_WS_URL = "wss://api.hyperliquid-testnet.xyz/ws"
MAINNET_REST_URL = "https://api.hyperliquid.xyz"
MAINNET_WS_URL = "wss://api.hyperliquid.xyz/ws"

# Hyperliquid's own documented chain ids used inside the signed payload
# (distinct from the destination host). These values follow the publicly
# documented Hyperliquid signing scheme; they have NOT been verified against
# a live round trip in this environment (no network access) -- see
# adapters/hyperliquid/README.md "Known limitations".
TESTNET_SIGNATURE_CHAIN_ID = 421614  # Arbitrum Sepolia, used by Hyperliquid testnet actions
MAINNET_SIGNATURE_CHAIN_ID = 42161  # Arbitrum One, used by Hyperliquid mainnet actions


@dataclass(frozen=True, slots=True)
class HyperliquidConfig:
    """Resolved connection configuration for one Hyperliquid session."""

    is_testnet: bool
    rest_url: str
    ws_url: str
    signature_chain_id: int
    private_key_hex: str | None
    """Hex-encoded wallet private key (no 0x prefix required). None for public-data-only use."""

    @staticmethod
    def from_env() -> "HyperliquidConfig":
        """Build config from HYPERLIQUID_TESTNET / HYPERLIQUID_PRIVATE_KEY / HYPERLIQUID_MAINNET_CONFIRM.

        Safety contract:
          * Defaults to testnet. ``HYPERLIQUID_TESTNET=true`` (the default
            when unset) selects the testnet host.
          * Switching to mainnet requires BOTH ``HYPERLIQUID_TESTNET=false``
            AND ``HYPERLIQUID_MAINNET_CONFIRM=I_UNDERSTAND_THIS_USES_REAL_FUNDS``
            to be set -- a single flag flip is not enough, to avoid an
            accidental mainnet order from a misconfigured environment.
        """
        testnet_flag = os.environ.get("HYPERLIQUID_TESTNET", "true").strip().lower()
        wants_mainnet = testnet_flag in ("false", "0", "no")
        if wants_mainnet:
            confirm = os.environ.get("HYPERLIQUID_MAINNET_CONFIRM", "")
            if confirm != "I_UNDERSTAND_THIS_USES_REAL_FUNDS":
                raise RuntimeError(
                    "HYPERLIQUID_TESTNET=false was set but HYPERLIQUID_MAINNET_CONFIRM was not set "
                    "to the exact required confirmation string. Refusing to default to mainnet. "
                    "Set HYPERLIQUID_MAINNET_CONFIRM=I_UNDERSTAND_THIS_USES_REAL_FUNDS to proceed, "
                    "or leave HYPERLIQUID_TESTNET unset/true to use testnet."
                )
            is_testnet = False
        else:
            is_testnet = True

        priv = os.environ.get("HYPERLIQUID_PRIVATE_KEY") or None
        if priv is not None:
            priv = priv.strip()
            if priv.startswith("0x") or priv.startswith("0X"):
                priv = priv[2:]

        if is_testnet:
            return HyperliquidConfig(
                is_testnet=True,
                rest_url=TESTNET_REST_URL,
                ws_url=TESTNET_WS_URL,
                signature_chain_id=TESTNET_SIGNATURE_CHAIN_ID,
                private_key_hex=priv,
            )
        return HyperliquidConfig(
            is_testnet=False,
            rest_url=MAINNET_REST_URL,
            ws_url=MAINNET_WS_URL,
            signature_chain_id=MAINNET_SIGNATURE_CHAIN_ID,
            private_key_hex=priv,
        )
