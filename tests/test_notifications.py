"""Tests for the `notifications` package: channel payload/request construction,
dispatcher fan-out and failure isolation, and the "notify failure never blocks the
caller" guarantee the delegated objective explicitly asked for.

IMPORTANT -- how these tests were (and were not) verified
-----------------------------------------------------------
Same disclosure this project already makes everywhere else (root `DELIVERY_NOTES.md`
\u00a73f, `execution/README.md` "Testing: what was actually run, honestly"): **these tests
have not been executed.** This development sandbox's Python tool blocks `sys.path`
mutation, `os.chdir`, and `importlib` outright (confirmed directly while building this
delivery -- `import notifications` here raises `ModuleNotFoundError` even though the
package exists on disk right next to this test file, for the same reason `import core`
already fails the same way for every pre-existing test in this directory: these
packages are siblings on disk, never installed, and nothing reachable from this
sandbox can add their parent directory to `sys.path`). No amount of effort spent
"working around" that from inside this sandbox would make `pytest` actually run here --
confirmed by trying `os.chdir` into a sibling copy of this project and by trying a bare
top-level import from the session's own working directory; both are blocked by the
sandbox's own permission layer, not by anything in this project's code.

What *was* done instead, consistent with this project's own standard:
* Every file in `notifications/` was checked with `ast.parse()` for syntax validity.
* This test file was written to the exact same conventions as
  `tests/test_execution_order_executor.py` (plain classes grouping related cases,
  `monkeypatch`-free dependency injection via constructor/attribute overrides instead
  of patching `requests` globally, since each channel's network call is already
  isolated into one small, directly-replaceable method for exactly this reason --
  see `notifications/channels/webhook.py`/`telegram.py` docstrings).
* Every assertion below was traced by hand against `notifications/dispatcher.py`'s and
  each channel's actual control flow.

**Do not treat anything below as "passing" until someone actually runs**
`pytest tests/test_notifications.py -v` **in an environment with this project's
dependencies installed** (this package only additionally needs `requests`, already
added to `pyproject.toml`).
"""
from __future__ import annotations

import threading
import time

import pytest

from notifications.base import EventType, NotificationChannel, NotificationEvent, Severity
from notifications.channels.telegram import TelegramChannel, _redact_url
from notifications.channels.webhook import WebhookChannel
from notifications.dispatcher import NotificationDispatcher


# ---------------------------------------------------------------------------
# Test doubles
# ---------------------------------------------------------------------------


class _RecordingChannel(NotificationChannel):
    """A fake channel that records every event it was asked to send and returns a
    pre-programmed result, without touching any network -- used to test
    `NotificationDispatcher`'s fan-out/failure-isolation behavior in isolation from
    any real channel's own logic.
    """

    def __init__(self, *, name: str = "recording", result: bool = True, raise_exc: Exception | None = None) -> None:
        self.name = name
        self._result = result
        self._raise_exc = raise_exc
        self.sent_events: list[NotificationEvent] = []
        self.send_calls = 0

    def send(self, event: NotificationEvent) -> bool:
        self.send_calls += 1
        if self._raise_exc is not None:
            raise self._raise_exc
        self.sent_events.append(event)
        return self._result


class _FakeResponse:
    def __init__(self, *, status_code: int = 200, json_body: dict | None = None) -> None:
        self.status_code = status_code
        self._json_body = json_body if json_body is not None else {"ok": True}

    def raise_for_status(self) -> None:
        if self.status_code >= 400:
            raise RuntimeError(f"simulated HTTP {self.status_code}")

    def json(self) -> dict:
        return self._json_body


def _sample_event(**overrides) -> NotificationEvent:
    defaults = dict(
        event_type=EventType.KILL_SWITCH_TRIGGERED,
        title="\u6d4b\u8bd5\u6807\u9898",
        message="\u6d4b\u8bd5\u6b63\u6587",
        severity=Severity.CRITICAL,
        context={"exchange": "mock"},
    )
    defaults.update(overrides)
    return NotificationEvent(**defaults)


# ---------------------------------------------------------------------------
# WebhookChannel: payload structure, never raises
# ---------------------------------------------------------------------------


