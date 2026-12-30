"""End-to-end API tests: preview->confirm token flow, risk rejection behavior,
and audit-log correctness, driven through FastAPI's TestClient against the
real app (``web_dashboard.backend.main:app``) and a temporary SQLite file.

STATUS -- please read before trusting this file: this suite was written
and reviewed line-by-line, and every file it imports was syntax-checked
with `ast.parse()`, but it was **not** executed in the sandbox that
produced this delivery. That sandbox's code-execution tool runs in an
isolated namespace that cannot resolve this project's own package layout
(`import core`, `import web_dashboard`, etc. all fail with
`ModuleNotFoundError` there, and the tool does not expose a way to extend
`sys.path`/`sys.modules`, nor any shell/subprocess access to invoke `pytest`
as an external process). This mirrors -- and is disclosed for the same
reason as -- this project's own DELIVERY_NOTES.md §3f ("pytest has never
actually been executed in this development sandbox"): manual review is not
a substitute for running it. **Run this file for real**
(`pytest tests/web_dashboard/test_api_rebalance_and_params.py -v`) before
trusting any "passes" claim about the HTTP layer -- unlike
`test_security_tokens.py`, `test_db_layer.py`, and
`tests/test_dashboard_risk_gate.py`, which *were* actually executed (via
sandbox-specific import workarounds documented in each of those files) and
are known-good today.
"""
from __future__ import annotations

import pytest
from fastapi.testclient import TestClient

from web_dashboard.backend import config, db, risk_service
from web_dashboard.backend.main import app


TEST_API_TOKEN = "test-dashboard-token"


@pytest.fixture
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("DASHBOARD_API_TOKEN", TEST_API_TOKEN)
    monkeypatch.setattr(config, "SQLITE_PATH", tmp_path / "dashboard_test.db")
    monkeypatch.setattr(config, "PREVIEW_TOKEN_TTL_SECONDS", 120)
    with db.connect(config.SQLITE_PATH) as conn:
        db.ensure_schema(conn)
    test_client = TestClient(app)
    test_client.headers.update({"Authorization": f"Bearer {TEST_API_TOKEN}"})
    return test_client


def _seed_snapshot(exchange: str = "mock") -> None:
    """Seed a small account so the default strategy's rebalance stays within the default risk limits.

    2000 USDT + 0.1 BTC @ 100 -> equity 2010; the default 0.5 BTC weight plans a ~995 USDT
    buy, below ``DashboardRiskLimits.max_order_notional`` (2000). A larger balance would
    (correctly) be rejected by the risk gate and could not exercise the happy path.
    """
    import json
    import time

    with db.connect(config.SQLITE_PATH) as conn:
        conn.execute(
            "INSERT INTO account_snapshots(exchange, snapshot_at_ms, balances_json, positions_json) VALUES (?,?,?,?)",
            (
                exchange,
                int(time.time() * 1000),
                json.dumps([{"asset": "USDT", "free": "2000", "locked": "0", "updated_at_ms": 0}]),
                json.dumps(
                    [
                        {
                            "exchange": exchange,
                            "base": "BTC",
                            "quote": "USDT",
                            "market_type": "SPOT",
                            "native_symbol": "BTCUSDT",
                            "side": "LONG",
                            "quantity": "0.1",
                            "entry_price": "100",
                            "updated_at_ms": 0,
                            "unrealized_pnl": "0",
                            "realized_pnl": "0",
                        }
                    ]
                ),
            ),
        )
        conn.commit()


def test_read_only_endpoints_return_empty_gracefully(client):
    assert client.get("/api/dashboard/performance").status_code == 200
    assert client.get("/api/dashboard/positions").json()["positions"] == []
    assert client.get("/api/dashboard/orders").json()["orders"] == []
    assert client.get("/api/dashboard/risk_status").status_code == 200
    params = client.get("/api/dashboard/strategy_params").json()
    assert params["strategy_name"] == "target_weight_v1"
    assert len(params["params"]) > 0


def test_rebalance_confirm_without_preview_token_is_rejected(client):
    resp = client.post(
        "/api/dashboard/rebalance/confirm?exchange=mock",
        json={"request_id": "fake-id", "token": "not-a-real-token", "actor": "tester"},
    )
    assert resp.status_code == 200  # business rejection, not an HTTP error
    body = resp.json()
    assert body["accepted"] is False
    assert "token" in (body["error"] or "").lower() or "格式" in (body["error"] or "")


def test_rebalance_preview_then_confirm_happy_path(client):
    _seed_snapshot()
    preview = client.post("/api/dashboard/rebalance/preview?exchange=mock", json={"actor": "tester"}).json()
    assert "token" in preview
    assert preview["risk_result"]["passed"] is True

    confirm = client.post(
        "/api/dashboard/rebalance/confirm?exchange=mock",
        json={"request_id": preview["request_id"], "token": preview["token"], "actor": "tester"},
    ).json()
    assert confirm["accepted"] is True
    assert len(confirm["orders"]) > 0

    # audit log has request/risk_check/execution for both preview and confirm
    audit = client.get(f"/api/dashboard/audit_log?request_id={preview['request_id']}").json()["entries"]
    steps = [e["step"] for e in audit]
    assert "request" in steps and "risk_check" in steps and "execution" in steps


