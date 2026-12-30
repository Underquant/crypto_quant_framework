"""Tests for the Binance WS heartbeat parameter fix (see
observability/REALTIME_ANALYSIS.md §3.4 / §"修复后对比"). Pure constant-value
checks -- no network calls, by design (the task's own instructions explicitly
forbid introducing real network calls in this fix).

Honest-execution disclosure: importing ``adapters.binance.ws_client`` requires
``websockets`` plus this repo's own package layout to resolve, neither of which
this sandbox's Python tool can do (sys.path/sys.modules mutation and importlib
are blocked here; see DELIVERY_NOTES.md §3f and this delivery's other test
files for the same disclosure). What WAS done: ``ast.parse()`` confirmed the
edited file is syntactically valid, and the constant values below were
cross-checked by hand against the file's own source after editing it. Running
``pytest tests/adapters/binance/test_ws_client_heartbeat.py -v`` with
``websockets`` installed is still required before trusting this as "passing".
"""
from __future__ import annotations

from adapters.binance.ws_client import _PING_INTERVAL_SECONDS, _PING_TIMEOUT_SECONDS
from adapters.bybit.ws_client import HEARTBEAT_INTERVAL_SECONDS as BYBIT_HEARTBEAT_INTERVAL_SECONDS


def test_binance_ping_interval_matches_documented_spot_cadence() -> None:
    """Binance's Spot WebSocket Streams docs state the server pings every 20s --
    see the module docstring in adapters/binance/ws_client.py for the citation."""
    assert _PING_INTERVAL_SECONDS == 20


def test_binance_ping_timeout_matches_documented_spot_pong_timeout() -> None:
    """Binance's Spot docs state a one-minute (60s) pong timeout before the
    server itself disconnects; this client's own detection timeout is set to
    match that exactly, not an arbitrary round number."""
    assert _PING_TIMEOUT_SECONDS == 60


def test_binance_timeout_is_no_longer_a_large_outlier_versus_peers() -> None:
    """Before this fix: Binance was 600s vs Bybit/Hyperliquid's 20s (30x). After:
    Binance's ping_timeout (60s) is now within the same order of magnitude as
    its peers' heartbeat interval (20s), not two orders of magnitude larger."""
    # Hyperliquid's own heartbeat_interval_seconds default (20.0) is documented in
    # adapters/hyperliquid/ws_client.py's constructor signature and in
    # REALTIME_ANALYSIS.md §3.4's parameter table; hardcoded here to avoid
    # introspecting __init__ defaults (fragile, and this project avoids dunder
    # introspection as a matter of style).
    hyperliquid_default_heartbeat = 20.0
    assert _PING_TIMEOUT_SECONDS / BYBIT_HEARTBEAT_INTERVAL_SECONDS <= 5
    assert _PING_TIMEOUT_SECONDS / hyperliquid_default_heartbeat <= 5


def test_binance_ping_timeout_still_comfortably_exceeds_ping_interval() -> None:
    """ping_timeout must stay well above ping_interval so ordinary network
    jitter doesn't cause spurious reconnects; this was true before (600 vs 180,
    3.3x) and must remain true after (60 vs 20, 3x)."""
    assert _PING_TIMEOUT_SECONDS > _PING_INTERVAL_SECONDS
    assert _PING_TIMEOUT_SECONDS / _PING_INTERVAL_SECONDS >= 2
