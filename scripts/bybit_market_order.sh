#!/usr/bin/env bash
# 直发单笔 Bybit Demo Trading 市价单（默认 0.01 BTC 多单，BTCUSDT 永续），
# 对齐参考 bybit_demo.ipynb 的 ccxt enableDemoTrading(True) / BybitEnvironment.DEMO。
# 凭证只从 .env.bybit 加载到当前 shell 环境：不打印、不回传、不记录密钥内容。
# 强制锁定 demo（api-demo.bybit.com），永不触碰 testnet/主网，绕过风控/数据库，仅用于测试。
#
# 用法:
#   ./scripts/bybit_market_order.sh [数量=0.01] [BUY|SELL=BUY] [代理URL=http://127.0.0.1:3067]
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="$ROOT/.env.bybit"
cd "$ROOT"

if [[ ! -f "$ENV_FILE" ]]; then
  echo "缺少 $ENV_FILE" >&2
  exit 1
fi

QTY="${1:-0.01}"
SIDE="${2:-BUY}"
SIDE="$(echo "$SIDE" | tr '[:lower:]' '[:upper:]')"
if [[ "$SIDE" != "BUY" && "$SIDE" != "SELL" ]]; then
  echo "SIDE 只能是 BUY 或 SELL" >&2
  exit 1
fi
PROXY="${3:-http://127.0.0.1:3067}"

set -a
# shellcheck disable=SC1090
source "$ENV_FILE"
set +a

export BYBIT_DEMO=true
export BYBIT_TESTNET=true
export BYBIT_USE_MAINNET=false

[[ -n "${BYBIT_API_KEY:-}" && -n "${BYBIT_API_SECRET:-}" ]] || {
  echo "未配置 BYBIT_API_KEY / BYBIT_API_SECRET，请在本机 $ENV_FILE 中填写。" >&2
  exit 2
}

"$ROOT/.venv/bin/python" - "$QTY" "$SIDE" "$PROXY" <<'PY'
import asyncio, sys, time
from decimal import Decimal
import aiohttp
from adapters.bybit.config import BybitConfig
from adapters.bybit.auth import BybitHmacAuth
from adapters.bybit.rest_client import BybitRestClient
from adapters.bybit.trading import BybitLinearTrading
from core.order import OrderSide, OrderType, OrderStatus
from core.symbol import MarketType, Symbol

qty, side, proxy = Decimal(sys.argv[1]), OrderSide(sys.argv[2]), sys.argv[3] or None
cfg = BybitConfig.from_env()
assert cfg.is_demo and cfg.endpoints.rest_base_url == "https://api-demo.bybit.com", "REFUSING: not demo"
SYM = Symbol(base="BTC", quote="USDT", market_type=MarketType.LINEAR_PERPETUAL, exchange="bybit", native_symbol="BTCUSDT")

async def main():
    auth = BybitHmacAuth(cfg.api_key, cfg.api_secret, cfg.recv_window_ms)
    session = aiohttp.ClientSession(proxy=proxy, timeout=aiohttp.ClientTimeout(total=15))
    rest = BybitRestClient(cfg, auth, session=session)
    trading = BybitLinearTrading(cfg, auth, rest=rest)
    try:
        spec = await trading.get_trading_rules(SYM)
        print("endpoint:", cfg.endpoints.rest_base_url, "proxy:", proxy or "none")
        print("instrument:", SYM.canonical, "qty_step:", spec.precision.quantity.step,
              "min_qty:", spec.precision.quantity.min_value, "min_notional:", spec.precision.min_notional)
        if spec.precision.quantity.min_value and qty < spec.precision.quantity.min_value:
            raise RuntimeError("qty below minOrderQty")
        if qty % spec.precision.quantity.step != 0:
            raise RuntimeError("qty not aligned to qtyStep")
        balances = await trading.get_balances()
        usdt = next((b for b in balances if b.asset == "USDT"), None)
        print("USDT free:", usdt.free if usdt else "0")
        coid = f"manual-btc-{side.value.lower()}-{int(time.time())}"
        order = await trading.place_order(SYM, side, OrderType.MARKET, qty, client_order_id=coid)
        print("SUBMITTED:", "orderLinkId=", order.client_order_id, "orderId=", order.exchange_order_id,
              "side=", order.side.value, "type=", order.order_type.value, "qty=", order.quantity)
        for i in range(6):
            await asyncio.sleep(1)
            try:
                got = await trading.get_order(SYM, client_order_id=coid)
                print("poll", i, "status=", got.status.value, "filled=", got.filled_quantity,
                      "avg_price=", got.average_fill_price)
                if got.status in (OrderStatus.FILLED, OrderStatus.REJECTED, OrderStatus.CANCELED, OrderStatus.EXPIRED):
                    break
            except Exception as e:
                print("poll", i, "error:", type(e).__name__, str(e)[:200])
        positions = await trading.get_positions(SYM)
        print("positions:", [(p.symbol.canonical, p.side.value, str(p.quantity), str(p.entry_price)) for p in positions])
    finally:
        await trading.close()

asyncio.run(main())
PY
