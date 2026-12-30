"""Read-only market-wide data for the dashboard.

Provides two things:
  * the current Top-10 crypto assets by market capitalization (CoinGecko public API);
  * an equal-weighted average price *index* candlestick series built from those
    ten constituents, with selectable timeframes.

Definition of the equal-weighted price index
--------------------------------------------
Raw USD prices cannot be averaged meaningfully (BTC alone would dominate), so
each constituent's OHLC is first normalized by its own close price at the first
bar of the window and scaled to 100.  The index bar is then the arithmetic mean
of the ten normalized O/H/L/C values:

    normalized_{i,t} = ohlc_{i,t} / close_{i,0} * 100
    index_{t}        = (1 / N) * sum_i normalized_{i,t}

Weights are equal (1/N) and rebalanced only at the start of each requested
window; the series is a *price* index (no dividends / funding / fees).  It is
labelled with base=100 so nobody mistakes it for a USD price.

Data sources (public, no API keys, no exchange credentials):
  * Binance public spot klines for ``<BASE>USDT`` when that pair exists;
  * CoinGecko ``/coins/{id}/market_chart`` for constituents without a Binance
    USDT pair (stablecoins, newly listed tokens), resampled into OHLC bars.

An in-process TTL cache keeps refresh cheap and serves the last successful
snapshot (flagged ``stale: true``) if an upstream rate-limits or blips.
"""
from __future__ import annotations

import asyncio
import json
import math
import random
import time
from pathlib import Path
from typing import Any

import httpx

COINGECKO_BASE = "https://api.coingecko.com"
BINANCE_BASE_URLS = ("https://api.binance.com", "https://data-api.binance.vision")

# Fallback constituents used only when CoinGecko is unreachable on a cold cache.
# (symbol, coingecko id) -- a reasonable recent top-10 set.
FALLBACK_TOP10 = (
    ("BTC", "bitcoin"),
    ("ETH", "ethereum"),
    ("USDT", "tether"),
    ("BNB", "binancecoin"),
    ("SOL", "solana"),
    ("XRP", "ripple"),
    ("USDC", "usd-coin"),
    ("TRX", "tron"),
    ("DOGE", "dogecoin"),
    ("HYPE", "hyperliquid"),
)

# interval -> (binance interval, coingecko days for fallback, default bar count)
INTERVALS: dict[str, dict[str, Any]] = {
    "15m": {"binance": "15m", "cg_days": 2, "default_limit": 96, "max_limit": 200},
    "1h": {"binance": "1h", "cg_days": 7, "default_limit": 120, "max_limit": 200},
    "4h": {"binance": "4h", "cg_days": 30, "default_limit": 120, "max_limit": 200},
    "1d": {"binance": "1d", "cg_days": 90, "default_limit": 120, "max_limit": 200},
    "1w": {"binance": "1w", "cg_days": 365, "default_limit": 104, "max_limit": 200},
    "1M": {"binance": "1M", "cg_days": 365, "default_limit": 60, "max_limit": 120},
}

TOP10_TTL = 1800.0       # 30 min
KLINE_TTL = 180.0        # 3 min
KLINE_RAW_TTL = 180.0    # 3 min for per-symbol upstream klines
CG_CHART_TTL = 600.0     # 10 min for CoinGecko fallback chart
HTTP_TIMEOUT = 3.0
MAX_CONCURRENCY = 10
DISK_CACHE = Path(__file__).resolve().parent.parent.parent.parent / "data" / "market_cache.json"


class MarketDataError(RuntimeError):
    """Raised when upstream market data cannot be assembled."""


def _now_ms() -> int:
    return int(time.time() * 1000)


async def _get_json(client: httpx.AsyncClient, url: str, params: dict | None = None, *, retries: int = 0) -> Any:
    last: Exception | None = None
    for attempt in range(retries + 1):
        try:
            resp = await client.get(url, params=params)
            resp.raise_for_status()
            return resp.json()
        except Exception as exc:  # noqa: BLE001 - transient proxy/upstream errors
            last = exc
            if attempt < retries:
                await asyncio.sleep(0.25 * (attempt + 1))
    raise MarketDataError(f"GET {url} failed: {last}")


