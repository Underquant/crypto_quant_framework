"""Bybit V5 exchange adapter (Spot + USDT-margined Linear Perpetual).

Testnet (``api-testnet.bybit.com`` / ``stream-testnet.bybit.com``) is the
default target for every class in this package -- see ``config.py`` for
the environment variables that control testnet/mainnet selection and
credentials. Nothing in this package hardcodes an API key or secret.
"""
from __future__ import annotations
