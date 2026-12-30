"""Real, read-only connectivity check against Binance's public testnets.

This test is NOT a mock -- it makes an actual HTTPS request to
testnet.binance.vision and testnet.binancefuture.com. It is deliberately
tolerant of a sandboxed environment with no outbound internet access: if
the network is unreachable, the test SKIPS (reported clearly by pytest as
"skipped", not "passed") rather than silently asserting success. It never
places an order, cancels one, or sends authenticated requests -- only
public, read-only endpoints (``exchangeInfo`` and recent ``klines``).

Run with ``pytest tests/adapters/binance/test_testnet_connectivity.py -v``
and read the skip reason if it does not pass -- do not assume a skip means
the code itself is broken.
"""
from __future__ import annotations

import aiohttp
import pytest

_TIMEOUT = aiohttp.ClientTimeout(total=8)
_SPOT_URL = "https://testnet.binance.vision/api/v3/exchangeInfo?symbol=BTCUSDT"
_SPOT_KLINES_URL = "https://testnet.binance.vision/api/v3/klines?symbol=BTCUSDT&interval=1m&limit=1"
_FUTURES_URL = "https://testnet.binancefuture.com/fapi/v1/exchangeInfo"


async def _try_get(url: str) -> tuple[bool, str]:
    try:
        async with aiohttp.ClientSession(timeout=_TIMEOUT) as session:
            async with session.get(url) as resp:
                body = await resp.text()
                if resp.status == 200:
                    return True, body[:200]
                return False, f"HTTP {resp.status}: {body[:200]}"
    except Exception as exc:  # noqa: BLE001 - this IS the connectivity probe
        return False, f"{type(exc).__name__}: {exc}"


class TestSpotTestnetConnectivity:
    async def test_spot_testnet_exchange_info_reachable(self) -> None:
        ok, detail = await _try_get(_SPOT_URL)
        if not ok:
            pytest.skip(f"testnet.binance.vision unreachable from this sandbox: {detail}")
        assert "BTCUSDT" in detail or "symbol" in detail

    async def test_spot_testnet_klines_reachable(self) -> None:
        ok, detail = await _try_get(_SPOT_KLINES_URL)
        if not ok:
            pytest.skip(f"testnet.binance.vision unreachable from this sandbox: {detail}")
        assert detail.strip().startswith("[")


class TestFuturesTestnetConnectivity:
    async def test_futures_testnet_exchange_info_reachable(self) -> None:
        ok, detail = await _try_get(_FUTURES_URL)
        if not ok:
            pytest.skip(f"testnet.binancefuture.com unreachable from this sandbox: {detail}")
        assert "symbols" in detail or "timezone" in detail