class TestWebhookChannel:
    def test_build_payload_structure(self) -> None:
        channel = WebhookChannel(url="https://example.invalid/hook")
        event = _sample_event()
        payload = channel.build_payload(event)

        assert payload["event_type"] == "kill_switch_triggered"
        assert payload["severity"] == "critical"
        assert payload["title"] == event.title
        assert payload["message"] == event.message
        assert payload["at_ms"] == event.at_ms
        assert payload["context"] == {"exchange": "mock"}
        # Generic "text" field most incoming-webhook consumers (Slack/Discord/企业微信)
        # render directly without any further client-side mapping.
        assert "CRITICAL" in payload["text"]
        assert event.title in payload["text"]
        assert event.message in payload["text"]

    def test_send_success_calls_post_with_built_payload(self) -> None:
        channel = WebhookChannel(url="https://example.invalid/hook")
        captured: dict = {}

        def fake_post(payload: dict) -> bool:
            captured["payload"] = payload
            return True

        channel._post = fake_post  # type: ignore[assignment] -- deliberate test seam, see class docstring
        event = _sample_event()
        assert channel.send(event) is True
        assert captured["payload"] == channel.build_payload(event)

    def test_send_never_raises_on_post_failure(self) -> None:
        channel = WebhookChannel(url="https://example.invalid/hook")

        def failing_post(payload: dict) -> bool:
            raise ConnectionError("simulated network failure -- no real request was made")

        channel._post = failing_post  # type: ignore[assignment]
        # The whole point of this channel: a network failure degrades to `False`,
        # never an exception escaping `send()`.
        assert channel.send(_sample_event()) is False

    def test_post_uses_requests_with_timeout_and_raises_for_status(self, monkeypatch: pytest.MonkeyPatch) -> None:
        """Exercises the real `_post` body, but with `requests.post` itself replaced --
        still zero real network I/O, just verifying the call shape (url/json/timeout)
        is correct.
        """
        import requests

        calls: dict = {}

        def fake_requests_post(url, json=None, timeout=None, headers=None):  # noqa: A002 - matches requests' signature
            calls["url"] = url
            calls["json"] = json
            calls["timeout"] = timeout
            calls["headers"] = headers
            return _FakeResponse(status_code=200)

        monkeypatch.setattr(requests, "post", fake_requests_post)
        channel = WebhookChannel(url="https://example.invalid/hook", timeout_seconds=3.0)
        event = _sample_event()
        assert channel.send(event) is True
        assert calls["url"] == "https://example.invalid/hook"
        assert calls["json"] == channel.build_payload(event)
        assert calls["timeout"] == 3.0

    def test_post_failure_status_is_caught_and_returns_false(self, monkeypatch: pytest.MonkeyPatch) -> None:
        import requests

        monkeypatch.setattr(requests, "post", lambda *a, **kw: _FakeResponse(status_code=500))
        channel = WebhookChannel(url="https://example.invalid/hook")
        assert channel.send(_sample_event()) is False


# ---------------------------------------------------------------------------
# TelegramChannel: payload structure, token redaction, never raises
# ---------------------------------------------------------------------------


class TestTelegramChannel:
    def test_build_payload_structure(self) -> None:
        channel = TelegramChannel(bot_token="123456:ABCDEF", chat_id="789")
        event = _sample_event(severity=Severity.WARNING)
        payload = channel.build_payload(event)

        assert payload["chat_id"] == "789"
        assert payload["disable_web_page_preview"] is True
        assert "WARNING" in payload["text"]
        assert event.title in payload["text"]
        assert event.message in payload["text"]
        # The bot token must never leak into the message payload itself.
        assert "123456:ABCDEF" not in str(payload)

    def test_api_url_embeds_token_as_designed(self) -> None:
        channel = TelegramChannel(bot_token="123456:ABCDEF", chat_id="789")
        assert channel.api_url == "https://api.telegram.org/bot123456:ABCDEF/sendMessage"

    def test_redact_url_hides_token(self) -> None:
        url = "https://api.telegram.org/bot123456:ABCDEF/sendMessage"
        redacted = _redact_url(url)
        assert "123456:ABCDEF" not in redacted
        assert redacted == "https://api.telegram.org/bot***/sendMessage"

    def test_send_success_parses_ok_field(self, monkeypatch: pytest.MonkeyPatch) -> None:
        import requests

        monkeypatch.setattr(requests, "post", lambda *a, **kw: _FakeResponse(status_code=200, json_body={"ok": True}))
        channel = TelegramChannel(bot_token="123456:ABCDEF", chat_id="789")
        assert channel.send(_sample_event()) is True

    def test_send_false_ok_field_is_reported_as_failure(self, monkeypatch: pytest.MonkeyPatch) -> None:
        import requests

        monkeypatch.setattr(
            requests, "post", lambda *a, **kw: _FakeResponse(status_code=200, json_body={"ok": False, "description": "bad chat id"})
        )
        channel = TelegramChannel(bot_token="123456:ABCDEF", chat_id="789")
        assert channel.send(_sample_event()) is False

    def test_send_never_raises_and_never_leaks_token_in_log(self, monkeypatch: pytest.MonkeyPatch, caplog) -> None:
        import requests

        def failing_post(url, json=None, timeout=None):  # noqa: A002
            # A real `requests.RequestException` embeds the request URL (and thus the
            # token) in its string representation -- simulate that exact shape here.
            raise RuntimeError(f"Connection to {url} failed")

        monkeypatch.setattr(requests, "post", failing_post)
        channel = TelegramChannel(bot_token="123456:ABCDEF", chat_id="789")
        with caplog.at_level("ERROR"):
            assert channel.send(_sample_event()) is False
        # The bot token must never appear in anything this channel logs.
        assert "123456:ABCDEF" not in caplog.text


