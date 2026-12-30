"""Shared environment-variable parsing helpers.

``adapters/binance/config.py`` and ``adapters/bybit/config.py`` each
defined an identical ``_env_bool(name, default)`` helper for parsing
"true"/"1"/"yes"/"on" style boolean env vars (used by both adapters'
testnet/mainnet double-confirmation gates). ``adapters/hyperliquid/config.py``
has an analogous (string-valued, not boolean) gate with the same
"read env var, fall back to a safe default" shape. This module is the one
implementation; the three adapters' ``config.py`` modules now import
``env_bool`` from here instead of redefining it.
"""
from __future__ import annotations

import os

_TRUTHY = {"1", "true", "yes", "on"}


def env_bool(name: str, default: bool) -> bool:
    """Parse an environment variable as a boolean.

    Missing/unset -> ``default``. Otherwise, case-insensitively one of
    ``{"1", "true", "yes", "on"}`` -> ``True``; anything else -> ``False``.
    Shared verbatim by every adapter's testnet/mainnet double-confirmation
    gate (see ``adapters/<exchange>/config.py`` module docstrings).
    """
    raw = os.environ.get(name)
    if raw is None:
        return default
    return raw.strip().lower() in _TRUTHY
