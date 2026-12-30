"""Real-network, read-only connectivity check against Hyperliquid testnet.

This test is **honest by construction**: it does not mock anything, it
performs a real HTTPS POST to ``api.hyperliquid-testnet.xyz/info``. If the
sandbox/CI environment has no outbound internet access, it SKIPS (not
passes, not silently ignores) and records the reason, rather than faking a
pass.

Observed in the environment this adapter was developed in: outbound DNS
resolution to ``api.hyperliquid-testnet.xyz`` failed
(``ConnectError: [Errno -3] Temporary failure in name resolution``), i.e.
this sandbox has no general internet egress. This test module exists so
that *in an environment that does have egress* (a real CI runner, a
developer's machine), the exact same test will actually exercise the live
testnet and prove connectivity + response shape -- it is not vestigial.
"""
from __future__ import annotations

import httpx
import pytest

from adapters.hyperliquid.config import TESTNET_REST_URL

pytestmark = pytest.mark.asyncio


async def _can_reach_testnet() -> tuple[bool, str]:
    try:
        async with httpx.AsyncClient(timeout=8.0) as client:
            resp = await client.post(f"{TESTNET_REST_URL}/info", json={"type": "meta"})
        return resp.status_code == 200, f"HTTP {resp.status_code}"
    except Exception as exc:  # noqa: BLE001 - this is exactly the condition we're reporting on
        return False, f"{type(exc).__name__}: {exc}"


class TestRealTestnetConnectivity:
    async def test_meta_endpoint_reachable(self) -> None:
        reachable, detail = await _can_reach_testnet()
        if not reachable:
            pytest.skip(f"Hyperliquid testnet unreachable from this environment ({detail}); see module docstring")
        async with httpx.AsyncClient(timeout=10.0) as client:
            resp = await client.post(f"{TESTNET_REST_URL}/info", json={"type": "meta"})
            payload = resp.json()
        assert "universe" in payload
        assert isinstance(payload["universe"], list)
        assert len(payload["universe"]) > 0

    async def test_candle_snapshot_reachable(self) -> None:
        reachable, detail = await _can_reach_testnet()
        if not reachable:
            pytest.skip(f"Hyperliquid testnet unreachable from this environment ({detail}); see module docstring")
        async with httpx.AsyncClient(timeout=10.0) as client:
            resp = await client.post(
                f"{TESTNET_REST_URL}/info",
                json={
                    "type": "candleSnapshot",
                    "req": {"coin": "BTC", "interval": "1m", "startTime": 0, "endTime": 0},
                },
            )
        assert resp.status_code in (200, 400)  # 400 is an acceptable "reached the server" signal too
