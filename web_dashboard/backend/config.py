"""Dashboard configuration: paths, token TTL, and the HMAC signing secret.

Nothing here reads exchange credentials -- same no-credentials-in-this-repo
posture as the rest of the project (see root README section 2). The only
secret this module manages is the dashboard's own preview/confirm token
signing key, which protects an internal two-step workflow, not an exchange
account.
"""
from __future__ import annotations

import os
from pathlib import Path

# Project root = two levels above this file (web_dashboard/backend/config.py
# -> web_dashboard/backend -> web_dashboard -> <project root>).
PROJECT_ROOT = Path(__file__).resolve().parent.parent.parent

# Same SQLite file location docker-compose.yml and storage/sqlite_models.py
# already use (./data/sqlite), so the dashboard reads/writes the exact same
# database the rest of the framework uses -- no separate datastore.
DEFAULT_SQLITE_PATH = PROJECT_ROOT / "data" / "sqlite" / "app.db"
SQLITE_PATH = Path(os.environ.get("DASHBOARD_SQLITE_PATH", str(DEFAULT_SQLITE_PATH)))

# How long a preview token (rebalance or params change) remains valid
# before `confirm` must be rejected and a fresh preview required. Short on
# purpose: a preview reflects a point-in-time risk/market snapshot and
# should not be confirmable long after it was computed.
PREVIEW_TOKEN_TTL_SECONDS = int(os.environ.get("DASHBOARD_PREVIEW_TOKEN_TTL_SECONDS", "120"))

# HMAC signing key for preview/confirm tokens. A random key is generated at
# startup if none is configured, which is fine for a single-process
# deployment (tokens just need to survive the few minutes between preview
# and confirm) but means restarting the process invalidates all
# outstanding previews -- documented in web_dashboard/README.md.
_env_secret = os.environ.get("DASHBOARD_TOKEN_SECRET")
if _env_secret:
    TOKEN_SECRET = _env_secret.encode("utf-8")
else:
    import secrets as _secrets

    TOKEN_SECRET = _secrets.token_bytes(32)

# Exchange + market used for the mock-adapter-backed order submission path.
# Deliberately hardcoded to the network-free mock adapter rather than
# configurable to a real exchange here -- see web_dashboard/README.md
# "已知限制" for exactly why and how to change it once an adapter has gone
# through this project's own go-live checklist (DELIVERY_NOTES.md).
EXECUTION_EXCHANGE = os.environ.get("DASHBOARD_EXECUTION_EXCHANGE", "mock")
EXECUTION_MARKET = os.environ.get("DASHBOARD_EXECUTION_MARKET", "spot")

# Automatic trading runner (execution/auto_trader.py) that the dashboard's
# "全自动交易" panel controls. Must match the runner's own AUTO_EXCHANGE/AUTO_MARKET.
AUTO_EXCHANGE = os.environ.get("AUTO_EXCHANGE", "paper").strip().lower()
AUTO_MARKET = os.environ.get("AUTO_MARKET", "spot").strip().lower()
AUTO_DEFAULT_MODE = os.environ.get("AUTO_DEFAULT_MODE", "AUTO").strip().upper()
