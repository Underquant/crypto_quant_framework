"""Lightweight, pluggable alert-notification layer for crypto_quant_framework.

See `notifications/README.md` for the full picture (configuration, supported
event types, known limitations). In one paragraph: this package lets the risk
layer (`execution/kill_switch.py`, `execution/reconciliation.py`,
`execution/order_executor.py`) push an alert to a human through a Webhook
and/or a Telegram bot whenever something important happens (kill switch
flips, a reconciliation discrepancy is found, an order is left in an
ambiguous state). It is disabled by default (`NOTIFICATIONS_ENABLED=false`)
and, even when enabled, a failure in a notification channel is always caught
and logged -- it can never raise into, block, or otherwise affect the
trading/risk code that triggered it. No real network call to Telegram's API
or to any webhook endpoint has been made from this delivery's sandbox (no
outbound network access here) -- see the README's "Known limitations"
section before trusting this beyond what mocked tests actually exercised.

Public entry points most callers need:

    from notifications.config import get_dispatcher
    from notifications.base import EventType, Severity

    get_dispatcher().notify(
        event_type=EventType.KILL_SWITCH_TRIGGERED,
        title="...",
        message="...",
        severity=Severity.CRITICAL,
    )

`get_dispatcher()` lazily builds a process-wide singleton from environment
variables the first time it's called (see `notifications/config.py`), so
callers never need to wire channels up themselves.
"""
from __future__ import annotations
