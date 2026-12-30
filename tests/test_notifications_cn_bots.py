"""Feishu / DingTalk custom-bot channels: signature, payload/URL shape, failure handling,
secret redaction, and env-driven registration. No network: `_post` / `requests.post`
are replaced with fakes."""
from __future__ import annotations

import base64
import hashlib
import hmac
import logging
import urllib.parse

import pytest

from notifications.base import EventType, NotificationEvent, Severity
from notifications.channels.dingtalk import DingTalkChannel, dingtalk_sign
from notifications.channels.feishu import FeishuChannel, feishu_sign
from notifications.config import NotificationSettings, build_dispatcher

FIXED_TS_S = 1700000000.123
SECRET = "SECtestsecret"
FEISHU_URL = "https://open.feishu.cn/open-apis/bot/v2/hook/feishu-token-xyz"
DING_URL = "https://oapi.dingtalk.com/robot/send?access_token=ding-token-xyz"


def _event() -> NotificationEvent:
    return NotificationEvent(
        event_type=EventType.RECONCILIATION_DISCREPANCY, title="T", message="M", severity=Severity.CRITICAL
    )


class _Resp:
    def __init__(self, data, status=200):
        self._data, self.status_code = data, status

    def raise_for_status(self):
        if self.status_code >= 400:
            raise RuntimeError(f"HTTP {self.status_code} for url {FEISHU_URL} {DING_URL}")

    def json(self):
        return self._data


class TestFeishu:
    def test_sign_matches_reference_algorithm(self):
        expected = base64.b64encode(
            hmac.new(f"1700000000\n{SECRET}".encode(), b"", hashlib.sha256).digest()
        ).decode()
        assert feishu_sign("1700000000", SECRET) == expected

    def test_payload_signed(self):
        ch = FeishuChannel(webhook_url=FEISHU_URL, secret=SECRET, clock=lambda: FIXED_TS_S)
        p = ch.build_payload(_event())
        assert p["msg_type"] == "text"
        assert p["content"]["text"] == "[CRITICAL] T\n\nM"
        assert p["timestamp"] == "1700000000"
        assert p["sign"] == feishu_sign("1700000000", SECRET)

    def test_payload_unsigned(self):
        p = FeishuChannel(webhook_url=FEISHU_URL).build_payload(_event())
        assert "sign" not in p and "timestamp" not in p

    @pytest.mark.parametrize(
        "data,ok",
        [({"code": 0, "msg": "success"}, True), ({"StatusCode": 0}, True),
         ({"code": 19021, "msg": "sign match fail"}, False), ({"StatusCode": 1}, False), ([], False)],
    )
    def test_response_codes(self, monkeypatch, data, ok):
        import requests

        calls = []
        monkeypatch.setattr(requests, "post", lambda url, **kw: calls.append((url, kw)) or _Resp(data))
        assert FeishuChannel(webhook_url=FEISHU_URL, timeout_seconds=3).send(_event()) is ok
        assert calls[0][0] == FEISHU_URL and calls[0][1]["timeout"] == 3

    def test_exception_is_failure_and_never_leaks(self, monkeypatch, caplog):
        import requests

        monkeypatch.setattr(requests, "post", lambda url, **kw: _Resp({}, status=500))
        ch = FeishuChannel(webhook_url=FEISHU_URL, secret=SECRET)
        with caplog.at_level(logging.DEBUG):
            assert ch.send(_event()) is False
        assert "feishu-token-xyz" not in caplog.text and SECRET not in caplog.text
        assert "feishu-token-xyz" not in repr(ch) and SECRET not in repr(ch)


class TestDingTalk:
    def test_sign_matches_reference_algorithm(self):
        ts = "1700000000123"
        raw = hmac.new(SECRET.encode(), f"{ts}\n{SECRET}".encode(), hashlib.sha256).digest()
        assert dingtalk_sign(ts, SECRET) == urllib.parse.quote_plus(base64.b64encode(raw))

    def test_signed_url(self):
        ch = DingTalkChannel(webhook_url=DING_URL, secret=SECRET, clock=lambda: FIXED_TS_S)
        assert ch.build_url() == f"{DING_URL}&timestamp=1700000000123&sign={dingtalk_sign('1700000000123', SECRET)}"
        assert DingTalkChannel(webhook_url=DING_URL).build_url() == DING_URL

    def test_payloads(self):
        assert DingTalkChannel(webhook_url=DING_URL).build_payload(_event()) == {
            "msgtype": "text", "text": {"content": "[CRITICAL] T\n\nM"}
        }
        md = DingTalkChannel(webhook_url=DING_URL, use_markdown=True).build_payload(_event())
        assert md["msgtype"] == "markdown" and md["markdown"]["title"] == "[CRITICAL] T"

    @pytest.mark.parametrize("data,ok", [({"errcode": 0, "errmsg": "ok"}, True), ({"errcode": 310000}, False), ({}, False)])
    def test_response_codes(self, monkeypatch, data, ok):
        import requests

        calls = []
        monkeypatch.setattr(requests, "post", lambda url, **kw: calls.append((url, kw)) or _Resp(data))
        ch = DingTalkChannel(webhook_url=DING_URL, secret=SECRET, clock=lambda: FIXED_TS_S)
        assert ch.send(_event()) is ok
        assert calls[0][0].startswith(DING_URL + "&timestamp=1700000000123&sign=")
        assert calls[0][1]["json"]["msgtype"] == "text"

    def test_exception_is_failure_and_never_leaks(self, monkeypatch, caplog):
        import requests

        def boom(url, **kw):
            raise ConnectionError(f"cannot reach {url}")

        monkeypatch.setattr(requests, "post", boom)
        ch = DingTalkChannel(webhook_url=DING_URL, secret=SECRET)
        with caplog.at_level(logging.DEBUG):
            assert ch.send(_event()) is False
        assert "ding-token-xyz" not in caplog.text and SECRET not in caplog.text


class TestConfigRegistration:
    def test_env_registers_channels(self, monkeypatch):
        for k, v in {"NOTIFICATIONS_ENABLED": "true", "FEISHU_WEBHOOK_URL": FEISHU_URL, "FEISHU_SECRET": SECRET,
                     "DINGTALK_WEBHOOK_URL": DING_URL}.items():
            monkeypatch.setenv(k, v)
        for k in ("NOTIFICATIONS_WEBHOOK_URL", "NOTIFICATIONS_TELEGRAM_BOT_TOKEN", "DINGTALK_SECRET"):
            monkeypatch.delenv(k, raising=False)
        settings = NotificationSettings.from_env()
        assert SECRET not in repr(settings) and "feishu-token-xyz" not in repr(settings)
        d = build_dispatcher(settings)
        names = [c.name for c in d.channels]
        assert names == ["feishu", "dingtalk"]
        assert d.channels[0].secret == SECRET and d.channels[1].secret is None
