"""Backtest engine: replays historical candles through a Strategy with the same
strategy/risk contracts used by the mock-adapter paper-trading path and the real
``execution/`` layer, applying a configurable cost model (fees, slippage, perpetual
funding) and producing an equity curve + performance metrics.

See ``backtest/README.md`` for usage, the cost-model assumptions, and known
limitations -- read it before treating any number this package produces as more than
a rough, assumption-laden estimate. Nothing in this package makes network calls or
talks to a real/mock exchange adapter; it only reads historical data already stored in
``storage/`` (Parquet via DuckDB) and simulates fills in-process.
"""
