"""Small, genuinely exchange-agnostic utilities shared by more than one adapter.

Added during the final integration pass across ``adapters/binance``,
``adapters/bybit``, and ``adapters/hyperliquid``: all three had
independently written the *same* exponential-backoff reconnect policy and
the *same* "env var -> bool" parsing helper. Extracting them here removes
that duplication without touching any adapter's actual trading/market-data
logic -- each adapter's ``ws_client.py``/``config.py`` now delegates to
these instead of re-implementing them inline. See ``backoff.py`` and
``env.py``.

Deliberately NOT included here: anything specific to one exchange's wire
format, auth scheme, or error-code table -- those stay in each
``adapters/<exchange>/`` package per the root README's adapter contract.
"""
