#!/usr/bin/env python3
"""Record real, replayable P2 public market-data fixtures.

Only PUBLIC, unauthenticated endpoints are used (no API keys, no private keys,
no signed requests):

- Binance USD-M Futures public REST + public market-data websocket
- Hyperliquid public ``/info`` REST + public websocket

Run with:
    uv run python scripts/record_p2_market_fixtures.py

Binance WS route migration (authoritative note:
docs/p2/EXCHANGE_API_VERIFICATION.md section 1.3): after 2026-04-23 Binance's
unrouted websocket URLs (``/stream``, ``/ws``) only deliver the Public stream
group. depth/bookTicker belong to Public, aggTrade/markPrice belong to Market,
so the recorder opens TWO routed connections and merges them into
``ws_stream.jsonl``:
    public: wss://fstream.binance.com/public/stream?streams=
                btcusdt@depth@100ms/btcusdt@bookTicker
    market: wss://fstream.binance.com/market/stream?streams=
                btcusdt@aggTrade/btcusdt@markPrice@1s
Each JSONL line is ``{"recv_ts_ns", "source", "msg"}`` where ``msg`` is the raw
payload (``{"stream","data"}``) left unmodified and ``source`` is ``"public"``
or ``"market"``. Earlier recordings used the unrouted URL with
``btcusdt@aggTrade`` and ``btcusdt@markPrice@1s``, which returned 0 messages
*because of the routing change*, not because the streams were discontinued.
There is NO ``<symbol>@trade`` stream in the official USD-M stream list, so
``btcusdt@trade`` is no longer recorded. Every run probes the legacy unrouted
URL against the routed ``/market`` URL and stores the measured result under
``aggTrade_markPrice_probe`` in ``binance_usdm/meta.json``.
The depth stream's event ``e`` field is ``depthUpdate`` (not ``depth``).
2. Hyperliquid websocket: requests MUST use the envelope
   ``{"method":"subscribe","subscription":{"type":...,"coin":"BTC"}}``.
   Earlier recordings sent the bare subscription object and every response was
   ``{"channel":"error","data":"Error parsing JSON into valid websocket
   request: ..."}``. The corrected envelope yields ``subscriptionResponse``,
   ``l2Book``, ``trades``, ``activeAssetCtx`` and ``pong``. Raw messages are
   stored unmodified (only wrapped with ``recv_ts_ns``).

Binance order-book sync alignment: ``rest_depth_BTCUSDT.json`` is NOT fetched
before the websocket opens. The websocket is opened first, depth events are
buffered, and the REST depth snapshot is requested mid-stream (after the first
few ``depthUpdate`` events). This mirrors Binance's official local-book
procedure so the recorded fixture replays end to end:

1. drop depth events with ``u <= lastUpdateId``;
2. the first kept event must satisfy ``U <= lastUpdateId + 1 <= u``;
3. every following event must satisfy ``pu == previous u``.

The script verifies step 2 live against the incoming stream. If it does not
hold (e.g. ``lastUpdateId`` landed in an update-id gap) the snapshot is
re-fetched while the stream is still open (up to 3 snapshot attempts) and the
final snapshot file is the one that passed. The verification result is stored
under ``meta.websocket.sync_alignment`` and the snapshot metadata (including
``captured_after_depth_events``) under ``meta.rest.depth``. Do not run two
recorders at the same time: concurrent runs overwrite the same files and make
``meta.json`` inconsistent with the data.

Outputs (all UTF-8):
    fixtures/p2/binance_usdm/rest_exchange_info.json
    fixtures/p2/binance_usdm/rest_exchange_info.raw_count.json  (only if trimmed)
    fixtures/p2/binance_usdm/rest_depth_BTCUSDT.json
    fixtures/p2/binance_usdm/rest_premium_index_BTCUSDT.json
    fixtures/p2/binance_usdm/rest_funding_rate_BTCUSDT.json
    fixtures/p2/binance_usdm/rest_open_interest_BTCUSDT.json
    fixtures/p2/binance_usdm/ws_stream.jsonl
    fixtures/p2/binance_usdm/meta.json
    fixtures/p2/hyperliquid/rest_meta.json
    fixtures/p2/hyperliquid/rest_meta_and_asset_ctxs.json
    fixtures/p2/hyperliquid/rest_l2book_BTC.json
    fixtures/p2/hyperliquid/ws_l2book_trades_ctx.jsonl
    fixtures/p2/hyperliquid/meta.json
"""
from __future__ import annotations

import asyncio
import json
import sys
import time
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

import httpx
from websockets.asyncio.client import connect as ws_connect

# ---------------------------------------------------------------------------
# Constants: endpoints, timeouts, recording windows
# ---------------------------------------------------------------------------
ROOT = Path(__file__).resolve().parents[1]
OUT_ROOT = ROOT / "fixtures" / "p2"
BINANCE_DIR = OUT_ROOT / "binance_usdm"
HYPERLIQUID_DIR = OUT_ROOT / "hyperliquid"

# Binance USD-M Futures (public market data only)
BINANCE_REST_BASE = "https://fapi.binance.com"
BINANCE_EXCHANGE_INFO_PATH = "/fapi/v1/exchangeInfo"
BINANCE_DEPTH_PATH = "/fapi/v1/depth"
BINANCE_PREMIUM_INDEX_PATH = "/fapi/v1/premiumIndex"
BINANCE_FUNDING_RATE_PATH = "/fapi/v1/fundingRate"
BINANCE_OPEN_INTEREST_PATH = "/fapi/v1/openInterest"
BINANCE_SYMBOL = "BTCUSDT"
BINANCE_DEPTH_SYMBOL = "BTCUSDT"
BINANCE_DEPTH_LIMIT = 1000
BINANCE_FUNDING_RATE_LIMIT = 10

# Binance WS route migration (docs/p2/EXCHANGE_API_VERIFICATION.md §1.3):
# after 2026-04-23 the unrouted legacy URLs (/stream, /ws) only deliver the
# Public group. depth/bookTicker live on /public, aggTrade/markPrice live on
# /market, so TWO routed connections are required. There is NO <symbol>@trade
# stream in the official USD-M stream list, so btcusdt@trade is not recorded.
BINANCE_WS_BASE = "wss://fstream.binance.com"
BINANCE_DEPTH_STREAM = "btcusdt@depth@100ms"
BINANCE_BOOK_TICKER_STREAM = "btcusdt@bookTicker"
BINANCE_AGG_TRADE_STREAM = "btcusdt@aggTrade"
BINANCE_MARK_PRICE_STREAM = "btcusdt@markPrice@1s"
BINANCE_PUBLIC_STREAMS = [BINANCE_DEPTH_STREAM, BINANCE_BOOK_TICKER_STREAM]
BINANCE_MARKET_STREAMS = [BINANCE_AGG_TRADE_STREAM, BINANCE_MARK_PRICE_STREAM]
BINANCE_WS_CONNECTIONS: list[dict[str, Any]] = [
    {
        "name": "public",
        "url": f"{BINANCE_WS_BASE}/public/stream?streams="
        + "/".join(BINANCE_PUBLIC_STREAMS),
        "streams": BINANCE_PUBLIC_STREAMS,
        "route_group": "Public (high-frequency public market data)",
        "expected_event_types": ["depthUpdate", "bookTicker"],
    },
    {
        "name": "market",
        "url": f"{BINANCE_WS_BASE}/market/stream?streams="
        + "/".join(BINANCE_MARKET_STREAMS),
        "streams": BINANCE_MARKET_STREAMS,
        "route_group": "Market (regular market data)",
        "expected_event_types": ["aggTrade", "markPriceUpdate"],
    },
]
BINANCE_STREAMS = BINANCE_PUBLIC_STREAMS + BINANCE_MARKET_STREAMS

# Legacy unrouted URL vs routed /market URL: probed every run so the route
# migration effect is measured rather than assumed.
BINANCE_LEGACY_AGG_MARK_URL = (
    f"{BINANCE_WS_BASE}/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s"
)
BINANCE_MARKET_PROBE_URL = (
    f"{BINANCE_WS_BASE}/market/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s"
)
BINANCE_PROBE_SECONDS = 8.0

