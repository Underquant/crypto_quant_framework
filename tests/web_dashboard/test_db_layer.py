"""Unit tests for web_dashboard/backend/db.py: config round-trip, the
3-step audit log sequence, and single-use token-nonce enforcement.

STATUS: executed for real in the delivery sandbox against a throwaway
SQLite file (see web_dashboard/README.md "测试执行情况"). Uses only the
Python standard library (`sqlite3`, `tempfile`) plus this module, so it
runs in any environment without SQLAlchemy installed.
"""
from __future__ import annotations

import json
import time

import pytest

from web_dashboard.backend import db


@pytest.fixture
def conn(tmp_path):
    with db.connect(tmp_path / "test.db") as connection:
        yield connection


def test_config_round_trip(conn):
    db.set_config(conn, "dashboard_risk_limits", {"max_order_notional": "2000"})
    assert db.get_config(conn, "dashboard_risk_limits") == {"max_order_notional": "2000"}
    assert db.get_config(conn, "does_not_exist") is None


def test_config_upsert_overwrites(conn):
    db.set_config(conn, "k", {"v": 1})
    db.set_config(conn, "k", {"v": 2})
    assert db.get_config(conn, "k") == {"v": 2}


def test_audit_log_three_step_sequence(conn):
    rid = "req-001"
    db.append_audit_log(conn, request_id=rid, actor="alice", action_type="rebalance_confirm", step="request", request_payload={"x": 1})
    db.append_audit_log(conn, request_id=rid, actor="alice", action_type="rebalance_confirm", step="risk_check", request_payload={}, risk_result={"passed": True})
    db.append_audit_log(conn, request_id=rid, actor="alice", action_type="rebalance_confirm", step="execution", request_payload={}, execution_result={"status": "FILLED"})

    rows = db.list_audit_log(conn, request_id=rid)
    assert [r["step"] for r in rows] == ["request", "risk_check", "execution"]
    assert rows[1]["risk_result_json"] == {"passed": True}
    assert rows[2]["execution_result_json"] == {"status": "FILLED"}


def test_audit_log_rejected_step_recorded(conn):
    rid = "req-002"
    db.append_audit_log(conn, request_id=rid, actor="bob", action_type="rebalance_confirm", step="risk_check", request_payload={}, risk_result={"passed": False, "reason": "日内亏损超限"})
    rows = db.list_audit_log(conn, request_id=rid)
    assert rows[0]["risk_result_json"]["passed"] is False
    assert "日内亏损超限" in rows[0]["risk_result_json"]["reason"]


def test_single_use_token_nonce_enforced(conn):
    db.consume_token_nonce(conn, "nonce-abc")
    with pytest.raises(db.TokenAlreadyConsumedError):
        db.consume_token_nonce(conn, "nonce-abc")


def test_list_orders_empty_on_fresh_db(conn):
    assert db.list_orders(conn) == []
    assert db.list_trades(conn) == []


def test_account_snapshot_round_trip(conn):
    conn.execute(
        "INSERT INTO account_snapshots(exchange, snapshot_at_ms, balances_json, positions_json) VALUES (?,?,?,?)",
        ("mock", int(time.time() * 1000), json.dumps([{"asset": "USDT", "free": "1000", "locked": "0"}]), json.dumps([])),
    )
    conn.commit()
    snaps = db.list_account_snapshots(conn, exchange="mock")
    assert len(snaps) == 1
    assert snaps[0]["balances_json"][0]["asset"] == "USDT"
