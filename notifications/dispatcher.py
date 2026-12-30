"""`NotificationDispatcher`: fans one `notify()` call out to every configured channel,
without ever blocking or raising into the caller.

Two independent safety properties, both deliberate:

1. **Never raises.** Every `channel.send()` call is wrapped in its own
   `try/except Exception` -- one channel misbehaving (raising instead of
   returning ``False``) never stops the others, and `notify()` itself never
   raises back into trading/risk code.
2. **Never blocks the caller on network I/O.** By default (`synchronous=False`,
   the production default) the actual dispatch to every channel runs on a
   short-lived daemon background thread -- `notify()` returns immediately
   after handing the event to that thread, regardless of how slow or how
   stuck a webhook/Telegram call turns out to be. This matters because the
   call sites that fire alerts (`execution/kill_switch.py`,
   `execution/reconciliation.py`, `execution/order_executor.py`) run inside
   the same process as order submission/reconciliation -- a hanging HTTP
   call to a misconfigured webhook URL must never stall a kill-switch flip
   or an `execute()` call.

Tests set `synchronous=True` to get deterministic, same-thread delivery so
they can assert on a fake channel's calls without a race against a
background thread (see `notifications/README.md` "Testing").
"""
from __future__ import annotations

import logging
import threading
from dataclasses import dataclass, field

from notifications.base import EventType, NotificationChannel, NotificationEvent, Severity

logger = logging.getLogger(__name__)


@dataclass
class NotificationDispatcher:
    channels: list[NotificationChannel] = field(default_factory=list)
    enabled: bool = False
    synchronous: bool = False
    """Test-only hook (see module docstring). Production code should never set this
    True -- leave the default so every real `notify()` call is dispatched off-thread."""

    def notify(
        self,
        *,
        event_type: EventType | str,
        title: str,
        message: str,
        severity: Severity | str = Severity.WARNING,
        context: dict | None = None,
    ) -> NotificationEvent | None:
        """Build and dispatch one `NotificationEvent`.

        Returns the constructed event (useful for tests/logging), or ``None`` if
        nothing was dispatched because notifications are disabled or no channel is
        configured -- both of those are normal, silent no-ops, not errors (the global
        "off by default" switch exists precisely so an unconfigured deployment does
        not have to care that this function exists at all).
        """
        if not self.enabled:
            logger.debug("notifications disabled (NOTIFICATIONS_ENABLED=false); dropping event_type=%s", event_type)
            return None
        if not self.channels:
            logger.debug("notifications enabled but no channel is configured; dropping event_type=%s", event_type)
            return None

        severity_enum = severity if isinstance(severity, Severity) else Severity(severity)
        event = NotificationEvent(
            event_type=event_type,
            title=title,
            message=message,
            severity=severity_enum,
            context=dict(context or {}),
        )

        if self.synchronous:
            self._dispatch(event)
        else:
            threading.Thread(target=self._dispatch, args=(event,), name="notification-dispatch", daemon=True).start()
        return event

    def _dispatch(self, event: NotificationEvent) -> None:
        """Runs on the background thread (or inline, if `synchronous=True`). Iterates
        every channel; one channel's exception/failure never stops the rest.
        """
        for channel in self.channels:
            channel_name = getattr(channel, "name", channel.__class__.__name__)
            try:
                ok = channel.send(event)
                if not ok:
                    logger.warning(
                        "notification channel %r reported failure for event_type=%s (title=%r)",
                        channel_name,
                        event.event_type_value,
                        event.title,
                    )
            except Exception:  # noqa: BLE001 - a channel bug must never take down the dispatcher
                logger.exception(
                    "notification channel %r raised while sending event_type=%s; continuing with remaining channels",
                    channel_name,
                    event.event_type_value,
                )
