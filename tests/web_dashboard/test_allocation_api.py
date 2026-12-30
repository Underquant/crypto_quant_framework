"""End-to-end API tests for strategy-instance capital allocation: preview->confirm
token flow, allocation-sum-exceeds-cap rejection, and audit-log correctness, driven
through FastAPI's TestClient against the real app and a temporary SQLite file.

STATUS -- please read before trusting this file (same disclosure convention as
``tests/web_dashboard/test_api_rebalance_and_params.py``, which this file mirrors):
written and reviewed line-by-line, and syntax-checked with ``ast.parse()``, but
**not executed** in this delivery's sandbox. That sandbox's code-execution tool
cannot resolve this project's own package layout (``import core``,
``import web_dashboard``, etc. all fail with ``ModuleNotFoundError``; ``sys.path`` is
also blocked outright here, one restriction beyond what
``test_api_rebalance_and_params.py`` reported for its own sandbox run) and blocks
``import pytest`` itself (``import code`` is disallowed) -- both confirmed directly
while building this delivery. What WAS actually executed for real in this sandbox,
as a substitute, is documented in ``tests/web_dashboard/test_allocation_token_and_audit.py``
(the token + audit-log mechanics, via the real ``security.py``/``db.py`` source) and
``tests/test_allocation_sum_validation.py`` (the allocation-sum arithmetic, via a
dependency-stripped verbatim copy of ``strategy/allocation.py``'s two functions).
Neither substitutes for running *this* file, which is the only one that exercises the
real HTTP layer (``routes.py`` -> ``allocation_service.py`` -> ``execution.storage``)
together. **Run this file for real**
(``pytest tests/web_dashboard/test_allocation_api.py -v``) before trusting any
"works end-to-end" claim about this feature.
"""
from __future__ import annotations

import json
import time
from decimal import Decimal

import pytest
from fastapi.testclient import TestClient

from web_dashboard.backend import config, db
from web_dashboard.backend.main import app


TEST_API_TOKEN = "test-dashboard-token"


@pytest.fixture
def client(tmp_path, monkeypatch):
    monkeypatch.setenv("DASHBOARD_API_TOKEN", TEST_API_TOKEN)
    monkeypatch.setattr(config, "SQLITE_PATH", tmp_path / "allocation_test.db")
    monkeypatch.setattr(config, "PREVIEW_TOKEN_TTL_SECONDS", 120)
    with db.connect(config.SQLITE_PATH) as conn:
        db.ensure_schema(conn)
    test_client = TestClient(app)
    test_client.headers.update({"Authorization": f"Bearer {TEST_API_TOKEN}"})
    return test_client


def _seed_snapshot(free_usdt: str, exchange: str = "mock") -> None:
    """The only source this feature has for "account available funds" -- see
    ``allocation_service.account_notional_cap``'s docstring. Without this, every
    preview/confirm in this file would see ``account_notional_cap=None`` and be
    rejected for that reason instead of the scenario under test."""
    with db.connect(config.SQLITE_PATH) as conn:
        conn.execute(
            "INSERT INTO account_snapshots(exchange, snapshot_at_ms, balances_json, positions_json) VALUES (?,?,?,?)",
            (
                exchange,
                int(time.time() * 1000),
                json.dumps([{"asset": "USDT", "free": free_usdt, "locked": "0", "updated_at_ms": 0}]),
                json.dumps([]),
            ),
        )
        conn.commit()


def test_allocations_list_empty_and_cap_unavailable_on_fresh_db(client):
    resp = client.get("/api/dashboard/allocations").json()
    assert resp["instances"] == []
    assert resp["account_notional_cap"] is None
    assert resp["account_notional_cap_source"] == "unavailable_no_account_snapshot"


