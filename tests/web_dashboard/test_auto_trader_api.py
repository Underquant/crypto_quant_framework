"""Dashboard endpoints controlling execution/auto_trader.py (mode, plan approval, flatten)."""
from __future__ import annotations

import pytest
from fastapi.testclient import TestClient

from execution import auto_trader_control as ctl
from execution import storage as execution_storage
from web_dashboard.backend import config, db
from web_dashboard.backend.main import app

TEST_API_TOKEN = "test-dashboard-token"
API = "/api/dashboard/auto_trader"


@pytest.fixture
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("DASHBOARD_API_TOKEN", TEST_API_TOKEN)
    monkeypatch.setattr(config, "SQLITE_PATH", tmp_path / "dashboard_test.db")
    monkeypatch.setattr(config, "PREVIEW_TOKEN_TTL_SECONDS", 120)
    monkeypatch.setattr(config, "AUTO_EXCHANGE", "paper")
    monkeypatch.setattr(config, "AUTO_MARKET", "spot")
    with db.connect(config.SQLITE_PATH) as conn:
        db.ensure_schema(conn)
    test_client = TestClient(app)
    test_client.headers.update({"Authorization": f"Bearer {TEST_API_TOKEN}"})
    return test_client


def _seed_plan(expires_in_ms: int = 600_000) -> dict:
    plan = {
        "plan_id": "paper:spot:300s:20260101T000000Z", "cycle_id": "paper:spot:300s:20260101T000000Z",
        "exchange": "paper", "market": "spot", "status": ctl.PLAN_PENDING,
        "created_at_ms": ctl.now_ms(), "expires_at_ms": ctl.now_ms() + expires_in_ms,
        "orders": [{"symbol_canonical": "paper:BTC/USDT:SPOT", "side": "BUY", "quantity": "1", "reference_price": "100", "estimated_notional": "100"}],
    }
    with execution_storage.connect(config.SQLITE_PATH) as conn:
        ctl.save_plan(conn, plan)
    return plan


def _plan_status() -> str:
    with execution_storage.connect(config.SQLITE_PATH) as conn:
        return ctl.get_plan(conn)["status"]


def test_requires_bearer_token(client):
    assert client.get(f"{API}/status", headers={"Authorization": ""}).status_code == 401
    assert client.post(f"{API}/mode", json={"mode": "PAUSED"}, headers={"Authorization": "Bearer wrong"}).status_code == 401


def test_status_and_mode_switch(client):
    status = client.get(f"{API}/status").json()
    assert status["control"]["mode"] == "AUTO" and status["exchange"] == "paper"
    assert status["pending_plan"] is None and status["recent_cycles"] == []
    resp = client.post(f"{API}/mode", json={"mode": "PAUSED", "reason": "manual"})
    assert resp.status_code == 200 and resp.json()["mode"] == "PAUSED"
    assert client.get(f"{API}/status").json()["control"]["mode"] == "PAUSED"
    assert client.post(f"{API}/mode", json={"mode": "YOLO"}).status_code == 422
    entries = client.get("/api/dashboard/audit_log").json()["entries"]
    assert any(e["action_type"] == "auto_trader_mode" for e in entries)


def test_plan_approve_requires_preview_token_and_is_single_use(client):
    plan = _seed_plan()
    assert client.post(f"{API}/plan/approve", json={"plan_id": plan["plan_id"], "token": "forged"}).status_code == 400
    assert _plan_status() == ctl.PLAN_PENDING
    preview = client.post(f"{API}/plan/preview", json={"plan_id": plan["plan_id"]}).json()
    body = {"plan_id": plan["plan_id"], "token": preview["token"]}
    resp = client.post(f"{API}/plan/approve", json=body)
    assert resp.status_code == 200, resp.text
    assert _plan_status() == ctl.PLAN_APPROVED
    assert client.post(f"{API}/plan/approve", json=body).status_code == 400  # replay


def test_plan_reject_and_expired_plan(client):
    plan = _seed_plan()
    assert client.post(f"{API}/plan/reject", json={"plan_id": plan["plan_id"], "reason": "no"}).status_code == 200
    assert _plan_status() == ctl.PLAN_REJECTED
    assert client.post(f"{API}/plan/preview", json={"plan_id": plan["plan_id"]}).status_code == 400
    expired = _seed_plan(expires_in_ms=-1)
    assert client.post(f"{API}/plan/preview", json={"plan_id": expired["plan_id"]}).status_code == 400
    assert _plan_status() == ctl.PLAN_EXPIRED


def test_flatten_requires_confirm_and_pauses(client):
    preview = client.post(f"{API}/flatten/preview").json()
    with execution_storage.connect(config.SQLITE_PATH) as conn:
        assert ctl.get_flatten(conn) is None
    bad = client.post(f"{API}/flatten/confirm", json={"request_id": preview["request_id"], "token": "x"})
    assert bad.status_code == 400
    ok = client.post(f"{API}/flatten/confirm", json={"request_id": preview["request_id"], "token": preview["token"]})
    assert ok.status_code == 200 and ok.json()["mode"] == "PAUSED"
    status = client.get(f"{API}/status").json()
    assert status["control"]["mode"] == "PAUSED"
    assert status["flatten"]["status"] == ctl.FLATTEN_REQUESTED and status["flatten"]["exchange"] == "paper"
