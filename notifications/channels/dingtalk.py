"""DingTalk (钉钉) custom group bot channel.

POSTs ``{"msgtype": "text", "text": {"content": ...}}`` (or, with
``use_markdown=True``, ``{"msgtype": "markdown", "markdown": {"title", "text"}}``)
to ``https://oapi.dingtalk.com/robot/send?access_token=<token>``. If the bot uses
"加签", ``&timestamp=<ms>&sign=<sign>`` is appended to the URL where
``sign = quote_plus(base64(hmac_sha256(key=secret, msg=f"{timestamp}\\n{secret}")))``.

Success means HTTP 2xx AND response JSON ``errcode == 0``; anything else is a
delivery failure (``send()`` returns ``False``, never raises). The URL (access
token + sign) and secret are never logged. Same structure as ``telegram.py``.
No real call to DingTalk has been made from the development sandbox.
"""
from __future__ import annotations

import logging
import time
import urllib.parse
from dataclasses import dataclass, field
from typing import Any, Callable

from notifications.base import NotificationChannel, NotificationEvent
from notifications.channels._signing import hmac_sha256_b64, redact_webhook_url

logger = logging.getLogger(__name__)


def dingtalk_sign(timestamp: str, secret: str) -> str:
    string_to_sign = f"{timestamp}\n{secret}"
    return urllib.parse.quote_plus(hmac_sha256_b64(secret.encode("utf-8"), string_to_sign.encode("utf-8")))


@dataclass
class DingTalkChannel(NotificationChannel):
    webhook_url: str
    secret: str | None = field(default=None, repr=False)
    timeout_seconds: float = 5.0
    use_markdown: bool = False
    name: str = "dingtalk"
    clock: Callable[[], float] = field(default=time.time, repr=False)

    def __repr__(self) -> str:
        return f"DingTalkChannel(webhook_url={redact_webhook_url(self.webhook_url)!r}, signed={bool(self.secret)})"

    def build_url(self) -> str:
        if not self.secret:
            return self.webhook_url
        timestamp = str(int(self.clock() * 1000))
        sep = "&" if "?" in self.webhook_url else "?"
        return f"{self.webhook_url}{sep}timestamp={timestamp}&sign={dingtalk_sign(timestamp, self.secret)}"

    def build_payload(self, event: NotificationEvent) -> dict[str, Any]:
        header = f"[{event.severity_value.upper()}] {event.title}"
        if self.use_markdown:
            return {"msgtype": "markdown", "markdown": {"title": header, "text": f"### {header}\n\n{event.message}"}}
        return {"msgtype": "text", "text": {"content": f"{header}\n\n{event.message}"}}

    @staticmethod
    def is_success(data: Any) -> bool:
        return isinstance(data, dict) and data.get("errcode") == 0

    def send(self, event: NotificationEvent) -> bool:
        try:
            ok = self._post(self.build_url(), self.build_payload(event))
            if not ok:
                logger.warning(
                    "dingtalk channel: bot rejected event_type=%s (title=%r) via %s",
                    event.event_type_value,
                    event.title,
                    redact_webhook_url(self.webhook_url),
                )
            return ok
        except Exception as exc:  # noqa: BLE001 - never log str(exc): it may embed the token-bearing URL
            logger.error(
                "dingtalk channel failed to deliver event_type=%s (title=%r) via %s: %s",
                event.event_type_value,
                event.title,
                redact_webhook_url(self.webhook_url),
                type(exc).__name__,
            )
            return False

    def _post(self, url: str, payload: dict[str, Any]) -> bool:
        import requests  # local import: see webhook.py

        response = requests.post(url, json=payload, timeout=self.timeout_seconds)
        response.raise_for_status()
        return self.is_success(response.json())