def test_preview_and_confirm_new_instance_happy_path(client):
    _seed_snapshot("10000")
    preview = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester",
            "instance_id": "inst_a",
            "notional_allocation": "4000",
            "strategy_name": "target_weight_v1",
            "exchange": "mock",
            "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    assert preview["is_new"] is True
    assert preview["risk_result"]["passed"] is True
    assert preview["account_notional_cap"] == "10000"

    confirm = client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": preview["request_id"],
            "token": preview["token"],
            "actor": "tester",
            "instance_id": "inst_a",
            "notional_allocation": "4000",
            "strategy_name": "target_weight_v1",
            "exchange": "mock",
            "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    assert confirm["accepted"] is True
    assert confirm["instance"]["notional_allocation"] == "4000"

    listing = client.get("/api/dashboard/allocations").json()
    assert len(listing["instances"]) == 1
    assert listing["instances"][0]["pct_of_account_cap"] == "40.00"

    audit = client.get(f"/api/dashboard/audit_log?request_id={preview['request_id']}").json()["entries"]
    steps = [e["step"] for e in audit]
    assert "request" in steps and "risk_check" in steps and "execution" in steps


def test_new_instance_without_required_fields_is_rejected_with_400(client):
    _seed_snapshot("10000")
    resp = client.post(
        "/api/dashboard/allocations/preview",
        json={"actor": "tester", "instance_id": "inst_missing_fields", "notional_allocation": "1000"},
    )
    assert resp.status_code == 400


def test_allocation_sum_exceeding_cap_is_rejected(client):
    _seed_snapshot("10000")
    # inst_a takes 7000 of the 10000 cap.
    p1 = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_a", "notional_allocation": "7000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": p1["request_id"], "token": p1["token"], "actor": "tester",
            "instance_id": "inst_a", "notional_allocation": "7000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    )

    # inst_b now asks for 5000 more -> combined 12000 > 10000 cap -> must be rejected,
    # at BOTH preview (informational) and confirm (authoritative) time.
    p2 = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_b", "notional_allocation": "5000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:ETH/USDT:SPOT"],
        },
    ).json()
    assert p2["risk_result"]["passed"] is False
    assert "10000" in p2["risk_result"]["reason"]

    c2 = client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": p2["request_id"], "token": p2["token"], "actor": "tester",
            "instance_id": "inst_b", "notional_allocation": "5000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:ETH/USDT:SPOT"],
        },
    ).json()
    assert c2["accepted"] is False
    assert "10000" in c2["error"]

    # inst_b must NOT have been persisted -- a rejected confirm writes nothing.
    listing = client.get("/api/dashboard/allocations").json()
    assert [i["instance_id"] for i in listing["instances"]] == ["inst_a"]


def test_allocation_rejected_when_account_cap_is_unavailable(client):
    """No account_snapshots row at all for this exchange -- must be rejected, not
    silently treated as 'no cap configured, allow anything'. See
    allocation_service.account_notional_cap's docstring for why."""
    preview = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_no_snapshot", "notional_allocation": "100",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    assert preview["risk_result"]["passed"] is False
    assert "account_snapshots" in preview["risk_result"]["reason"] or "快照" in preview["risk_result"]["reason"]

    confirm = client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": preview["request_id"], "token": preview["token"], "actor": "tester",
            "instance_id": "inst_no_snapshot", "notional_allocation": "100",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    assert confirm["accepted"] is False


def test_adjusting_existing_instance_reuses_saved_fields(client):
    """Adjusting an existing instance's allocation should not require restating
    strategy_name/exchange/symbols -- they are reused from the saved row."""
    _seed_snapshot("10000")
    p1 = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_a", "notional_allocation": "2000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": p1["request_id"], "token": p1["token"], "actor": "tester",
            "instance_id": "inst_a", "notional_allocation": "2000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    )

    p2 = client.post(
        "/api/dashboard/allocations/preview",
        json={"actor": "tester", "instance_id": "inst_a", "notional_allocation": "3000"},
    ).json()
    assert p2["is_new"] is False
    assert p2["instance_preview"]["strategy_name"] == "target_weight_v1"
    assert p2["instance_preview"]["symbols"] == ["mock:BTC/USDT:SPOT"]

    c2 = client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": p2["request_id"], "token": p2["token"], "actor": "tester",
            "instance_id": "inst_a", "notional_allocation": "3000",
        },
    ).json()
    assert c2["accepted"] is True
    assert c2["instance"]["notional_allocation"] == "3000"


