"""Unit tests for web_dashboard/backend/security.py's preview/confirm token mechanism.

STATUS: this file was actually executed (as a standalone, dependency-free
check, not through pytest itself) in the sandbox that produced this
delivery, and passed. See web_dashboard/README.md "测试执行情况" for
exactly how, and why pytest itself could not be invoked as a subprocess in
that sandbox. Run it for real with `pytest tests/web_dashboard/test_security_tokens.py -v`
in any normal dev environment -- it has no project-internal imports beyond
`web_dashboard.backend.security`, which is pure standard library.
"""
from __future__ import annotations

import time

import pytest

from web_dashboard.backend.security import TokenError, issue_token, verify_token

SECRET = b"unit-test-secret"
PAYLOAD = {"orders": [{"symbol": "mock:BTC/USDT:SPOT", "side": "BUY", "quantity": "0.5"}]}


def test_happy_path_round_trip():
    issued = issue_token(SECRET, action="rebalance", payload=PAYLOAD, ttl_seconds=5)
    nonce = verify_token(SECRET, issued.token, action="rebalance", payload=PAYLOAD)
    assert nonce


def test_tampered_payload_rejected():
    issued = issue_token(SECRET, action="rebalance", payload=PAYLOAD, ttl_seconds=5)
    with pytest.raises(TokenError, match="与 preview 时不一致"):
        verify_token(SECRET, issued.token, action="rebalance", payload={"orders": []})


def test_wrong_action_rejected():
    issued = issue_token(SECRET, action="rebalance", payload=PAYLOAD, ttl_seconds=5)
    with pytest.raises(TokenError, match="操作类型"):
        verify_token(SECRET, issued.token, action="params", payload=PAYLOAD)


def test_wrong_secret_rejected():
    issued = issue_token(SECRET, action="rebalance", payload=PAYLOAD, ttl_seconds=5)
    with pytest.raises(TokenError, match="签名校验失败"):
        verify_token(b"different-secret", issued.token, action="rebalance", payload=PAYLOAD)


def test_expired_token_rejected():
    issued = issue_token(SECRET, action="rebalance", payload=PAYLOAD, ttl_seconds=1)
    with pytest.raises(TokenError, match="已过期"):
        verify_token(SECRET, issued.token, action="rebalance", payload=PAYLOAD, now=issued.expires_at + 1)


def test_not_yet_expired_is_accepted():
    issued = issue_token(SECRET, action="rebalance", payload=PAYLOAD, ttl_seconds=5)
    verify_token(SECRET, issued.token, action="rebalance", payload=PAYLOAD, now=issued.expires_at - 0.1)


def test_malformed_token_rejected():
    with pytest.raises(TokenError, match="格式不合法"):
        verify_token(SECRET, "not-a-real-token", action="rebalance", payload=PAYLOAD)


def test_payload_hash_is_order_independent_for_dict_keys():
    """{"a": 1, "b": 2} and {"b": 2, "a": 1} must verify as the same payload."""
    issued = issue_token(SECRET, action="rebalance", payload={"a": 1, "b": 2}, ttl_seconds=5)
    verify_token(SECRET, issued.token, action="rebalance", payload={"b": 2, "a": 1})
