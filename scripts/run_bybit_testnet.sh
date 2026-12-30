#!/usr/bin/env bash
# Bybit testnet 本地启动器。
# 凭证只从同目录 .env.bybit 加载到当前 shell 环境：不作为命令行参数、
# 不打印、不上传、不写入日志；仅输出「是否已配置」的布尔值。
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
ENV_FILE="$ROOT/.env.bybit"
cd "$ROOT"

if [[ ! -f "$ENV_FILE" ]]; then
  echo "缺少 $ENV_FILE" >&2
  exit 1
fi

set -a
# shellcheck disable=SC1090
source "$ENV_FILE"
set +a

# 强制锁定测试网与单一市场，避免误改 .env.bybit 指向主网或混用市场
export BYBIT_TESTNET=true
export BYBIT_USE_MAINNET=false
export AUTO_TRADER_ALLOW_LIVE=true
export AUTO_EXCHANGE=bybit
export AUTO_MARKET=perpetual
export RECON_EXCHANGE=bybit
export RECON_MARKET=perpetual
export RECON_DB_PATH=data/sqlite/app.db

PY="$ROOT/.venv/bin/python"
UVICORN="$ROOT/.venv/bin/uvicorn"

require_credentials() {
  local missing=()
  [[ -n "${BYBIT_API_KEY:-}" ]] || missing+=("BYBIT_API_KEY")
  [[ -n "${BYBIT_API_SECRET:-}" ]] || missing+=("BYBIT_API_SECRET")
  if (( ${#missing[@]} > 0 )); then
    echo "未配置：${missing[*]}。请在本机 $ENV_FILE 中自行填写（不要把密钥发到聊天里）。" >&2
    exit 2
  fi
}

case "${1:-help}" in
  check)
    "$PY" - <<'PY'
from adapters.bybit.config import BybitConfig
from execution.auto_trader import AutoTraderSettings, check_live_allowed

cfg = BybitConfig.from_env()
s = AutoTraderSettings.from_env()
print("target:", cfg.endpoints.rest_base_url)
print("is_testnet:", cfg.is_testnet)
print("api_key_set:", bool(cfg.api_key))
print("api_secret_set:", bool(cfg.api_secret))
print("auto_exchange:", s.exchange, "auto_market:", s.market)
check_live_allowed(s.exchange, s.allow_live)
print("live_gate: passed (testnet only)")
PY
    ;;
  dashboard)
    exec "$UVICORN" web_dashboard.backend.main:app --host 127.0.0.1 --port 8787
    ;;
  once)
    require_credentials
    exec "$PY" -m execution.auto_trader --once
    ;;
  auto-trader)
    require_credentials
    exec "$PY" -m execution.auto_trader
    ;;
  reconciliation)
    require_credentials
    exec "$PY" -m execution.reconciliation_service
    ;;
  *)
    echo "用法: $0 {check|dashboard|once|auto-trader|reconciliation}" >&2
    exit 1
    ;;
esac