# Hyperliquid (public info + public websocket)
HYPERLIQUID_REST_URL = "https://api.hyperliquid.xyz/info"
HYPERLIQUID_WS_URL = "wss://api.hyperliquid.xyz/ws"
HYPERLIQUID_COIN = "BTC"
HYPERLIQUID_SUBSCRIPTIONS: list[dict[str, Any]] = [
    {"type": "l2Book", "coin": HYPERLIQUID_COIN},
    {"type": "trades", "coin": HYPERLIQUID_COIN},
    {"type": "activeAssetCtx", "coin": HYPERLIQUID_COIN},
]
HYPERLIQUID_CHANNELS = ["l2Book", "trades", "activeAssetCtx"]

# HTTP
HTTP_TIMEOUT_SECONDS = 20.0
HTTP_RETRIES = 3
HTTP_RETRY_BACKOFF_SECONDS = 1.5
USER_AGENT = "crypto-quant-framework-p2-fixture-recorder/1.0 (public market data only)"

# WebSocket recording window
WS_OPEN_TIMEOUT_SECONDS = 20.0
WS_CONNECT_RETRIES = 3
WS_CONNECT_RETRY_BACKOFF_SECONDS = 2.0
WS_MIN_RECORD_SECONDS = 15.0
WS_MAX_RECORD_SECONDS = 45.0
WS_RECV_TIMEOUT_SECONDS = 5.0
BINANCE_WS_TARGET_DEPTH_EVENTS = 20
BINANCE_WS_TARGET_AGG_TRADE_EVENTS = 5
BINANCE_WS_TARGET_MARK_PRICE_EVENTS = 2
# REST depth snapshot is requested after this many buffered depthUpdate events.
BINANCE_SNAPSHOT_TRIGGER_DEPTH_EVENTS = 2
# Max snapshot attempts (re-fetch if the official alignment rule does not hold).
BINANCE_SNAPSHOT_MAX_ATTEMPTS = 3
HYPERLIQUID_WS_TARGET_L2BOOK_EVENTS = 10
WS_MAX_MESSAGE_BYTES = 64 * 1024 * 1024

# Binance exchangeInfo trimming threshold / whitelist
EXCHANGE_INFO_MAX_BYTES = 2 * 1024 * 1024
EXCHANGE_INFO_CORE_SYMBOLS = ("BTCUSDT", "ETHUSDT", "SOLUSDT")
HYPERLIQUID_CTX_KEEP_COINS = ("BTC", "ETH")


# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
def utc_now_iso() -> str:
    return datetime.now(UTC).isoformat().replace("+00:00", "Z")


def dumps_pretty(obj: Any) -> str:
    return json.dumps(obj, ensure_ascii=False, indent=2)


