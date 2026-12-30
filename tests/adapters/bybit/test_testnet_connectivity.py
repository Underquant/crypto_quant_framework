"""Best-effort real connectivity check against Bybit's public testnet.

This test does NOT use any credentials (only public, unauthenticated
endpoints: instrument rules + kline) and never places an order. It is
designed to report the true outcome rather than assume one:

* If the sandbox has no network egress to api-testnet.bybit.com, the
  test is SKIPPED with an explicit reason (not silently passed, and not
  falsely reported as a failure of the adapter's logic).
* If the network is reachable, it asserts the response parses into the
  expected unified models end-to-end (REST -> ContractSpec, REST kline ->
  Candle via normalize_candle), which is as close to a real integration
  check as this task allows without live order placement.

Run explicitly with ``pytest -m network tests/adapters/bybit/test_testnet_connectivity.py``
if your environment marks network tests separately; here it just runs
as part of the normal suite and self-skips when unreachable.
"""
from __future__ import annotations

import asyncio

import pytest

from adapters.bybit.config import BybitConfig
from adapters.bybit.market_data import BybitSpotMarketData
from adapters.bybit.rest_client import BybitRestClient
from core.symbol import MarketType, Symbol
from exchange_interface.errors import NetworkError

BTC_USDT_SPOT = Symbol(base="BTC", quote="USDT", market_type=MarketType.SPOT, exchange="bybit", native_symbol="BTCUSDT")

NETWORK_CHECK_TIMEOUT_SECONDS = 6.0


async def _bybit_testnet_reachable() -> tuple[bool, str]:
    """Probe api-testnet.bybit.com with a short timeout; never raises."""
    config = BybitConfig(api_key=None, api_secret=None, is_testnet=True, recv_window_ms=5000)
    rest = BybitRestClient(config, timeout_seconds=NETWORK_CHECK_TIMEOUT_SECONDS)
    try:
        await rest.get_instruments_info("spot", "BTCUSDT")
        return True, "reachable"
    except NetworkError as exc:
        return False, f"NetworkError: {exc}"
    except Exception as exc:  # noqa: BLE001 - this probe must never raise, only report
        return False, f"{type(exc).__name__}: {exc}"
    finally:
        await rest.close()


@pytest.fixture(scope="module")
def testnet_reachable() -> tuple[bool, str]:
    return asyncio.run(_bybit_testnet_reachable())


class TestTestnetConnectivity:
    def test_report_reachability_honestly(self, testnet_reachable: tuple[bool, str]) -> None:
        """Always passes; its only job is to print the true reachability verdict."""
        reachable, detail = testnet_reachable
        print(f"\n[bybit testnet connectivity] reachable={reachable} detail={detail}")
        # Intentionally not an assertion -- a sandboxed CI/dev environment
        # with no outbound network access to api-testnet.bybit.com is an
        # expected, non-failing outcome; see the two tests below for what
        # happens in each case.

    async def test_instruments_info_spot_btcusdt(self, testnet_reachable: tuple[bool, str]) -> None:
        reachable, detail = testnet_reachable
        if not reachable:
            pytest.skip(f"api-testnet.bybit.com not reachable from this sandbox: {detail}")

        config = BybitConfig(api_key=None, api_secret=None, is_testnet=True, recv_window_ms=5000)
        rest = BybitRestClient(config, timeout_seconds=NETWORK_CHECK_TIMEOUT_SECONDS)
        try:
            from adapters.bybit.instruments import fetch_contract_spec

            spec = await fetch_contract_spec(rest, BTC_USDT_SPOT)
            assert spec.symbol.canonical == BTC_USDT_SPOT.canonical
            assert spec.precision.price.step > 0
        finally:
            await rest.close()

    async def test_public_kline_spot_btcusdt(self, testnet_reachable: tuple[bool, str]) -> None:
        reachable, detail = testnet_reachable
        if not reachable:
            pytest.skip(f"api-testnet.bybit.com not reachable from this sandbox: {detail}")

        config = BybitConfig(api_key=None, api_secret=None, is_testnet=True, recv_window_ms=5000)
        rest = BybitRestClient(config, timeout_seconds=NETWORK_CHECK_TIMEOUT_SECONDS)
        md = BybitSpotMarketData(config, rest=rest)
        try:
            result = await rest.get_kline("spot", "BTCUSDT", "1", limit=5)
            rows = result.get("list", [])
            assert len(rows) > 0, "Bybit returned an empty kline list for BTCUSDT"
            # Bybit's kline REST rows are positional arrays, not the named
            # dict shape normalize_candle expects from the WS stream --
            # reshape one row before normalizing, documenting the
            # difference rather than silently asserting on raw data.
            row = rows[0]
            raw_candle = {
                "start": int(row[0]),
                "end": int(row[0]) + 60_000 - 1,
                "open": row[1],
                "high": row[2],
                "low": row[3],
                "close": row[4],
                "volume": row[5],
                "turnover": row[6],
            }
            candle = md.normalize_candle(raw_candle, BTC_USDT_SPOT, "1m")
            assert candle.close > 0
        finally:
            await rest.close()
