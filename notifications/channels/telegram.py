"""Telegram Bot channel: sends a plain-text message to one chat via the Bot API's
`sendMessage` endpoint (`https://api.telegram.org/bot<token>/sendMessage`).

Configuration (bot token + chat id) is read from environment variables by
`notifications/config.py` -- never hardcoded here, never logged in full (see
`_redact_url` below: the bot token is part of the request URL, and must never
appear verbatim in a log line or exception message, which is exactly where a
naive `logger.exception(str(exc))` would leak it for a `requests` error that
embeds the request URL).

IMPORTANT -- testability: the actual HTTP call lives in `_post()`, separately
overridable so tests can replace it with a fake. No real call has been made
to Telegram's API from this delivery's development sandbox (no outbound
network access there) -- see `notifications/README.md` "Known limitations".
"""
from __future__ import annotations

import logging
import re
from dataclasses import dataclass
from typing import Any

from notifications.base import NotificationChannel, NotificationEvent

logger = logging.getLogger(__name__)

_TOKEN_IN_URL_RE = re.compile(r"(/bot)[^/]+(/)")


def _redact_url(url: str) -> str:
    """Replace the bot token segment of a Telegram Bot API URL with `***` so it is
    safe to put in a log line. ``https://api.telegram.org/bot123:ABC/sendMessage``
    becomes ``https://api.telegram.org/bot***/sendMessage``.
    """
    return _TOKEN_IN_URL_RE.sub(r"\1***\2", url)


@dataclass
class TelegramChannel(NotificationChannel):
    bot_token: str
    chat_id: str
    timeout_seconds: float = 5.0
    name: str = "telegram"

    @property
    def api_url(self) -> str:
        return f"https://api.telegram.org/bot{self.bot_token}/sendMessage"

    def build_payload(self, event: NotificationEvent) -> dict[str, Any]:
        """Pure, no I/O: exactly the JSON body `send()` would POST. The bot token is
        NOT part of this payload (it only ever appears in the request URL via
        `api_url`) -- `chat_id` here is the destination chat, not a secret on the
        level of an API key, but is still never logged in full by this channel
        (see `send()`'s exception handling below).
        """
        text = f"[{event.severity_value.upper()}] {event.title}\n\n{event.message}"
        return {
            "chat_id": self.chat_id,
            "text": text,
            "disable_web_page_preview": True,
        }

    def send(self, event: NotificationEvent) -> bool:
        payload = self.build_payload(event)
        try:
            return self._post(payload)
        except Exception as exc:  # noqa: BLE001 - any failure here must degrade to "not delivered", never raise
            # Deliberately do NOT log str(exc) or the exception's repr verbatim: a
            # requests.RequestException's string representation includes the request
            # URL, which embeds the bot token (see api_url). Log only the redacted URL
            # and the exception's type name, never its full message.
            logger.error(
                "telegram channel failed to deliver event_type=%s (title=%r) via %s: %s",
                event.event_type_value,
                event.title,
                _redact_url(self.api_url),
                type(exc).__name__,
            )
            return False

    def _post(self, payload: dict[str, Any]) -> bool:
        """Isolated purely so tests can monkeypatch this one method with a fake
        instead of this channel's real HTTP call -- see `tests/test_notifications.py`.
        `requests` is imported lazily (see `notifications/channels/webhook.py`'s
        identical rationale).
        """
        import requests  # local import: see docstring

        response = requests.post(self.api_url, json=payload, timeout=self.timeout_seconds)
        response.raise_for_status()
        data = response.json()
        return bool(data.get("ok", False))