def write_json(path: Path, obj: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    tmp.write_text(dumps_pretty(obj) + "\n", encoding="utf-8")
    tmp.replace(path)


def write_jsonl(path: Path, records: list[dict[str, Any]]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(path.suffix + ".tmp")
    with tmp.open("w", encoding="utf-8") as fh:
        for rec in records:
            fh.write(json.dumps(rec, ensure_ascii=False, separators=(",", ":")) + "\n")
    tmp.replace(path)


def discard_stale(path: Path) -> bool:
    """Remove a previous-run fixture file when this run produced no data.

    Keeps failed recordings honest: no stale file from an earlier run may
    masquerade as freshly recorded data. Only touches paths under fixtures/p2.
    """
    try:
        if path.is_file():
            path.unlink()
            return True
    except OSError:
        pass
    return False


async def _request_with_status(
    client: httpx.AsyncClient, method: str, url: str, json_body: Any | None = None
) -> tuple[Any | None, dict[str, Any]]:
    """Single-attempt HTTP request returning parsed payload or error info."""
    t0 = time.monotonic()
    try:
        if method == "GET":
            resp = await client.get(url)
        else:
            resp = await client.post(url, json=json_body)
        elapsed = time.monotonic() - t0
        parse_error: str | None
        try:
            payload = json.loads(resp.content)
        except ValueError as exc:
            payload = None
            parse_error = f"invalid JSON response: {exc}"
        else:
            parse_error = None
        return payload, {
            "status": resp.status_code,
            "latency_seconds": round(elapsed, 3),
            "response_bytes": len(resp.content),
            "parse_error": parse_error,
            "body_preview": None if resp.status_code == 200 else resp.text[:200],
            "exc": None,
        }
    except Exception as exc:  # noqa: BLE001 - recorded into meta
        return None, {
            "status": None,
            "latency_seconds": round(time.monotonic() - t0, 3),
            "response_bytes": 0,
            "parse_error": None,
            "body_preview": None,
            "exc": f"{type(exc).__name__}: {exc}",
        }


async def fetch_json(
    client: httpx.AsyncClient, method: str, url: str, json_body: Any | None = None
) -> tuple[Any | None, dict[str, Any]]:
    """Fetch with retries; returns (payload, info). info['error'] is None on success."""
    attempts = 0
    total_start = time.monotonic()
    last_info: dict[str, Any] = {}
    last_error = "unknown error"
    for attempt in range(1, HTTP_RETRIES + 1):
        attempts = attempt
        payload, info = await _request_with_status(client, method, url, json_body)
        last_info = info
        if info["exc"] is None and info["parse_error"] is None and info["status"] == 200:
            return payload, {
                "url": url,
                "method": method,
                "request_body": json_body,
                "status": info["status"],
                "attempts": attempt,
                "latency_seconds": info["latency_seconds"],
                "response_bytes": info["response_bytes"],
                "error": None,
            }
        if info["exc"] is not None:
            last_error = info["exc"]
        elif info["status"] != 200:
            last_error = f"HTTP {info['status']}: {info['body_preview']!r}"
            if 400 <= int(info["status"]) < 500 and info["status"] != 429:
                break  # non-retryable client error
        else:
            last_error = info["parse_error"] or "invalid response"
        if attempt < HTTP_RETRIES:
            await asyncio.sleep(HTTP_RETRY_BACKOFF_SECONDS * attempt)
    return None, {
        "url": url,
        "method": method,
        "request_body": json_body,
        "status": last_info.get("status"),
        "attempts": attempts,
        "latency_seconds": round(time.monotonic() - total_start, 3),
        "response_bytes": last_info.get("response_bytes", 0),
        "error": last_error,
    }


# ---------------------------------------------------------------------------
# Binance USD-M Futures
# ---------------------------------------------------------------------------
def _depth_snapshot_url() -> str:
    return (
        f"{BINANCE_REST_BASE}{BINANCE_DEPTH_PATH}"
        f"?symbol={BINANCE_DEPTH_SYMBOL}&limit={BINANCE_DEPTH_LIMIT}"
    )


async def _fetch_depth_snapshot(
    client: httpx.AsyncClient,
) -> tuple[dict[str, Any] | None, dict[str, Any]]:
    """Fetch the REST depth snapshot mid-stream; writes the file on success."""
    payload, info = await fetch_json(client, "GET", _depth_snapshot_url())
    if isinstance(payload, dict) and isinstance(payload.get("lastUpdateId"), int):
        write_json(BINANCE_DIR / "rest_depth_BTCUSDT.json", payload)
        return payload, info
    return None, {**info, "fixture_file": None}


def _depth_meta_entry(
    snap_info: dict[str, Any],
    snap_payload: dict[str, Any],
    depth_events: int,
    attempt: int,
) -> dict[str, Any]:
    return {
        **snap_info,
        "last_update_id": snap_payload.get("lastUpdateId"),
        "bids_count": len(snap_payload.get("bids", [])),
        "asks_count": len(snap_payload.get("asks", [])),
        "aligned_with_ws": True,
        "snapshot_attempt_number": attempt,
        "captured_after_depth_events": depth_events,
        "captured_at_utc": utc_now_iso(),
    }


async def record_binance_rest(client: httpx.AsyncClient, meta: dict[str, Any]) -> None:
    rest_info: dict[str, Any] = {}

    # 1. exchangeInfo
    url = BINANCE_REST_BASE + BINANCE_EXCHANGE_INFO_PATH
    payload, info = await fetch_json(client, "GET", url)
    if payload is not None:
        raw_size = info["response_bytes"]
        if raw_size <= EXCHANGE_INFO_MAX_BYTES:
            write_json(BINANCE_DIR / "rest_exchange_info.json", payload)
            trim_note = {
                "trimmed": False,
                "criterion": (
                    f"full response kept verbatim ({raw_size} bytes <= "
                    f"{EXCHANGE_INFO_MAX_BYTES} byte threshold)"
                ),
            }
            symbols_saved = len(payload.get("symbols", [])) if isinstance(payload, dict) else None
            symbols_total = symbols_saved
        else:
            symbols_all = payload.get("symbols", []) if isinstance(payload, dict) else []
            kept = [s for s in symbols_all if s.get("symbol") in EXCHANGE_INFO_CORE_SYMBOLS]
            trimmed_payload = {k: v for k, v in payload.items() if k != "symbols"}
            trimmed_payload["symbols"] = kept
            write_json(BINANCE_DIR / "rest_exchange_info.json", trimmed_payload)
            write_json(
                BINANCE_DIR / "rest_exchange_info.raw_count.json",
                {
                    "original_symbols_count": len(symbols_all),
                    "kept_symbols": [s.get("symbol") for s in kept],
                    "kept_symbols_count": len(kept),
                    "kept_filter": list(EXCHANGE_INFO_CORE_SYMBOLS),
                    "original_response_bytes": raw_size,
                    "threshold_bytes": EXCHANGE_INFO_MAX_BYTES,
                },
            )
            trim_note = {
                "trimmed": True,
                "criterion": (
                    f"response {raw_size} bytes > {EXCHANGE_INFO_MAX_BYTES} byte threshold; "
                    f"kept top-level fields and only symbols in {list(EXCHANGE_INFO_CORE_SYMBOLS)}; "
                    "original symbols total recorded in rest_exchange_info.raw_count.json"
                ),
                "original_symbols_count": len(symbols_all),
                "kept_symbols_count": len(kept),
            }
            symbols_saved = len(kept)
            symbols_total = len(symbols_all)
        info = {
            **info,
            **trim_note,
            "symbols_total": symbols_total,
            "symbols_saved": symbols_saved,
            "top_level_keys": sorted(payload.keys()) if isinstance(payload, dict) else None,
        }
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            BINANCE_DIR / "rest_exchange_info.json"
        )}
    rest_info["exchange_info"] = info

    # 2. depth snapshot: NOT fetched here. It is captured *while* the Binance WS
    # stream is open (see record_binance_ws) so its lastUpdateId falls inside the
    # recorded depthUpdate sequence and the official sync rule can be replayed.
    # The placeholder below is overwritten by record_binance_ws.
    rest_info["depth"] = {
        "url": _depth_snapshot_url(),
        "method": "GET",
        "request_body": None,
        "status": None,
        "attempts": 0,
        "latency_seconds": None,
        "response_bytes": None,
        "error": None,
        "fixture_file": None,
        "pending_mid_stream_snapshot": True,
        "note": (
            "captured mid-stream during the Binance WS recording so lastUpdateId is "
            "aligned with ws_stream.jsonl depthUpdate events; see "
            "meta.websocket.sync_alignment"
        ),
    }

    # 3. premiumIndex (mark price / index price / funding rate)
    url = f"{BINANCE_REST_BASE}{BINANCE_PREMIUM_INDEX_PATH}?symbol={BINANCE_SYMBOL}"
    payload, info = await fetch_json(client, "GET", url)
    if payload is not None:
        write_json(BINANCE_DIR / "rest_premium_index_BTCUSDT.json", payload)
        p = payload if isinstance(payload, dict) else {}
        info = {
            **info,
            "symbol": p.get("symbol"),
            "mark_price": p.get("markPrice"),
            "index_price": p.get("indexPrice"),
            "last_funding_rate": p.get("lastFundingRate"),
            "next_funding_time": p.get("nextFundingTime"),
            "time": p.get("time"),
            "top_level_keys": sorted(p.keys()),
        }
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            BINANCE_DIR / "rest_premium_index_BTCUSDT.json"
        )}
    rest_info["premium_index"] = info

    # 4. fundingRate history
    url = (
        f"{BINANCE_REST_BASE}{BINANCE_FUNDING_RATE_PATH}"
        f"?symbol={BINANCE_SYMBOL}&limit={BINANCE_FUNDING_RATE_LIMIT}"
    )
    payload, info = await fetch_json(client, "GET", url)
    if payload is not None:
        write_json(BINANCE_DIR / "rest_funding_rate_BTCUSDT.json", payload)
        rows = payload if isinstance(payload, list) else []
        last = rows[-1] if rows and isinstance(rows[-1], dict) else {}
        info = {
            **info,
            "records_count": len(rows),
            "latest_funding_time": last.get("fundingTime"),
            "latest_funding_rate": last.get("fundingRate"),
            "record_keys": sorted(last.keys()) if last else None,
        }
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            BINANCE_DIR / "rest_funding_rate_BTCUSDT.json"
        )}
    rest_info["funding_rate"] = info

    # 5. openInterest
    url = f"{BINANCE_REST_BASE}{BINANCE_OPEN_INTEREST_PATH}?symbol={BINANCE_SYMBOL}"
    payload, info = await fetch_json(client, "GET", url)
    if payload is not None:
        write_json(BINANCE_DIR / "rest_open_interest_BTCUSDT.json", payload)
        p = payload if isinstance(payload, dict) else {}
        info = {
            **info,
            "symbol": p.get("symbol"),
            "open_interest": p.get("openInterest"),
            "time": p.get("time"),
            "top_level_keys": sorted(p.keys()),
        }
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            BINANCE_DIR / "rest_open_interest_BTCUSDT.json"
        )}
    rest_info["open_interest"] = info

    meta["rest"] = rest_info


async def _ws_connect_retry(url: str) -> tuple[Any | None, int, list[str]]:
    """Connect with retries; returns (websocket, attempts, errors)."""
    errors: list[str] = []
    for attempt in range(1, WS_CONNECT_RETRIES + 1):
        try:
            ws = await ws_connect(
                url,
                open_timeout=WS_OPEN_TIMEOUT_SECONDS,
                max_size=WS_MAX_MESSAGE_BYTES,
                user_agent_header=USER_AGENT,
            )
            return ws, attempt, errors
        except Exception as exc:  # noqa: BLE001 - recorded into meta
            errors.append(f"attempt {attempt}: {type(exc).__name__}: {exc}")
            if attempt < WS_CONNECT_RETRIES:
                await asyncio.sleep(WS_CONNECT_RETRY_BACKOFF_SECONDS * attempt)
    return None, WS_CONNECT_RETRIES, errors


async def _ws_recv_text(ws: Any, timeout: float) -> str | None:
    """Receive one text message; None on timeout. Raises on closed connection."""
    try:
        msg = await asyncio.wait_for(ws.recv(), timeout=timeout)
    except TimeoutError:
        return None
    if isinstance(msg, (bytes, bytearray)):
        return msg.decode("utf-8", errors="replace")
    return str(msg)


def _parse_json_line(text: str) -> Any | None:
    try:
        return json.loads(text)
    except ValueError:
        return None


