"""Feishu (飞书 / Lark) custom group bot channel.

POSTs ``{"msg_type": "text", "content": {"text": ...}}`` to the bot's webhook URL
(``https://open.feishu.cn/open-apis/bot/v2/hook/<token>``). If the bot has
"签名校验" enabled, ``timestamp`` (seconds) and ``sign`` are added to the body:
``sign = base64(hmac_sha256(key=f"{timestamp}\\n{secret}", msg=b""))``.

Success means HTTP 2xx AND response JSON ``code == 0`` (older API versions
return ``StatusCode == 0`` instead). Anything else is a delivery failure
(``send()`` returns ``False``, never raises). The webhook URL (which embeds the
bot token) and the secret are never logged -- see ``_signing.redact_webhook_url``.
Same structure as ``telegram.py``: ``build_payload()`` is pure, the HTTP call is
isolated in ``_post()`` for tests. No real call to Feishu has been made from the
development sandbox (no outbound network).
"""
from __future__ import annotations

import logging
import time
from dataclasses import dataclass, field
from typing import Any, Callable

from notifications.base import NotificationChannel, NotificationEvent
from notifications.channels._signing import hmac_sha256_b64, redact_webhook_url

logger = logging.getLogger(__name__)


def feishu_sign(timestamp: str, secret: str) -> str:
    string_to_sign = f"{timestamp}\n{secret}"
    return hmac_sha256_b64(string_to_sign.encode("utf-8"), b"")


@dataclass
class FeishuChannel(NotificationChannel):
    webhook_url: str
    secret: str | None = field(default=None, repr=False)
    timeout_seconds: float = 5.0
    name: str = "feishu"
    clock: Callable[[], float] = field(default=time.time, repr=False)

    def __repr__(self) -> str:  # never expose the token-bearing URL
        return f"FeishuChannel(webhook_url={redact_webhook_url(self.webhook_url)!r}, signed={bool(self.secret)})"

    def build_payload(self, event: NotificationEvent) -> dict[str, Any]:
        text = f"[{event.severity_value.upper()}] {event.title}\n\n{event.message}"
        payload: dict[str, Any] = {"msg_type": "text", "content": {"text": text}}
        if self.secret:
            timestamp = str(int(self.clock()))
            payload["timestamp"] = timestamp
            payload["sign"] = feishu_sign(timestamp, self.secret)
        return payload

    @staticmethod
    def is_success(data: Any) -> bool:
        if not isinstance(data, dict):
            return False
        if "code" in data:
            return data.get("code") == 0
        return data.get("StatusCode") == 0

    def send(self, event: NotificationEvent) -> bool:
        try:
            payload = self.build_payload(event)
            ok = self._post(payload)
            if not ok:
                logger.warning(
                    "feishu channel: bot rejected event_type=%s (title=%r) via %s",
                    event.event_type_value,
                    event.title,
                    redact_webhook_url(self.webhook_url),
                )
            return ok
        except Exception as exc:  # noqa: BLE001 - degrade to "not delivered"; never log str(exc) (may embed URL)
            logger.error(
                "feishu channel failed to deliver event_type=%s (title=%r) via %s: %s",
                event.event_type_value,
                event.title,
                redact_webhook_url(self.webhook_url),
                type(exc).__name__,
            )
            return False

    def _post(self, payload: dict[str, Any]) -> bool:
        import requests  # local import: see webhook.py

        response = requests.post(self.webhook_url, json=payload, timeout=self.timeout_seconds)
        response.raise_for_status()
        return self.is_success(response.json())