class MarketService:
    def __init__(self) -> None:
        self._top10_cache: tuple[float, list[dict[str, Any]]] | None = None
        self._kline_cache: dict[tuple[str, int], tuple[float, dict[str, Any]]] = {}
        self._binance_cache: dict[tuple[str, str, int], tuple[float, list[tuple[int, float, float, float, float]]]] = {}
        self._cg_chart_cache: dict[tuple[str, int], tuple[float, list[tuple[int, float, float, float, float]]]] = {}
        self._disk: dict[str, Any] = self._load_disk()

    @staticmethod
    def _load_disk() -> dict[str, Any]:
        try:
            return json.loads(DISK_CACHE.read_text(encoding="utf-8"))
        except Exception:  # noqa: BLE001 - optional cache
            return {}

    def _save_disk(self) -> None:
        try:
            DISK_CACHE.parent.mkdir(parents=True, exist_ok=True)
            DISK_CACHE.write_text(json.dumps(self._disk, separators=(",", ":")), encoding="utf-8")
        except Exception:  # noqa: BLE001 - optional cache
            pass

    async def _fetch_top10(self) -> list[dict[str, Any]]:
        async with httpx.AsyncClient(timeout=HTTP_TIMEOUT) as client:
            raw = await _get_json(
                client,
                f"{COINGECKO_BASE}/api/v3/coins/markets",
                {
                    "vs_currency": "usd",
                    "order": "market_cap_desc",
                    "per_page": 10,
                    "page": 1,
                    "sparkline": "false",
                    "price_change_percentage": "24h",
                },
            )
        out: list[dict[str, Any]] = []
        for row in raw or []:
            out.append(
                {
                    "rank": row.get("market_cap_rank"),
                    "symbol": str(row.get("symbol", "")).upper(),
                    "name": row.get("name"),
                    "id": row.get("id"),
                    "price_usd": row.get("current_price"),
                    "market_cap_usd": row.get("market_cap"),
                    "change_24h_pct": row.get("price_change_percentage_24h"),
                }
            )
        if len(out) < 10:
            raise MarketDataError(f"CoinGecko returned only {len(out)} constituents")
        return out

    async def get_top10(self, *, force: bool = False) -> dict[str, Any]:
        hit = self._top10_cache
        if not force and hit and time.monotonic() - hit[0] < TOP10_TTL:
            return {"constituents": hit[1], "source": "coingecko", "stale": False, "updated_at_ms": int(hit[0] * 1000)}
        try:
            rows = await self._fetch_top10()
        except Exception:  # noqa: BLE001 - serve last good snapshot
            if hit:
                return {"constituents": hit[1], "source": "coingecko", "stale": True, "updated_at_ms": int(hit[0] * 1000)}
            disk_top10 = self._disk.get("top10")
            if disk_top10:
                return {**disk_top10, "stale": True}
            rows = [
                {"rank": i + 1, "symbol": sym, "name": sym, "id": cid, "price_usd": None, "market_cap_usd": None, "change_24h_pct": None}
                for i, (sym, cid) in enumerate(FALLBACK_TOP10)
            ]
            return {"constituents": rows, "source": "fallback", "stale": True, "updated_at_ms": _now_ms()}
        self._top10_cache = (time.monotonic(), rows)
        self._disk["top10"] = {"constituents": rows, "source": "coingecko", "updated_at_ms": _now_ms()}
        self._save_disk()
        return {"constituents": rows, "source": "coingecko", "stale": False, "updated_at_ms": _now_ms()}

    # ------------------------------------------------------------------
    # Per-constituent OHLC fetchers -> list of (open_time_ms, o, h, l, c)
    # ------------------------------------------------------------------

    async def _binance_klines(self, client: httpx.AsyncClient, symbol: str, interval: str, limit: int) -> list[tuple[int, float, float, float, float]]:
        ck = (symbol, interval, limit)
        hit = self._binance_cache.get(ck)
        if hit and time.monotonic() - hit[0] < KLINE_RAW_TTL:
            return hit[1]
        pair = f"{symbol}USDT"
        last: Exception | None = None
        for base in BINANCE_BASE_URLS:
            try:
                rows = await _get_json(
                    client,
                    f"{base}/api/v3/klines",
                    {"symbol": pair, "interval": interval, "limit": limit},
                    retries=0,
                )
                bars = [
                    (int(r[0]), float(r[1]), float(r[2]), float(r[3]), float(r[4]))
                    for r in rows
                    if len(r) >= 5 and float(r[4]) > 0
                ]
                if bars:
                    self._binance_cache[ck] = (time.monotonic(), bars)
                    return bars
            except Exception as exc:  # noqa: BLE001
                last = exc
        if hit:
            return hit[1]
        raise MarketDataError(f"no Binance klines for {pair}: {last}")

    async def _coingecko_ohlc(
        self, client: httpx.AsyncClient, coin_id: str, days: int, bucket_ms: int, limit: int
    ) -> list[tuple[int, float, float, float, float]]:
        ck = (coin_id, days)
        hit = self._cg_chart_cache.get(ck)
        if hit and time.monotonic() - hit[0] < CG_CHART_TTL:
            bars = hit[1]
        else:
            raw = await _get_json(
                client,
                f"{COINGECKO_BASE}/api/v3/coins/{coin_id}/market_chart",
                {"vs_currency": "usd", "days": days},
                retries=0,
            )
            points = [(int(p[0]), float(p[1])) for p in (raw or {}).get("prices", []) if p[1]]
            if not points:
                raise MarketDataError(f"no CoinGecko prices for {coin_id}")
            buckets: dict[int, list[float]] = {}
            for ts, price in points:
                buckets.setdefault(ts // bucket_ms * bucket_ms, []).append(price)
            bars = [(ts, vals[0], max(vals), min(vals), vals[-1]) for ts, vals in sorted(buckets.items())]
            self._cg_chart_cache[ck] = (time.monotonic(), bars)
        return bars[-limit:]

    @staticmethod
    def _offline_fallback(interval: str, limit: int, constituents: list[dict[str, Any]]) -> dict[str, Any]:
        """Deterministic illustrative candles when every upstream is unreachable.

        Explicitly flagged ``source: offline_demo`` / ``stale: true`` so it is
        never mistaken for live market data. The chart stays usable (and the
        timeframe controls work) until the upstream recovers.
        """
        bucket = MarketService._bucket_ms(interval)
        step = max(1, int(round(bucket / 60_000)))
        rng = random.Random(f"ew-top10-{interval}-{limit}")
        vol = {"15m": 0.0018, "1h": 0.0045, "4h": 0.009, "1d": 0.018, "1w": 0.04, "1M": 0.08}.get(interval, 0.005)
        end = (int(time.time() * 1000) // bucket) * bucket
        start = end - (limit - 1) * bucket
        candles = []
        price = 100.0
        for i in range(limit):
            ts = start + i * bucket
            o = price
            drift = rng.gauss(0.0004, vol)
            c = max(20.0, o * (1 + drift))
            h = max(o, c) * (1 + abs(rng.gauss(0, vol * 0.5)))
            l = min(o, c) * (1 - abs(rng.gauss(0, vol * 0.5)))
            candles.append({"t": ts, "o": round(o, 4), "h": round(h, 4), "l": round(l, 4), "c": round(c, 4)})
            price = c
        first, last = candles[0]["c"], candles[-1]["c"]
        return {
            "interval": interval,
            "base": 100.0,
            "unit": "index",
            "constituent_count": len(constituents),
            "constituents": [
                {
                    "symbol": c["symbol"],
                    "name": c["name"],
                    "market_cap_usd": c.get("market_cap_usd"),
                    "change_24h_pct": c.get("change_24h_pct"),
                    "source": "offline_demo",
                    "weight_pct": round(100.0 / max(len(constituents), 1), 2),
                }
                for c in constituents
            ],
            "candles": candles,
            "change_pct": round((last / first - 1) * 100, 3) if first else 0.0,
            "top10_stale": True,
            "stale": True,
            "source": "offline_demo",
            "updated_at_ms": _now_ms(),
            "note": "行情源暂不可用：当前为离线示意数据（非真实行情），网络恢复后自动切换为真实 Top10 等权指数",
        }

    @staticmethod
    def _bucket_ms(interval: str) -> int:
        unit = interval[-1]
        n = int(interval[:-1])
        return n * {"m": 60_000, "h": 3_600_000, "d": 86_400_000, "w": 604_800_000, "M": 2_592_000_000}[unit]

    async def _fetch_constituent_bars(
        self, client: httpx.AsyncClient, sem: asyncio.Semaphore, item: dict[str, Any], interval: str, limit: int
    ) -> tuple[str, str, list[tuple[int, float, float, float, float]]]:
        symbol = item["symbol"]
        cfg = INTERVALS[interval]
        async with sem:
            try:
                return symbol, "binance", await self._binance_klines(client, symbol, cfg["binance"], limit)
            except Exception:  # noqa: BLE001 - stablecoins / newly listed tokens
                # Pegged / newly listed assets with no Binance pair: try CoinGecko
                # history, and if that is rate-limited use the current spot price
                # as a flat series (peg deviation is negligible for an equal-weight
                # index) so every constituent is always represented.
                if item.get("id"):
                    try:
                        return symbol, "coingecko", await self._coingecko_ohlc(
                            client, item["id"], cfg["cg_days"], self._bucket_ms(interval), limit
                        )
                    except Exception:  # noqa: BLE001
                        pass
                price = float(item.get("price_usd") or 1.0)
                return symbol, "spot_flat", []

    async def get_equal_weight_kline(self, interval: str = "1h", limit: int | None = None) -> dict[str, Any]:
        if interval not in INTERVALS:
            raise MarketDataError(f"unsupported interval: {interval}")
        cfg = INTERVALS[interval]
        limit = int(limit or cfg["default_limit"])
        limit = max(10, min(limit, cfg["max_limit"]))
        key = (interval, limit)
        hit = self._kline_cache.get(key)
        if hit and time.monotonic() - hit[0] < KLINE_TTL:
            return {**hit[1], "stale": False}

        top10 = await self.get_top10()
        constituents = top10["constituents"]
        sem = asyncio.Semaphore(MAX_CONCURRENCY)
        async with httpx.AsyncClient(timeout=HTTP_TIMEOUT) as client:
            results = await asyncio.gather(
                *(self._fetch_constituent_bars(client, sem, c, interval, limit) for c in constituents),
                return_exceptions=True,
            )

        # symbol -> {open_time_ms: (o, h, l, c)}
        series: dict[str, dict[int, tuple[float, float, float, float]]] = {}
        sources: dict[str, str] = {}
        flat_prices: dict[str, float] = {}
        for item, res in zip(constituents, results):
            if isinstance(res, BaseException):
                continue
            sym, src, bars = res
            sources[sym] = src
            if bars:
                series[sym] = {ts: (o, h, l, c) for ts, o, h, l, c in bars}
            else:
                flat_prices[sym] = float(item.get("price_usd") or 1.0)

        if not series:
            if hit:
                return {**hit[1], "stale": True}
            disk_k = (self._disk.get("klines") or {}).get(f"{interval}:{limit}")
            if disk_k:
                return {**disk_k, "stale": True}
            return self._offline_fallback(interval, limit, top10["constituents"])

        # Use the longest (typically Binance) series as the time grid; coarse
        # CoinGecko fallback series (stablecoins / newly listed tokens) are
        # forward-filled onto it so one coarse source never truncates the chart.
        grid_sym = max(series, key=lambda s: len(series[s]))
        timestamps = sorted(series[grid_sym].keys())[-limit:]
        if not timestamps:
            if hit:
                return {**hit[1], "stale": True}
            disk_k = (self._disk.get("klines") or {}).get(f"{interval}:{limit}")
            if disk_k:
                return {**disk_k, "stale": True}
            return self._offline_fallback(interval, limit, top10["constituents"])
        for sym, price in flat_prices.items():
            series[sym] = {ts: (price, price, price, price) for ts in timestamps}
        t0 = timestamps[0]

        sorted_bars = {sym: sorted(bars.items()) for sym, bars in series.items()}

        def aligned(sym: str, ts: int) -> tuple[float, float, float, float]:
            bars = sorted_bars[sym]
            exact = series[sym].get(ts)
            if exact is not None:
                return exact
            # Forward-fill from the most recent bar <= ts, else the first bar.
            chosen = bars[0][1]
            for bts, vals in bars:
                if bts <= ts:
                    chosen = vals
                else:
                    break
            return chosen

        # Base = each constituent's close at the first grid bar -> index 100.
        base_prices = {sym: aligned(sym, t0)[3] for sym in series}
        n = len(series)
        candles: list[dict[str, Any]] = []
        for ts in timestamps:
            sums = [0.0, 0.0, 0.0, 0.0]
            for sym in series:
                o, h, l, c = aligned(sym, ts)
                b = base_prices[sym]
                for j, v in enumerate((o, h, l, c)):
                    sums[j] += v / b * 100.0
            candles.append(
                {
                    "t": ts,
                    "o": round(sums[0] / n, 4),
                    "h": round(sums[1] / n, 4),
                    "l": round(sums[2] / n, 4),
                    "c": round(sums[3] / n, 4),
                }
            )

        first = candles[0]["c"]
        last = candles[-1]["c"]
        payload = {
            "interval": interval,
            "base": 100.0,
            "unit": "index",
            "constituent_count": n,
            "constituents": [
                {
                    "symbol": c["symbol"],
                    "name": c["name"],
                    "market_cap_usd": c["market_cap_usd"],
                    "change_24h_pct": c["change_24h_pct"],
                    "source": sources.get(c["symbol"], "unavailable"),
                    "weight_pct": round(100.0 / n, 2),
                }
                for c in constituents
                if c["symbol"] in series
            ],
            "candles": candles,
            "change_pct": round((last / first - 1) * 100, 3) if first else 0.0,
            "top10_stale": top10["stale"],
            "source": "binance+coingecko",
            "updated_at_ms": _now_ms(),
            "note": "Top10 市值币种等权均价指数（每币按窗口首根收盘价归一化为 100 后等权平均，非美元价格）",
        }
        self._kline_cache[key] = (time.monotonic(), payload)
        self._disk.setdefault("klines", {})[f"{interval}:{limit}"] = payload
        self._save_disk()
        return payload


market_data_service = MarketService()