async def _probe_ws_url(name: str, url: str, seconds: float) -> dict[str, Any]:
    """Open a dedicated connection to `url` and count messages for `seconds`."""
    res: dict[str, Any] = {
        "name": name,
        "url": url,
        "duration_seconds": seconds,
        "connect_attempts": 0,
        "connect_errors": [],
        "messages_received": 0,
        "json_messages": 0,
        "non_json_messages": 0,
        "counts_by_stream": {},
        "counts_by_event_type_e": {},
        "sample_event_types": [],
        "elapsed_seconds": 0.0,
        "error": None,
    }
    ws, attempts, errs = await _ws_connect_retry(url)
    res["connect_attempts"] = attempts
    res["connect_errors"] = errs
    if ws is None:
        res["error"] = "websocket connect failed: " + " | ".join(errs)
        return res
    counts_stream: dict[str, int] = {}
    counts_e: dict[str, int] = {}
    t0 = time.monotonic()
    try:
        while True:
            elapsed = time.monotonic() - t0
            if elapsed >= seconds:
                break
            remaining = max(0.05, min(WS_RECV_TIMEOUT_SECONDS, seconds - elapsed))
            text = await _ws_recv_text(ws, timeout=remaining)
            if text is None:
                continue
            res["messages_received"] += 1
            parsed = _parse_json_line(text)
            if parsed is None:
                res["non_json_messages"] += 1
                continue
            res["json_messages"] += 1
            stream = parsed.get("stream") if isinstance(parsed, dict) else None
            data = parsed.get("data") if isinstance(parsed, dict) else None
            stream_key = str(stream)
            counts_stream[stream_key] = counts_stream.get(stream_key, 0) + 1
            ev = str(data.get("e")) if isinstance(data, dict) else "<missing>"
            counts_e[ev] = counts_e.get(ev, 0) + 1
            if ev not in res["sample_event_types"] and len(res["sample_event_types"]) < 10:
                res["sample_event_types"].append(ev)
    except Exception as exc:  # noqa: BLE001 - recorded into meta
        res["error"] = f"probe recv failed: {type(exc).__name__}: {exc}"
    finally:
        # Measure the probe window before closing; close can wait on handshake.
        res["elapsed_seconds"] = round(time.monotonic() - t0, 3)
        try:
            await ws.close()
        except Exception:  # noqa: BLE001, S110
            pass
    res["counts_by_stream"] = dict(sorted(counts_stream.items()))
    res["counts_by_event_type_e"] = dict(sorted(counts_e.items()))
    return res


async def probe_binance_agg_trade_and_mark_price() -> dict[str, Any]:
    """Measure the WS route-migration effect on aggTrade/markPrice every run.

    Legacy unrouted URL (`/stream?streams=btcusdt@aggTrade/btcusdt@markPrice@1s`)
    vs routed `/market/stream?streams=...`. Recorded as measured, never assumed.
    """
    started_at = utc_now_iso()
    legacy, market = await asyncio.gather(
        _probe_ws_url("legacy_unrouted", BINANCE_LEGACY_AGG_MARK_URL, BINANCE_PROBE_SECONDS),
        _probe_ws_url("market_routed", BINANCE_MARKET_PROBE_URL, BINANCE_PROBE_SECONDS),
    )
    probes = {"legacy_unrouted": legacy, "market_routed": market}
    legacy_msgs = legacy["messages_received"]
    market_msgs = market["messages_received"]
    market_e = market["counts_by_event_type_e"]
    agg_n = int(market_e.get("aggTrade", 0))
    mark_n = int(market_e.get("markPriceUpdate", 0))
    probe_errors = [f"{p['name']}: {p['error']}" for p in probes.values() if p.get("error")]

    if market_msgs > 0 and legacy_msgs == 0:
        outcome = "legacy_unrouted_silent_market_routed_delivers"
        conclusion = (
            "The legacy unrouted URL (wss://fstream.binance.com/stream?streams="
            "btcusdt@aggTrade/btcusdt@markPrice@1s) returned 0 messages, while the routed "
            "Market URL (wss://fstream.binance.com/market/stream?streams=...same streams...) "
            f"delivered messages within the {BINANCE_PROBE_SECONDS:.0f}s probe "
            f"(aggTrade={agg_n}, markPriceUpdate={mark_n}). This matches Binance's 2026-04-23 "
            "WS route migration: unrouted connections only receive Public-group data, and "
            "aggTrade/markPrice belong to the Market group. Earlier 0-message results on the "
            "unrouted URL were a routing issue, NOT a stream shutdown. The recorder now "
            "records btcusdt@aggTrade and btcusdt@markPrice@1s over the /market route."
        )
    elif market_msgs > 0:
        outcome = "both_urls_deliver"
        conclusion = (
            f"Both the legacy unrouted URL ({legacy_msgs} messages) and the routed Market URL "
            f"({market_msgs} messages) delivered in this run; the recorder still uses the "
            "routed /market URL because per Binance's route-migration notice unrouted "
            "connections only deliver Public-group data."
        )
    else:
        outcome = "market_routed_silent"
        conclusion = (
            "The routed Market URL (wss://fstream.binance.com/market/stream?streams="
            "btcusdt@aggTrade/btcusdt@markPrice@1s) returned 0 messages within the "
            f"{BINANCE_PROBE_SECONDS:.0f}s probe window (legacy unrouted URL: {legacy_msgs} "
            "messages). Recorded as measured; aggTrade/markPrice are then absent from "
            "ws_stream.jsonl and the recording is flagged with an error."
        )

    return {
        "description": (
            "Per-run comparison of the legacy unrouted Binance WS URL vs the routed /market "
            "URL for btcusdt@aggTrade + btcusdt@markPrice@1s (Binance WS route migration "
            "2026-04-23; see docs/p2/EXCHANGE_API_VERIFICATION.md section 1.3)."
        ),
        "probed_at_utc": started_at,
        "probe_duration_seconds_each": BINANCE_PROBE_SECONDS,
        "probed_concurrently": True,
        "probes": probes,
        "outcome": outcome,
        "legacy_unrouted_messages": legacy_msgs,
        "market_routed_messages": market_msgs,
        "market_routed_counts_by_event_type_e": market_e,
        "market_routed_counts_by_stream": market["counts_by_stream"],
        "probe_errors": probe_errors,
        "is_binance_outage": False,
        "earlier_zero_message_explanation": (
            "Earlier recordings used the unrouted URL wss://fstream.binance.com/stream?"
            "streams=... and received 0 aggTrade/markPrice messages because unrouted "
            "connections only receive Public-group streams after the 2026-04-23 route "
            "migration - not because those streams were discontinued."
        ),
        "recorded_in_ws_stream": bool(agg_n or mark_n),
        "recorded_ws_connections": [
            {"name": c["name"], "url": c["url"], "streams": c["streams"]}
            for c in BINANCE_WS_CONNECTIONS
        ],
        "conclusion": conclusion,
    }


async def _binance_ws_reader(
    source: str,
    ws: Any,
    queue: asyncio.Queue[tuple[str, int, str | None, str | None]],
) -> None:
    """Pump raw messages of one routed connection into the merged queue.

    Queue items are (source, recv_ts_ns, text, closed_error). A final item with
    text=None signals that the connection ended (closed_error may be None for a
    clean close).
    """
    try:
        while True:
            msg = await ws.recv()
            if isinstance(msg, (bytes, bytearray)):
                msg = msg.decode("utf-8", errors="replace")
            queue.put_nowait((source, time.time_ns(), msg, None))
    except Exception as exc:  # noqa: BLE001 - reported through the queue
        queue.put_nowait((source, time.time_ns(), None, f"{type(exc).__name__}: {exc}"))


