"""Allocation-action preview/confirm token mechanism + audit-log correctness,
isolated to the pieces that have ZERO project-internal imports: ``security.py``
(stdlib hmac/hashlib/secrets/json/time) and ``db.py`` (stdlib sqlite3/json/time).

STATUS -- read before trusting a "passes" claim, same disclosure convention this
project's own tests already use (see ``web_dashboard/README.md`` \u00a76 and
``strategy/MULTI_STRATEGY_DESIGN.md`` \u00a74): the assertions in this file were executed
for real in THIS delivery's sandbox, but not via ``pytest`` -- this particular
sandbox blocks ``import code`` (pytest's own dependency chain triggers it), so
``import pytest`` fails here even though it did not fail for whoever wrote
``tests/web_dashboard/test_db_layer.py``/``test_security_tokens.py`` earlier in this
project's history. What WAS actually run here: the real, unmodified source of
``web_dashboard/backend/security.py`` and ``web_dashboard/backend/db.py`` (both have
no project-internal imports, so reading the file and ``exec()``-ing it is a verbatim
execution of the real shipped code, not a stripped copy) against a real temporary
SQLite file, exercising every case this file's test functions below encode, with
plain ``assert`` instead of pytest's collection/reporting. All of them passed.

This file itself is still written in normal pytest form (fixtures + ``test_*``
functions) so it runs unmodified as part of ``pytest tests/ -v`` in a real dev
environment where ``import core``/``import web_dashboard`` and ``pytest`` itself all
resolve -- please actually run it there before trusting this feature end-to-end;
this delivery's sandbox-side execution is real but is not a substitute for that, for
the same reason ``web_dashboard/README.md`` \u00a76 already explains for every other
dashboard test file.
"""
from __future__ import annotations

import pytest

from web_dashboard.backend import db
from web_dashboard.backend.security import TokenError, issue_token, verify_token

# Deliberately NOT ``from web_dashboard.backend.allocation_service import
# ACTION_ALLOCATION`` -- allocation_service.py pulls in execution.storage/
# strategy.allocation/core.* transitively, which this file does not need and which
# would make it fail to import in the same reduced environment ``db.py``/``security.py``
# alone are importable in. Must stay in sync with allocation_service.ACTION_ALLOCATION.
ACTION_ALLOCATION = "allocation_set"


@pytest.fixture
def conn(tmp_path):
    with db.connect(tmp_path / "alloc_security_test.db") as connection:
        yield connection


SECRET = b"test-secret-key-0123456789abcdef"


def _payload(**overrides) -> dict:
    base = {
        "instance_id": "inst_a",
        "is_new": True,
        "strategy_name": "target_weight_v1",
        "exchange": "mock",
        "symbols": ["mock:BTC/USDT:SPOT"],
        "params": {},
        "notional_allocation": "4000",
        "enabled": True,
    }
    base.update(overrides)
    return base


def test_allocation_token_happy_path_verify_and_single_use(conn):
    payload = _payload()
    issued = issue_token(SECRET, action=ACTION_ALLOCATION, payload=payload, ttl_seconds=120, nonce="req-1")

    nonce = verify_token(SECRET, issued.token, action=ACTION_ALLOCATION, payload=payload)
    db.consume_token_nonce(conn, nonce)

    # Replay: the exact same token, same payload, used again -- must be rejected by
    # nonce single-use enforcement, not by signature/payload mismatch.
    nonce2 = verify_token(SECRET, issued.token, action=ACTION_ALLOCATION, payload=payload)
    assert nonce2 == nonce
    with pytest.raises(db.TokenAlreadyConsumedError):
        db.consume_token_nonce(conn, nonce2)


def test_allocation_token_rejects_tampered_payload(conn):
    """Operator changes the allocation amount between preview and confirm --
    confirm must recompute the payload from the (new, tampered) values and the
    hash-mismatch must be caught, exactly like params_service's own test for this."""
    payload = _payload()
    issued = issue_token(SECRET, action=ACTION_ALLOCATION, payload=payload, ttl_seconds=120, nonce="req-2")

    tampered = _payload(notional_allocation="999999")
    with pytest.raises(TokenError):
        verify_token(SECRET, issued.token, action=ACTION_ALLOCATION, payload=tampered)


def test_allocation_token_rejects_wrong_action(conn):
    """A token issued for 'params' (or any other action) must never be accepted by
    the allocation confirm endpoint, even with an identical payload shape."""
    payload = _payload()
    issued = issue_token(SECRET, action="params", payload=payload, ttl_seconds=120, nonce="req-3")
    with pytest.raises(TokenError):
        verify_token(SECRET, issued.token, action=ACTION_ALLOCATION, payload=payload)


def test_allocation_token_rejects_expired(conn):
    payload = _payload()
    issued = issue_token(SECRET, action=ACTION_ALLOCATION, payload=payload, ttl_seconds=-1, nonce="req-4")
    with pytest.raises(TokenError):
        verify_token(SECRET, issued.token, action=ACTION_ALLOCATION, payload=payload)


def test_allocation_audit_log_three_step_sequence(conn):
    """Mirrors the preview->confirm 3-step audit trail every other write path in this
    dashboard uses: request / risk_check / execution, written as each step happens."""
    request_id = "req-alloc-audit-1"
    payload = _payload()

    db.append_audit_log(
        conn, request_id=request_id, actor="alice", action_type="allocation_preview", step="request",
        request_payload={"instance_id": "inst_a"},
    )
    db.append_audit_log(
        conn, request_id=request_id, actor="alice", action_type="allocation_preview", step="risk_check",
        request_payload=payload, risk_result={"passed": True, "reason": None},
    )
    db.append_audit_log(
        conn, request_id=request_id, actor="alice", action_type="allocation_confirm", step="execution",
        request_payload=payload, execution_result={"applied": True, "instance": payload},
    )

    rows = db.list_audit_log(conn, request_id=request_id)
    assert [r["step"] for r in rows] == ["request", "risk_check", "execution"]
    assert rows[1]["risk_result_json"]["passed"] is True
    assert rows[2]["execution_result_json"]["applied"] is True


def test_allocation_audit_log_records_rejection_without_losing_the_trail(conn):
    """A rejected allocation (over-cap, bad token, ...) must still leave a full,
    honest partial trail -- same invariant rebalance_service/params_service already
    guarantee (see their own module docstrings)."""
    request_id = "req-alloc-audit-2"
    db.append_audit_log(
        conn, request_id=request_id, actor="bob", action_type="allocation_confirm", step="risk_check",
        request_payload=_payload(notional_allocation="999999"),
        risk_result={"passed": False, "reason": "\u5206\u914d\u6821\u9a8c\uff1a\u603b\u5206\u914d\u5c06\u8d85\u8fc7\u8d26\u6237\u53ef\u7528\u8d44\u91d1\u4e0a\u9650"},
    )
    rows = db.list_audit_log(conn, request_id=request_id)
    assert rows[0]["risk_result_json"]["passed"] is False
    assert "\u4e0a\u9650" in rows[0]["risk_result_json"]["reason"]