def test_rebalance_confirm_token_is_single_use(client):
    _seed_snapshot()
    preview = client.post("/api/dashboard/rebalance/preview?exchange=mock", json={"actor": "tester"}).json()
    body = {"request_id": preview["request_id"], "token": preview["token"], "actor": "tester"}

    first = client.post("/api/dashboard/rebalance/confirm?exchange=mock", json=body).json()
    assert first["accepted"] is True

    second = client.post("/api/dashboard/rebalance/confirm?exchange=mock", json=body).json()
    assert second["accepted"] is False
    assert "已被使用" in (second["error"] or "")


def test_rebalance_confirm_rejected_when_kill_switch_enabled(client):
    _seed_snapshot()
    with db.connect(config.SQLITE_PATH) as conn:
        gate = risk_service.load_risk_gate(conn)
        gate.limits.trading_halted = True
        db.set_config(
            conn,
            "dashboard_risk_limits",
            {
                "max_order_notional": str(gate.limits.max_order_notional),
                "max_total_rebalance_notional": str(gate.limits.max_total_rebalance_notional),
                "daily_loss_limit": str(gate.limits.daily_loss_limit),
                "max_orders_per_rebalance": gate.limits.max_orders_per_rebalance,
                "trading_halted": True,
            },
        )

    preview = client.post("/api/dashboard/rebalance/preview?exchange=mock", json={"actor": "tester"}).json()
    assert preview["risk_result"]["passed"] is False
    assert "暂停" in preview["risk_result"]["reason"]

    confirm = client.post(
        "/api/dashboard/rebalance/confirm?exchange=mock",
        json={"request_id": preview["request_id"], "token": preview["token"], "actor": "tester"},
    ).json()
    assert confirm["accepted"] is False
    assert "暂停" in confirm["error"]

    risk_status = client.get("/api/dashboard/risk_status").json()
    assert risk_status["rejection_count_today"] >= 1


def test_params_preview_rejects_out_of_range_value(client):
    resp = client.post(
        "/api/dashboard/params/preview",
        json={"actor": "tester", "new_values": {"rebalance_threshold_pct": "5"}},  # max is 1
    )
    assert resp.status_code == 400


def test_params_preview_then_confirm_happy_path(client):
    preview = client.post(
        "/api/dashboard/params/preview",
        json={"actor": "tester", "new_values": {"rebalance_threshold_pct": "0.05"}},
    ).json()
    assert preview["risk_result"]["passed"] is True

    confirm = client.post(
        "/api/dashboard/params/confirm",
        json={
            "request_id": preview["request_id"],
            "token": preview["token"],
            "actor": "tester",
            "new_values": {"rebalance_threshold_pct": "0.05"},
        },
    ).json()
    assert confirm["accepted"] is True
    assert confirm["applied_params"]["rebalance_threshold_pct"] == "0.05"

    params = client.get("/api/dashboard/strategy_params").json()
    row = next(p for p in params["params"] if p["name"] == "rebalance_threshold_pct")
    assert row["current_value"] == "0.05"


def test_params_confirm_rejects_mismatched_values_from_preview(client):
    """Confirm must bind to the exact values previewed -- changing a value
    between preview and confirm must be rejected, not silently applied."""
    preview = client.post(
        "/api/dashboard/params/preview",
        json={"actor": "tester", "new_values": {"rebalance_threshold_pct": "0.05"}},
    ).json()

    confirm = client.post(
        "/api/dashboard/params/confirm",
        json={
            "request_id": preview["request_id"],
            "token": preview["token"],
            "actor": "tester",
            "new_values": {"rebalance_threshold_pct": "0.99"},  # tampered after preview
        },
    ).json()
    assert confirm["accepted"] is False


# --------------------------------------------------------------------
# API authentication (web_dashboard/backend/auth.py)
# --------------------------------------------------------------------


def test_missing_or_wrong_bearer_token_is_rejected(client):
    for headers in ({"Authorization": ""}, {"Authorization": "Bearer wrong"}, {"Authorization": f"Basic {TEST_API_TOKEN}"}):
        resp = client.get("/api/dashboard/risk_status", headers=headers)
        assert resp.status_code == 401
    resp = client.post("/api/dashboard/kill_switch", json={"halted": True, "actor": "x", "reason": "r"}, headers={"Authorization": ""})
    assert resp.status_code == 401


def test_unset_api_token_fails_closed(client, monkeypatch):
    monkeypatch.delenv("DASHBOARD_API_TOKEN", raising=False)
    assert client.get("/api/dashboard/risk_status").status_code == 503


def test_actor_comes_from_authenticated_identity_not_body(client, monkeypatch):
    monkeypatch.setenv("DASHBOARD_ACTOR", "ops-alice")
    resp = client.post("/api/dashboard/kill_switch", json={"halted": False, "actor": "spoofed", "reason": "test"})
    assert resp.status_code == 200
    assert resp.json()["actor"] == "ops-alice"