async def record_binance_ws(
    meta: dict[str, Any], client: httpx.AsyncClient
) -> dict[str, Any]:
    """Record the two routed Binance WS connections into ws_stream.jsonl.

    - public connection (/public/stream): btcusdt@depth@100ms + btcusdt@bookTicker
    - market connection (/market/stream): btcusdt@aggTrade + btcusdt@markPrice@1s
    Messages from both connections are merged in arrival order; each line is
    {"recv_ts_ns", "source", "msg"} where msg is the raw payload
    ({"stream","data"}) unmodified and source is "public" or "market".

    The REST depth snapshot is fetched *while* the public stream is open (after
    the first depth updates arrive) so that its ``lastUpdateId`` falls inside the
    recorded event range. This mirrors the official synchronisation sequence
    (open stream -> buffer -> REST snapshot -> drop stale -> apply deltas),
    verified live and re-fetched mid-stream if the rule does not hold.
    """
    entry: dict[str, Any] = {
        "transport": (
            "two routed websocket connections (Binance WS route migration 2026-04-23): "
            "/public/stream for depthUpdate+bookTicker, /market/stream for "
            "aggTrade+markPriceUpdate; unrouted legacy URLs only deliver Public-group data"
        ),
        "connections": {},
        "urls": {c["name"]: c["url"] for c in BINANCE_WS_CONNECTIONS},
        "streams": BINANCE_STREAMS,
        "stream_notes": {
            BINANCE_DEPTH_STREAM: (
                "public route; diff depth e=depthUpdate (U,u,pu,b,a); stop counter + "
                "REST snapshot sync"
            ),
            BINANCE_BOOK_TICKER_STREAM: (
                "public route; best bid/ask e=bookTicker (u,b,B,a,A); very high frequency"
            ),
            BINANCE_AGG_TRADE_STREAM: (
                "market route; aggregated trades e=aggTrade (a,p,q,f,l,T,m,nq,st)"
            ),
            BINANCE_MARK_PRICE_STREAM: (
                "market route; e=markPriceUpdate (p,i,P,r,T,ap,st); T = next funding time"
            ),
        },
        "opened_at": None,
        "stopped_at": None,
        "elapsed_seconds": 0.0,
        "stop_reason": None,
        "min_record_seconds": WS_MIN_RECORD_SECONDS,
        "max_record_seconds": WS_MAX_RECORD_SECONDS,
        "targets": {
            "depthUpdate_events": BINANCE_WS_TARGET_DEPTH_EVENTS,
            "aggTrade_events": BINANCE_WS_TARGET_AGG_TRADE_EVENTS,
            "markPriceUpdate_events": BINANCE_WS_TARGET_MARK_PRICE_EVENTS,
            "depth_event_condition": 'data.e == "depthUpdate" or stream == "btcusdt@depth@100ms"',
        },
        "record_fields": ["recv_ts_ns", "source", "msg"],
        "record_note": (
            'msg is the unmodified raw payload parsed from JSON (keeps its original '
            '{"stream","data"} structure); source is the routed connection that delivered '
            'it ("public" or "market"). Lines are in arrival order across both connections; '
            "the two connections are concurrent so cross-source ordering is by local "
            "receive time."
        ),
        "event_count": 0,
        "counts_by_source": {},
        "counts_by_stream": {},
        "counts_by_event_type_e": {},
        "depth_update_events": 0,
        "agg_trade_events": 0,
        "mark_price_events": 0,
        "non_json_messages": 0,
        "connection_errors": {},
        "error": None,
    }
    counts_e: dict[str, int] = {}
    counts_stream: dict[str, int] = {}
    counts_source: dict[str, int] = {}
    records: list[dict[str, Any]] = []
    out_path = BINANCE_DIR / "ws_stream.jsonl"

    # --- connect both routed connections -----------------------------------
    sockets: dict[str, Any] = {}
    for conn in BINANCE_WS_CONNECTIONS:
        ws_conn, attempts, connect_errors = await _ws_connect_retry(conn["url"])
        entry["connections"][conn["name"]] = {
            "url": conn["url"],
            "streams": conn["streams"],
            "route_group": conn["route_group"],
            "expected_event_types": conn["expected_event_types"],
            "connect_attempts": attempts,
            "connect_errors": connect_errors,
            "closed_at": None,
            "close_error": None,
            "event_count": 0,
            "counts_by_stream": {},
            "counts_by_event_type_e": {},
        }
        if ws_conn is None:
            err = "websocket connect failed: " + " | ".join(connect_errors)
            entry["connections"][conn["name"]]["error"] = err
            entry["connection_errors"][conn["name"]] = err
        else:
            sockets[conn["name"]] = ws_conn

    if not sockets:
        entry["error"] = "all Binance websocket connections failed: " + "; ".join(
            f"{k}={v}" for k, v in entry["connection_errors"].items()
        )
        entry["stale_file_removed"] = discard_stale(out_path)
        rest_depth = meta.setdefault("rest", {}).setdefault("depth", {})
        rest_depth.update(
            {
                "status": None,
                "attempts": 0,
                "error": "depth snapshot not fetched: " + entry["error"],
                "fixture_file": None,
                "pending_mid_stream_snapshot": False,
                "stale_file_removed": discard_stale(BINANCE_DIR / "rest_depth_BTCUSDT.json"),
            }
        )
        meta["websocket"] = entry
        FAILURES.append(("binance_ws", entry["error"]))
        return {"events": 0, "by_e": {}, "by_stream": {}, "by_source": {}}

    queue: asyncio.Queue[tuple[str, int, str | None, str | None]] = asyncio.Queue()
    readers = [
        asyncio.create_task(_binance_ws_reader(name, ws_conn, queue))
        for name, ws_conn in sockets.items()
    ]
    open_sources = set(sockets)

    entry["opened_at"] = utc_now_iso()
    t0 = time.monotonic()
    depth_events = 0
    agg_trade_events = 0
    mark_price_events = 0
    # Mid-stream snapshot state machine (see module docstring).
    aligned_snapshot: dict[str, Any] | None = None
    snapshot_attempts = 0
    snapshot_fetch_failures = 0
    refetch_needed = False
    pending_verify_lid: int | None = None
    verified_live = False
    refetch_reasons: list[str] = []
    last_failed_snap_info: dict[str, Any] | None = None
    max_snapshot_fetches = BINANCE_SNAPSHOT_MAX_ATTEMPTS * 2
    try:
        while True:
            elapsed = time.monotonic() - t0
            if elapsed >= WS_MAX_RECORD_SECONDS:
                entry["stop_reason"] = f"max_duration_{WS_MAX_RECORD_SECONDS}s_reached"
                break
            remaining = max(0.05, min(WS_RECV_TIMEOUT_SECONDS, WS_MAX_RECORD_SECONDS - elapsed))
            try:
                source, ts_ns, text, closed_err = await asyncio.wait_for(
                    queue.get(), timeout=remaining
                )
            except TimeoutError:
                source, text, closed_err = None, None, None
            if source is not None:
                conn_entry = entry["connections"][source]
                if text is None:
                    # This routed connection ended (clean close or error).
                    open_sources.discard(source)
                    conn_entry["closed_at"] = utc_now_iso()
                    conn_entry["close_error"] = closed_err
                    if closed_err:
                        entry["connection_errors"][source] = f"connection closed: {closed_err}"
                    if not open_sources:
                        entry["stop_reason"] = "all_connections_closed"
                        break
                else:
                    counts_source[source] = counts_source.get(source, 0) + 1
                    conn_entry["event_count"] += 1
                    parsed = _parse_json_line(text)
                    if parsed is None:
                        entry["non_json_messages"] += 1
                    else:
                        # Raw payload kept unmodified; only wrapped with recv_ts_ns/source.
                        records.append({"recv_ts_ns": ts_ns, "source": source, "msg": parsed})
                        data = parsed.get("data") if isinstance(parsed, dict) else None
                        stream = parsed.get("stream") if isinstance(parsed, dict) else None
                        if isinstance(stream, str):
                            counts_stream[stream] = counts_stream.get(stream, 0) + 1
                            cstr = conn_entry["counts_by_stream"]
                            cstr[stream] = cstr.get(stream, 0) + 1
                        ev_type = None
                        if isinstance(data, dict):
                            ev_type = data.get("e")
                        if ev_type is None:
                            ev_type = "<missing>"
                        counts_e[str(ev_type)] = counts_e.get(str(ev_type), 0) + 1
                        cev = conn_entry["counts_by_event_type_e"]
                        cev[str(ev_type)] = cev.get(str(ev_type), 0) + 1
                        # Real depth events carry e="depthUpdate" (the older check for
                        # e="depth" never matched). Count by event type OR stream name.
                        is_depth_event = (
                            ev_type == "depthUpdate" or stream == BINANCE_DEPTH_STREAM
                        )
                        if is_depth_event:
                            depth_events += 1
                        elif ev_type == "aggTrade":
                            agg_trade_events += 1
                        elif ev_type == "markPriceUpdate":
                            mark_price_events += 1
                        # Mid-stream REST snapshot: requested after the first few
                        # depthUpdate events have been buffered, so lastUpdateId lands
                        # inside the recorded sequence. Verified live against the next
                        # event with u > lastUpdateId; re-fetched if the official rule
                        # (U <= lastUpdateId < u after dropping u <= lastUpdateId) fails.
                        should_fetch = (
                            depth_events >= BINANCE_SNAPSHOT_TRIGGER_DEPTH_EVENTS
                            and (snapshot_attempts == 0 or refetch_needed)
                            and snapshot_attempts + snapshot_fetch_failures < max_snapshot_fetches
                        )
                        if should_fetch:
                            refetch_needed = False
                            snap_payload, snap_info = await _fetch_depth_snapshot(client)
                            if snap_payload is None:
                                snapshot_fetch_failures += 1
                                last_failed_snap_info = snap_info
                                refetch_reasons.append(
                                    f"snapshot_fetch_failed: {snap_info.get('error')}"
                                )
                            else:
                                snapshot_attempts += 1
                                aligned_snapshot = snap_payload
                                pending_verify_lid = snap_payload.get("lastUpdateId")
                                meta.setdefault("rest", {})["depth"] = _depth_meta_entry(
                                    snap_info, snap_payload, depth_events, snapshot_attempts
                                )
                        elif (
                            aligned_snapshot is not None
                            and pending_verify_lid is not None
                            and is_depth_event
                            and isinstance(data, dict)
                        ):
                            d_U = data.get("U", 0)
                            d_u = data.get("u", 0)
                            if d_u > pending_verify_lid:
                                if d_U <= pending_verify_lid < d_u:
                                    verified_live = True
                                    pending_verify_lid = None
                                else:
                                    refetch_reasons.append(
                                        f"align_check_failed(attempt {snapshot_attempts}): "
                                        f"U={d_U} lastUpdateId={pending_verify_lid} u={d_u}"
                                    )
                                    pending_verify_lid = None
                                    if snapshot_attempts < BINANCE_SNAPSHOT_MAX_ATTEMPTS:
                                        refetch_needed = True
            now = time.monotonic() - t0
            if (
                now >= WS_MIN_RECORD_SECONDS
                and depth_events >= BINANCE_WS_TARGET_DEPTH_EVENTS
                and agg_trade_events >= BINANCE_WS_TARGET_AGG_TRADE_EVENTS
                and mark_price_events >= BINANCE_WS_TARGET_MARK_PRICE_EVENTS
            ):
                entry["stop_reason"] = (
                    f"min_duration_{WS_MIN_RECORD_SECONDS}s_and_targets_reached("
                    f"depthUpdate>={BINANCE_WS_TARGET_DEPTH_EVENTS},"
                    f"aggTrade>={BINANCE_WS_TARGET_AGG_TRADE_EVENTS},"
                    f"markPriceUpdate>={BINANCE_WS_TARGET_MARK_PRICE_EVENTS})"
                )
                break
    except Exception as exc:  # noqa: BLE001 - keep partial recording
        entry["error"] = f"websocket recv failed: {type(exc).__name__}: {exc}"
    finally:
        # Wall-clock recording window measured before closing (close may wait on handshake).
        entry["stopped_at"] = utc_now_iso()
        entry["elapsed_seconds"] = round(time.monotonic() - t0, 3)
        for task in readers:
            task.cancel()
        await asyncio.gather(*readers, return_exceptions=True)
        for ws_conn in sockets.values():
            try:
                await ws_conn.close()
            except Exception:  # noqa: BLE001, S110
                pass

    entry["event_count"] = len(records)
    entry["depth_update_events"] = depth_events
    entry["agg_trade_events"] = agg_trade_events
    entry["mark_price_events"] = mark_price_events
    entry["counts_by_source"] = dict(sorted(counts_source.items()))
    entry["counts_by_event_type_e"] = dict(sorted(counts_e.items()))
    entry["counts_by_stream"] = dict(sorted(counts_stream.items()))
    for conn_entry in entry["connections"].values():
        conn_entry["counts_by_stream"] = dict(sorted(conn_entry["counts_by_stream"].items()))
        conn_entry["counts_by_event_type_e"] = dict(
            sorted(conn_entry["counts_by_event_type_e"].items())
        )

    if aligned_snapshot is None:
        entry["sync_alignment"] = None
        depth_entry = meta.setdefault("rest", {}).setdefault("depth", {})
        depth_entry.update(
            {
                "error": "REST depth snapshot was not captured during the WS window"
                + (
                    f" (last failure: {last_failed_snap_info.get('error')})"
                    if last_failed_snap_info
                    else ""
                ),
                "fixture_file": None,
                "pending_mid_stream_snapshot": False,
                "stale_file_removed": discard_stale(BINANCE_DIR / "rest_depth_BTCUSDT.json"),
            }
        )
        if entry["error"] is None:
            entry["error"] = "REST depth snapshot was not captured during the WS window"
    else:
        last_raw = aligned_snapshot.get("lastUpdateId")
        if not isinstance(last_raw, int):
            raise ValueError("aligned depth snapshot is missing integer lastUpdateId")
        last = last_raw
        depths = [
            r["msg"]["data"]
            for r in records
            if isinstance(r.get("msg"), dict)
            and isinstance(r["msg"].get("data"), dict)
            and r["msg"]["data"].get("e") == "depthUpdate"
        ]
        dropped_depth = [d for d in depths if d.get("u", 0) <= last]
        kept_depth = [d for d in depths if d.get("u", 0) > last]
        first_depth = kept_depth[0] if kept_depth else None
        # Official USD-M rule: drop u < lastUpdateId; first processed event must
        # satisfy U <= lastUpdateId <= u; later events must satisfy pu == prev u.
        # Applied (conservative, also satisfies the Spot form): drop u <= lastUpdateId
        # and require U <= lastUpdateId < u on the first kept event.
        first_usdm = bool(
            first_depth and first_depth.get("U", 0) <= last <= first_depth.get("u", -1)
        )
        first_spot = bool(
            first_depth and first_depth.get("U", 0) <= last + 1 <= first_depth.get("u", -1)
        )
        first_strict = bool(
            first_depth and first_depth.get("U", 0) <= last < first_depth.get("u", -1)
        )
        first_ok = first_strict
        entry["sync_alignment"] = {
            "official_rule_usdm": (
                "open /public/stream and buffer -> GET /fapi/v1/depth -> drop events with "
                "u < lastUpdateId -> first processed event satisfies U <= lastUpdateId <= u "
                "-> each later event's pu equals the previous event's u"
            ),
            "applied_rule": (
                "drop depth events with u <= lastUpdateId (conservative; also satisfies the "
                "Spot form) and require U <= lastUpdateId < u on the first kept event"
            ),
            "snapshot_last_update_id": last,
            "snapshot_attempts": snapshot_attempts,
            "snapshot_fetch_failures": snapshot_fetch_failures,
            "refetch_reasons": refetch_reasons,
            "snapshot_captured_after_depth_events": meta.get("rest", {})
            .get("depth", {})
            .get("captured_after_depth_events"),
            "depth_events_total": len(depths),
            "dropped_u_le_last_update_id": len(dropped_depth),
            "queued_after_snapshot": len(kept_depth),
            "first_after_snapshot": (
                {k: first_depth.get(k) for k in ("U", "u", "pu")} if first_depth else None
            ),
            "first_satisfies_U_le_lastUpdateId_le_u": first_usdm,
            "first_satisfies_U_le_lastUpdateId_lt_u": first_strict,
            "first_satisfies_U_le_last_plus_1_le_u": first_spot,
            "accepted": first_ok,
            "live_verified_during_recording": verified_live,
            "pu_chain_contiguous_after_snapshot": all(
                kept_depth[i].get("pu") == kept_depth[i - 1].get("u")
                for i in range(1, len(kept_depth))
            ),
            "depth_events_source_connection": "public",
            "note": (
                "depthUpdate events come from the /public routed connection; aggTrade and "
                "markPriceUpdate come from the /market connection (see counts_by_source and "
                "connections.*.counts_by_event_type_e)"
            ),
        }
        if not first_ok and entry["error"] is None:
            entry["error"] = (
                "REST depth snapshot not aligned with ws_stream.jsonl: first depthUpdate "
                "with u > lastUpdateId does not satisfy U <= lastUpdateId < u"
            )

    missing_expected: list[str] = []
    if depth_events == 0:
        missing_expected.append("depthUpdate")
    if agg_trade_events == 0:
        missing_expected.append("aggTrade")
    if mark_price_events == 0:
        missing_expected.append("markPriceUpdate")
    entry["missing_expected_event_types"] = missing_expected
    if missing_expected and entry["error"] is None:
        entry["error"] = (
            "expected event types missing from the recording window: "
            + ", ".join(missing_expected)
        )

    if records:
        write_jsonl(out_path, records)
    else:
        entry["stale_file_removed"] = discard_stale(out_path)
        if entry["error"] is None:
            entry["error"] = "no websocket messages received within recording window"
    if entry["error"]:
        FAILURES.append(("binance_ws", entry["error"]))
    meta["websocket"] = entry
    return {
        "events": len(records),
        "by_e": entry["counts_by_event_type_e"],
        "by_stream": entry["counts_by_stream"],
        "by_source": entry["counts_by_source"],
    }