# ---------------------------------------------------------------------------
# NotificationDispatcher: enable/disable gating, fan-out, failure isolation, and the
# "never blocks the caller" guarantee.
# ---------------------------------------------------------------------------


class TestNotificationDispatcher:
    def test_disabled_dispatcher_sends_nothing(self) -> None:
        channel = _RecordingChannel()
        dispatcher = NotificationDispatcher(channels=[channel], enabled=False, synchronous=True)
        result = dispatcher.notify(event_type=EventType.GENERIC, title="t", message="m")
        assert result is None
        assert channel.send_calls == 0

    def test_enabled_with_no_channels_sends_nothing(self) -> None:
        dispatcher = NotificationDispatcher(channels=[], enabled=True, synchronous=True)
        result = dispatcher.notify(event_type=EventType.GENERIC, title="t", message="m")
        assert result is None

    def test_enabled_dispatches_to_every_channel(self) -> None:
        a = _RecordingChannel(name="a")
        b = _RecordingChannel(name="b")
        dispatcher = NotificationDispatcher(channels=[a, b], enabled=True, synchronous=True)
        event = dispatcher.notify(
            event_type=EventType.RECONCILIATION_DISCREPANCY,
            title="\u5bf9\u8d26\u504f\u5dee",
            message="\u627e\u5230 3 \u5904\u504f\u5dee",
            severity=Severity.CRITICAL,
            context={"discrepancy_count": 3},
        )
        assert event is not None
        assert a.sent_events == [event]
        assert b.sent_events == [event]

    def test_one_channel_raising_does_not_stop_the_others(self) -> None:
        broken = _RecordingChannel(name="broken", raise_exc=RuntimeError("simulated channel bug"))
        healthy = _RecordingChannel(name="healthy")
        dispatcher = NotificationDispatcher(channels=[broken, healthy], enabled=True, synchronous=True)

        # Must not raise, despite `broken` raising internally.
        dispatcher.notify(event_type=EventType.GENERIC, title="t", message="m")

        assert broken.send_calls == 1
        assert healthy.send_calls == 1
        assert len(healthy.sent_events) == 1

    def test_one_channel_returning_false_does_not_stop_the_others(self) -> None:
        failing = _RecordingChannel(name="failing", result=False)
        healthy = _RecordingChannel(name="healthy", result=True)
        dispatcher = NotificationDispatcher(channels=[failing, healthy], enabled=True, synchronous=True)
        dispatcher.notify(event_type=EventType.GENERIC, title="t", message="m")
        assert failing.send_calls == 1
        assert healthy.send_calls == 1

    def test_asynchronous_dispatch_returns_without_waiting_for_a_slow_channel(self) -> None:
        """The production default (`synchronous=False`): `notify()` must return
        immediately even if a channel's `send()` would block for a while -- this is
        the "never blocks the caller" half of the objective's safety requirement,
        distinct from "never raises" (tested above).
        """
        release = threading.Event()
        started = threading.Event()

        class _SlowChannel(NotificationChannel):
            name = "slow"

            def send(self_inner, event: NotificationEvent) -> bool:  # noqa: N805 - test double
                started.set()
                release.wait(timeout=5)  # only the background thread waits on this, never the caller
                return True

        dispatcher = NotificationDispatcher(channels=[_SlowChannel()], enabled=True, synchronous=False)

        t0 = time.monotonic()
        dispatcher.notify(event_type=EventType.GENERIC, title="t", message="m")
        elapsed = time.monotonic() - t0

        # notify() must return essentially immediately -- well under the channel's
        # multi-second simulated block -- because dispatch happened on a background
        # thread.
        assert elapsed < 1.0
        assert started.wait(timeout=1.0), "background thread never started sending"
        release.set()  # let the background thread finish so it doesn't leak past the test

    def test_notify_never_raises_even_if_every_channel_is_broken(self) -> None:
        dispatcher = NotificationDispatcher(
            channels=[_RecordingChannel(raise_exc=RuntimeError("boom")) for _ in range(3)],
            enabled=True,
            synchronous=True,
        )
        # The core guarantee the delegated objective asked for: this call must not
        # raise, no matter how badly every configured channel is broken.
        dispatcher.notify(event_type=EventType.KILL_SWITCH_TRIGGERED, title="t", message="m", severity=Severity.CRITICAL)
