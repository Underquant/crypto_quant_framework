"""Generic webhook channel: POSTs one JSON body to a user-configured URL.

Works as-is with any webhook consumer that accepts a JSON POST and either
renders a `text` field directly (Slack- and Discord-style "incoming webhook"
URLs both do) or can be adapted in front of this with a thin receiving proxy
for anything pickier (Slack Block Kit, Discord embeds, 企业微信 group-bot
markdown, ...). This channel deliberately emits one simple, generic shape
rather than hand-coding a format for one specific destination -- see
`notifications/README.md` for Slack/Discord/企业微信-specific notes.

IMPORTANT -- testability: the actual HTTP call lives in `_post()`, a tiny,
separately-overridable method, specifically so tests can monkeypatch/replace
it with a fake instead of making a real network call. No real HTTP request
has been sent to any webhook endpoint from this delivery's development
sandbox (no outbound network access there) -- see
`notifications/README.md` "Known limitations" before trusting this beyond
what the mocked tests in `tests/test_notifications.py` actually exercise.
"""
from __future__ import annotations

import logging
from dataclasses import dataclass, field
from typing import Any

from notifications.base import NotificationChannel, NotificationEvent

logger = logging.getLogger(__name__)


@dataclass
class WebhookChannel(NotificationChannel):
    url: str
    timeout_seconds: float = 5.0
    extra_headers: dict[str, str] = field(default_factory=dict)
    name: str = "webhook"

    def build_payload(self, event: NotificationEvent) -> dict[str, Any]:
        """Pure, no I/O: exactly the JSON body `send()` would POST. Split out from
        `send()`/`_post()` so a test can assert on the request body's structure
        without making, or even attempting, any network call.
        """
        text = f"[{event.severity_value.upper()}] {event.title}\n{event.message}"
        return {
            "event_type": event.event_type_value,
            "severity": event.severity_value,
            "title": event.title,
            "message": event.message,
            "at_ms": event.at_ms,
            # Most Slack-/Discord-/企业微信-style incoming webhooks render a top-level
            # "text" field directly with no further mapping needed; richer consumers
            # can still read the structured fields above instead.
            "text": text,
            "context": dict(event.context),
        }

    def send(self, event: NotificationEvent) -> bool:
        payload = self.build_payload(event)
        try:
            return self._post(payload)
        except Exception:  # noqa: BLE001 - any failure here must degrade to "not delivered", never raise
            logger.exception(
                "webhook channel failed to deliver event_type=%s (title=%r) to the configured URL",
                event.event_type_value,
                event.title,
            )
            return False

    def _post(self, payload: dict[str, Any]) -> bool:
        """Isolated purely so tests can monkeypatch this one method with a fake
        instead of this channel's real HTTP call -- see `tests/test_notifications.py`.
        `requests` is imported lazily here (not at module level) so importing this
        module, or the rest of the `notifications` package, never requires an HTTP
        library to be installed in an environment that has stripped it out and only
        uses the Telegram channel (or no channel at all).
        """
        import requests  # local import: see docstring

        response = requests.post(
            self.url,
            json=payload,
            timeout=self.timeout_seconds,
            headers=self.extra_headers or None,
        )
        response.raise_for_status()
        return True