# ---------------------------------------------------------------------------
# Hyperliquid
# ---------------------------------------------------------------------------
def hl_subscribe_envelope(subscription: dict[str, Any]) -> dict[str, Any]:
    """Correct Hyperliquid WS subscribe envelope (NOT the bare subscription)."""
    return {"method": "subscribe", "subscription": subscription}


async def record_hyperliquid_rest(client: httpx.AsyncClient, meta: dict[str, Any]) -> None:
    rest_info: dict[str, Any] = {}

    # 1. meta
    payload, info = await fetch_json(client, "POST", HYPERLIQUID_REST_URL, {"type": "meta"})
    if payload is not None:
        write_json(HYPERLIQUID_DIR / "rest_meta.json", payload)
        info = {
            **info,
            "universe_count": len(payload.get("universe", [])) if isinstance(payload, dict) else None,
            "top_level_keys": sorted(payload.keys()) if isinstance(payload, dict) else None,
        }
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            HYPERLIQUID_DIR / "rest_meta.json"
        )}
    rest_info["meta"] = info

    # 2. metaAndAssetCtxs
    payload, info = await fetch_json(
        client, "POST", HYPERLIQUID_REST_URL, {"type": "metaAndAssetCtxs"}
    )
    if payload is not None:
        trim_note: dict[str, Any]
        if (
            isinstance(payload, list)
            and len(payload) == 2
            and isinstance(payload[0], dict)
            and isinstance(payload[1], list)
        ):
            universe = payload[0].get("universe", [])
            ctxs = payload[1]
            coin_to_index = {u.get("name"): i for i, u in enumerate(universe)}
            kept_indices = [
                coin_to_index[c] for c in HYPERLIQUID_CTX_KEEP_COINS if c in coin_to_index
            ]
            write_json(HYPERLIQUID_DIR / "rest_meta_and_asset_ctxs.json", payload)
            trim_note = {
                "trimmed": False,
                "criterion": "full raw response kept verbatim (no trimming applied by default)",
                "universe_count": len(universe),
                "ctxs_count": len(ctxs),
                "ctxs_index_alignment": (
                    "ctxs[i] corresponds to universe[i]; positions for BTC/ETH: "
                    + ", ".join(f"{c}={coin_to_index.get(c)}" for c in HYPERLIQUID_CTX_KEEP_COINS)
                ),
                "btc_eth_ctx_indices": kept_indices,
            }
        else:
            write_json(HYPERLIQUID_DIR / "rest_meta_and_asset_ctxs.json", payload)
            trim_note = {
                "trimmed": False,
                "criterion": "full raw response kept verbatim; unexpected shape",
                "shape_note": f"top-level type={type(payload).__name__}",
            }
        info = {**info, **trim_note}
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            HYPERLIQUID_DIR / "rest_meta_and_asset_ctxs.json"
        )}
    rest_info["meta_and_asset_ctxs"] = info

    # 3. l2Book BTC
    payload, info = await fetch_json(
        client, "POST", HYPERLIQUID_REST_URL, {"type": "l2Book", "coin": HYPERLIQUID_COIN}
    )
    if payload is not None:
        write_json(HYPERLIQUID_DIR / "rest_l2book_BTC.json", payload)
        levels = payload.get("levels") if isinstance(payload, dict) else None
        info = {
            **info,
            "coin": payload.get("coin") if isinstance(payload, dict) else None,
            "time": payload.get("time") if isinstance(payload, dict) else None,
            "bids_count": len(levels[0]) if isinstance(levels, list) and len(levels) >= 2 else None,
            "asks_count": len(levels[1]) if isinstance(levels, list) and len(levels) >= 2 else None,
        }
    else:
        info = {**info, "fixture_file": None, "stale_file_removed": discard_stale(
            HYPERLIQUID_DIR / "rest_l2book_BTC.json"
        )}
    rest_info["l2book_BTC"] = info
    meta["rest"] = rest_info


