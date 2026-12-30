"""The notification abstraction: `NotificationEvent`, `Severity`/`EventType`
enums, and the `NotificationChannel` interface every concrete channel
(`notifications/channels/webhook.py`, `notifications/channels/telegram.py`,
or any future one) implements.

Deliberately not tied to any specific destination (Telegram, a webhook,
email, Slack, ...): a channel is just "something with a `send(event) -> bool`
method". `NotificationDispatcher` (`notifications/dispatcher.py`) is the only
thing that knows there is more than one channel configured at once.
"""
from __future__ import annotations

import time
from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from enum import Enum
from typing import Any


class Severity(str, Enum):
    """How urgently a human should look at this. Channels may use this to decide
    formatting (e.g. an emoji prefix) but must never skip delivery based on it --
    filtering by severity, if ever wanted, belongs in the dispatcher/config layer,
    not hidden inside a channel.
    """

    INFO = "info"
    WARNING = "warning"
    CRITICAL = "critical"


class EventType(str, Enum):
    """The event types this delivery's integration points actually fire today.

    This is intentionally a small, closed set matching the trigger points wired in
    `execution/kill_switch.py` / `execution/reconciliation.py` /
    `execution/order_executor.py` / `web_dashboard/backend/risk_service.py` -- not an
    attempt to enumerate every event the project could ever want to alert on. A new
    caller is free to pass a plain string instead of one of these members (see
    `NotificationDispatcher.notify`'s type hint); the enum exists for the built-in
    call sites' own clarity and for consumers who want to pattern-match on a stable
    set of values, not to gate what can be sent.
    """

    KILL_SWITCH_TRIGGERED = "kill_switch_triggered"
    KILL_SWITCH_CLEARED = "kill_switch_cleared"
    RECONCILIATION_DISCREPANCY = "reconciliation_discrepancy"
    RECONCILIATION_FAILURE = "reconciliation_failure"
    ORDER_AMBIGUOUS = "order_ambiguous"
    GENERIC = "generic"


@dataclass(frozen=True, slots=True)
class NotificationEvent:
    """One alert, fully formed and ready for a channel to render/send.

    `context` is a small dict of structured extra fields (e.g. ``{"exchange": "mock",
    "discrepancy_count": 3}``) a channel MAY include in its payload for machine
    consumption (e.g. a webhook's JSON body) -- callers must never put secrets
    (API keys, tokens, full account identifiers) in here or in `message`/`title`;
    see each call site's own comment for why what it passes is safe.
    """

    event_type: EventType | str
    title: str
    message: str
    severity: Severity = Severity.WARNING
    at_ms: int = field(default_factory=lambda: int(time.time() * 1000))
    context: dict[str, Any] = field(default_factory=dict)

    @property
    def event_type_value(self) -> str:
        return self.event_type.value if isinstance(self.event_type, EventType) else str(self.event_type)

    @property
    def severity_value(self) -> str:
        return self.severity.value if isinstance(self.severity, Severity) else str(self.severity)


class NotificationChannel(ABC):
    """One pluggable alert destination.

    Implementations MUST NOT let an ordinary failure (network error, non-2xx HTTP
    response, malformed response body, timeout, ...) propagate out of `send()` --
    catch it, log it, and return ``False``. `NotificationDispatcher` also wraps every
    `send()` call in its own broad `try/except` as a second line of defense (so a
    channel that forgets this rule still cannot break the caller), but a well-behaved
    channel should not rely on that outer safety net alone.
    """

    name: str = "channel"

    @abstractmethod
    def send(self, event: NotificationEvent) -> bool:
        """Attempt delivery of ``event``. Return ``True`` on apparent success (e.g. the
        HTTP response had a 2xx status), ``False`` on any ordinary failure. Only a
        genuine programming error (a bug in this method itself, not a delivery
        failure) should be allowed to raise.
        """
        raise NotImplementedError