def test_confirm_rejects_tampered_allocation_amount(client):
    """Changing the allocation amount between preview and confirm must be rejected
    -- confirm binds to the exact payload preview issued a token for."""
    _seed_snapshot("10000")
    preview = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_a", "notional_allocation": "1000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    confirm = client.post(
        "/api/dashboard/allocations/confirm",
        json={
            "request_id": preview["request_id"], "token": preview["token"], "actor": "tester",
            "instance_id": "inst_a", "notional_allocation": "9999",  # tampered after preview
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    assert confirm["accepted"] is False


def test_confirm_token_is_single_use(client):
    _seed_snapshot("10000")
    preview = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_a", "notional_allocation": "1000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    body = {
        "request_id": preview["request_id"], "token": preview["token"], "actor": "tester",
        "instance_id": "inst_a", "notional_allocation": "1000",
        "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
    }
    first = client.post("/api/dashboard/allocations/confirm", json=body).json()
    assert first["accepted"] is True
    second = client.post("/api/dashboard/allocations/confirm", json=body).json()
    assert second["accepted"] is False


def test_reconcile_once_is_a_real_substitute_for_seeding_the_snapshot_by_hand(client, tmp_path):
    """``_seed_snapshot`` above writes a raw ``INSERT INTO account_snapshots`` to stand
    in for what ``execution.reconciliation.Reconciler.reconcile_once()`` now does for
    real on every pass (see execution/README.md "Reconciliation" and
    ``allocation_service.py``'s module docstring). This test drives the actual
    ``Reconciler.reconcile_once()`` against the SAME SQLite file the dashboard app is
    configured to use (``config.SQLITE_PATH``, patched by the ``client`` fixture) and
    then exercises the allocation preview endpoint exactly like the happy-path test
    above -- demonstrating the fix end-to-end rather than only at the raw-SQL level
    ``_seed_snapshot`` exercises.

    STATUS: this test (and the whole FastAPI layer it drives) was NOT executed in this
    delivery's sandbox -- same disclosure as every other test in this file (module
    docstring above). What WAS executed for real, as the substitute, is
    ``tests/test_execution_order_executor.py::TestReconciliation::test_reconcile_once_writes_account_snapshot_with_correct_field_mapping``
    (``Reconciler.reconcile_once()`` itself, via the stripped-copy methodology) and a
    hand-rolled equivalent of ``account_notional_cap``'s own query run directly against
    the row that stripped-copy run produced, confirming the two sides agree on the
    schema. Run this file for real before trusting the full HTTP-layer integration.
    """
    import asyncio

    from exchange_interface.mock_adapter.mock_state import MockExchangeState
    from exchange_interface.mock_adapter.mock_trading import MockTradingAdapter
    from execution.reconciliation import Reconciler

    state = MockExchangeState()
    state.set_balance("USDT", free=Decimal("8000"), locked=Decimal("0"))
    trading = MockTradingAdapter(state)
    reconciler = Reconciler(trading, exchange="mock", db_path=config.SQLITE_PATH)
    asyncio.run(reconciler.reconcile_once())

    preview = client.post(
        "/api/dashboard/allocations/preview",
        json={
            "actor": "tester", "instance_id": "inst_a", "notional_allocation": "4000",
            "strategy_name": "target_weight_v1", "exchange": "mock", "symbols": ["mock:BTC/USDT:SPOT"],
        },
    ).json()
    assert preview["account_notional_cap"] == "8000"
    assert preview["risk_result"]["passed"] is True