async def record_hyperliquid_ws(meta: dict[str, Any]) -> dict[str, Any]:
    ws, attempts, connect_errors = await _ws_connect_retry(HYPERLIQUID_WS_URL)
    entry: dict[str, Any] = {
        "url": HYPERLIQUID_WS_URL,
        "subscription_envelope": '{"method":"subscribe","subscription":{"type":...,"coin":"BTC"}}',
        "subscriptions": [hl_subscribe_envelope(s) for s in HYPERLIQUID_SUBSCRIPTIONS],
        "connect_attempts": attempts,
        "connect_errors": connect_errors,
        "opened_at": None,
        "stopped_at": None,
        "elapsed_seconds": 0.0,
        "stop_reason": None,
        "min_record_seconds": WS_MIN_RECORD_SECONDS,
        "max_record_seconds": WS_MAX_RECORD_SECONDS,
        "target_l2book_events": HYPERLIQUID_WS_TARGET_L2BOOK_EVENTS,
        "event_count": 0,
        "counts_by_channel": {},
        "non_json_messages": 0,
        "ping_sent": False,
        "pong_received": False,
        "pong_raw": None,
        "error": None,
    }
    counts: dict[str, int] = {}
    records: list[dict[str, Any]] = []
    out_path = HYPERLIQUID_DIR / "ws_l2book_trades_ctx.jsonl"

    if ws is None:
        entry["error"] = "websocket connect failed: " + " | ".join(connect_errors)
        entry["stale_file_removed"] = discard_stale(out_path)
        meta["websocket"] = entry
        FAILURES.append(("hyperliquid_ws", entry["error"]))
        return {"events": 0, "by_channel": {}}

    entry["opened_at"] = utc_now_iso()
    t0 = time.monotonic()
    l2book_events = 0
    try:
        for sub in HYPERLIQUID_SUBSCRIPTIONS:
            envelope = hl_subscribe_envelope(sub)
            await ws.send(json.dumps(envelope, separators=(",", ":")))
        ping_payload = {"method": "ping"}
        await ws.send(json.dumps(ping_payload, separators=(",", ":")))
        entry["ping_sent"] = True
        entry["ping_sent_at"] = utc_now_iso()
        while True:
            elapsed = time.monotonic() - t0
            if elapsed >= WS_MAX_RECORD_SECONDS:
                entry["stop_reason"] = f"max_duration_{WS_MAX_RECORD_SECONDS}s_reached"
                break
            remaining = max(0.05, min(WS_RECV_TIMEOUT_SECONDS, WS_MAX_RECORD_SECONDS - elapsed))
            text = await _ws_recv_text(ws, timeout=max(0.05, remaining))
            now = time.monotonic() - t0
            if text is not None:
                parsed = _parse_json_line(text)
                if parsed is None:
                    entry["non_json_messages"] += 1
                else:
                    # Raw message stored unmodified; only wrapped with recv_ts_ns.
                    records.append({"recv_ts_ns": time.time_ns(), "msg": parsed})
                    channel = parsed.get("channel") if isinstance(parsed, dict) else None
                    channel_key = str(channel) if channel is not None else "<missing>"
                    counts[channel_key] = counts.get(channel_key, 0) + 1
                    if channel == "pong":
                        entry["pong_received"] = True
                        entry["pong_raw"] = parsed
                    elif channel == "l2Book":
                        l2book_events += 1
            if (
                now >= WS_MIN_RECORD_SECONDS
                and l2book_events >= HYPERLIQUID_WS_TARGET_L2BOOK_EVENTS
            ):
                entry["stop_reason"] = (
                    f"min_duration_{WS_MIN_RECORD_SECONDS}s_and_target_"
                    f"{HYPERLIQUID_WS_TARGET_L2BOOK_EVENTS}_l2Book_events_reached"
                )
                break
    except Exception as exc:  # noqa: BLE001 - keep partial recording
        entry["error"] = f"websocket recv failed: {type(exc).__name__}: {exc}"
    finally:
        # Wall-clock recording window measured before close (close may wait on handshake).
        entry["stopped_at"] = utc_now_iso()
        entry["elapsed_seconds"] = round(time.monotonic() - t0, 3)
        try:
            await ws.close()
        except Exception:  # noqa: BLE001, S110
            pass

    entry["event_count"] = len(records)
    entry["counts_by_channel"] = dict(sorted(counts.items()))
    if not entry["pong_received"] and entry["error"] is None:
        entry["error"] = "pong not received after ping"
    if counts.get("error", 0) > 0 and entry["error"] is None:
        # A protocol-level error channel message means the subscription failed.
        entry["error"] = f"hyperliquid returned {counts['error']} error channel message(s)"
        entry["error_messages"] = [
            r["msg"].get("data")
            for r in records
            if isinstance(r.get("msg"), dict) and r["msg"].get("channel") == "error"
        ][:5]

    if records:
        write_jsonl(out_path, records)
    else:
        entry["stale_file_removed"] = discard_stale(out_path)
        if entry["error"] is None:
            entry["error"] = "no websocket messages received within recording window"
    if entry["error"]:
        FAILURES.append(("hyperliquid_ws", entry["error"]))
    meta["websocket"] = entry
    return {"events": len(records), "by_channel": entry["counts_by_channel"]}


# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
FAILURES: list[tuple[str, str]] = []


def _init_meta(exchange: str) -> dict[str, Any]:
    return {
        "fixture": "p2-public-market-data",
        "exchange": exchange,
        "access": "public market data only; no API key, no private key, no signed requests",
        "recorded_at_utc": utc_now_iso(),
        "recorded_date_utc": datetime.now(UTC).strftime("%Y-%m-%d"),
        "script": "scripts/record_p2_market_fixtures.py",
        "command": "uv run python scripts/record_p2_market_fixtures.py",
        "rest_timeout_seconds": HTTP_TIMEOUT_SECONDS,
        "rest_retries": HTTP_RETRIES,
        "ws_open_timeout_seconds": WS_OPEN_TIMEOUT_SECONDS,
        "ws_min_record_seconds": WS_MIN_RECORD_SECONDS,
        "ws_max_record_seconds": WS_MAX_RECORD_SECONDS,
        "error": None,
        "errors": [],
    }


async def run() -> int:
    FAILURES.clear()
    BINANCE_DIR.mkdir(parents=True, exist_ok=True)
    HYPERLIQUID_DIR.mkdir(parents=True, exist_ok=True)

    binance_meta = _init_meta("binance_usdm")
    hl_meta = _init_meta("hyperliquid")

    timeout = httpx.Timeout(HTTP_TIMEOUT_SECONDS, connect=HTTP_TIMEOUT_SECONDS)
    headers = {"User-Agent": USER_AGENT, "Accept": "application/json"}
    async with httpx.AsyncClient(timeout=timeout, headers=headers) as client:
        await record_binance_rest(client, binance_meta)
        await record_hyperliquid_rest(client, hl_meta)

        # Measure the legacy-unrouted vs /market-routed effect, then record both
        # routed connections (public + market) and the Hyperliquid stream.
        binance_meta["aggTrade_markPrice_probe"] = (
            await probe_binance_agg_trade_and_mark_price()
        )
        binance_counts = await record_binance_ws(binance_meta, client)
        hl_counts = await record_hyperliquid_ws(hl_meta)

    completed_at = utc_now_iso()
    for m in (binance_meta, hl_meta):
        m["completed_at_utc"] = completed_at
        if FAILURES:
            m["errors"] = [{"component": c, "error": e} for c, e in FAILURES]
            m["error"] = "; ".join(f"{c}: {e}" for c, e in FAILURES)

    write_json(BINANCE_DIR / "meta.json", binance_meta)
    write_json(HYPERLIQUID_DIR / "meta.json", hl_meta)

    print("=== P2 fixture recording summary ===")
    print(f"recorded_at_utc: {binance_meta['recorded_at_utc']}  completed_at_utc: {completed_at}")
    print("-- Binance USD-M Futures --")
    for name, info in binance_meta.get("rest", {}).items():
        print(
            f"  REST {name}: status={info.get('status')} bytes={info.get('response_bytes')} "
            f"attempts={info.get('attempts')} latency={info.get('latency_seconds')}s "
            f"error={info.get('error')}"
        )
    probe = binance_meta.get("aggTrade_markPrice_probe", {})
    print(
        "  PROBE aggTrade/markPrice@1s: "
        + ", ".join(
            f"{p.get('name')}={p.get('messages_received')} msgs/{p.get('elapsed_seconds')}s"
            for p in probe.get("probes", {}).values()
        )
        + f" outcome={probe.get('outcome')}"
        + f" routed_counts={probe.get('market_routed_counts_by_event_type_e')}"
    )
    print(
        f"  WS: events={binance_counts['events']} by_e={binance_counts['by_e']} "
        f"by_stream={binance_counts['by_stream']} by_source={binance_counts['by_source']} "
        f"elapsed={binance_meta['websocket'].get('elapsed_seconds')}s "
        f"stop={binance_meta['websocket'].get('stop_reason')} "
        f"error={binance_meta['websocket'].get('error')}"
    )
    sync = binance_meta["websocket"].get("sync_alignment") or {}
    print(
        f"  DEPTH SYNC: lastUpdateId={sync.get('snapshot_last_update_id')} "
        f"snapshot_attempts={sync.get('snapshot_attempts')} "
        f"dropped={sync.get('dropped_u_le_last_update_id')} "
        f"kept={sync.get('queued_after_snapshot')} "
        f"first={sync.get('first_after_snapshot')} "
        f"U<=L<u={sync.get('first_satisfies_U_le_lastUpdateId_lt_u')} "
        f"U<=L<=u={sync.get('first_satisfies_U_le_lastUpdateId_le_u')} "
        f"pu_chain={sync.get('pu_chain_contiguous_after_snapshot')} "
        f"refetch_reasons={sync.get('refetch_reasons')}"
    )
    print("-- Hyperliquid --")
    for name, info in hl_meta.get("rest", {}).items():
        print(
            f"  REST {name}: status={info.get('status')} bytes={info.get('response_bytes')} "
            f"attempts={info.get('attempts')} latency={info.get('latency_seconds')}s "
            f"error={info.get('error')}"
        )
    print(
        f"  WS: events={hl_counts['events']} by_channel={hl_counts['by_channel']} "
        f"elapsed={hl_meta['websocket'].get('elapsed_seconds')}s "
        f"pong={hl_meta['websocket'].get('pong_received')} "
        f"stop={hl_meta['websocket'].get('stop_reason')} "
        f"error={hl_meta['websocket'].get('error')}"
    )
    if FAILURES:
        print("FAILURES:")
        for c, e in FAILURES:
            print(f"  - {c}: {e}")
        return 1
    return 0


def main() -> None:
    if not sys.version_info >= (3, 11):
        raise SystemExit("Python >= 3.11 required")
    raise SystemExit(asyncio.run(run()))


if __name__ == "__main__":
    main()
