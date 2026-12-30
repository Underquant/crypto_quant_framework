"""Environment-driven configuration for the notification layer, plus the
process-wide default `NotificationDispatcher` singleton every integration
point (`execution/kill_switch.py`, `execution/reconciliation.py`,
`execution/order_executor.py`, `web_dashboard/backend/risk_service.py`) uses
via `get_dispatcher()`.

Everything here defaults to "disabled, no channels configured" -- see
`.env.example` and `notifications/README.md`. In particular
`NOTIFICATIONS_ENABLED` defaults to ``false`` precisely so a deployment that
has not deliberately configured a webhook/Telegram bot never fires a single
HTTP request to an unconfigured/invalid destination.
"""
from __future__ import annotations

import os
import threading
from dataclasses import dataclass, field

from notifications.dispatcher import NotificationDispatcher

_TRUTHY = {"1", "true", "yes", "on"}


def _env_bool(name: str, default: bool) -> bool:
    raw = os.environ.get(name)
    if raw is None:
        return default
    return raw.strip().lower() in _TRUTHY


def _env_float(name: str, default: float) -> float:
    raw = os.environ.get(name)
    if raw is None or raw.strip() == "":
        return default
    try:
        return float(raw)
    except ValueError:
        return default


@dataclass(frozen=True, slots=True)
class NotificationSettings:
    """A snapshot of every notification-related environment variable, parsed once.
    See `.env.example` for the authoritative list with comments.
    """

    enabled: bool
    webhook_url: str | None
    webhook_timeout_seconds: float
    telegram_bot_token: str | None
    telegram_chat_id: str | None
    telegram_timeout_seconds: float
    feishu_webhook_url: str | None = field(default=None, repr=False)
    feishu_secret: str | None = field(default=None, repr=False)
    feishu_timeout_seconds: float = 5.0
    dingtalk_webhook_url: str | None = field(default=None, repr=False)
    dingtalk_secret: str | None = field(default=None, repr=False)
    dingtalk_timeout_seconds: float = 5.0
    dingtalk_use_markdown: bool = False

    @classmethod
    def from_env(cls) -> "NotificationSettings":
        return cls(
            enabled=_env_bool("NOTIFICATIONS_ENABLED", False),
            webhook_url=os.environ.get("NOTIFICATIONS_WEBHOOK_URL") or None,
            webhook_timeout_seconds=_env_float("NOTIFICATIONS_WEBHOOK_TIMEOUT_SECONDS", 5.0),
            telegram_bot_token=os.environ.get("NOTIFICATIONS_TELEGRAM_BOT_TOKEN") or None,
            telegram_chat_id=os.environ.get("NOTIFICATIONS_TELEGRAM_CHAT_ID") or None,
            telegram_timeout_seconds=_env_float("NOTIFICATIONS_TELEGRAM_TIMEOUT_SECONDS", 5.0),
            feishu_webhook_url=os.environ.get("FEISHU_WEBHOOK_URL") or None,
            feishu_secret=os.environ.get("FEISHU_SECRET") or None,
            feishu_timeout_seconds=_env_float("FEISHU_TIMEOUT_SECONDS", 5.0),
            dingtalk_webhook_url=os.environ.get("DINGTALK_WEBHOOK_URL") or None,
            dingtalk_secret=os.environ.get("DINGTALK_SECRET") or None,
            dingtalk_timeout_seconds=_env_float("DINGTALK_TIMEOUT_SECONDS", 5.0),
            dingtalk_use_markdown=_env_bool("DINGTALK_USE_MARKDOWN", False),
        )


def build_dispatcher(settings: NotificationSettings | None = None) -> NotificationDispatcher:
    """Build a fresh `NotificationDispatcher` wired from `settings` (or freshly-read
    env vars if omitted): one channel per destination whose *required* config is
    present, nothing more. A channel whose required env vars are absent is simply
    never added -- this function never raises because of missing optional
    configuration.
    """
    # Local imports: avoids importing `requests`-dependent channel modules (and thus
    # requiring `requests` to be installed) merely to build a disabled, channel-less
    # dispatcher -- the common case for anyone who hasn't configured notifications.
    from notifications.channels.dingtalk import DingTalkChannel
    from notifications.channels.feishu import FeishuChannel
    from notifications.channels.telegram import TelegramChannel
    from notifications.channels.webhook import WebhookChannel

    settings = settings or NotificationSettings.from_env()
    channels: list = []
    if settings.webhook_url:
        channels.append(WebhookChannel(url=settings.webhook_url, timeout_seconds=settings.webhook_timeout_seconds))
    if settings.telegram_bot_token and settings.telegram_chat_id:
        channels.append(
            TelegramChannel(
                bot_token=settings.telegram_bot_token,
                chat_id=settings.telegram_chat_id,
                timeout_seconds=settings.telegram_timeout_seconds,
            )
        )
    if settings.feishu_webhook_url:
        channels.append(
            FeishuChannel(
                webhook_url=settings.feishu_webhook_url,
                secret=settings.feishu_secret,
                timeout_seconds=settings.feishu_timeout_seconds,
            )
        )
    if settings.dingtalk_webhook_url:
        channels.append(
            DingTalkChannel(
                webhook_url=settings.dingtalk_webhook_url,
                secret=settings.dingtalk_secret,
                timeout_seconds=settings.dingtalk_timeout_seconds,
                use_markdown=settings.dingtalk_use_markdown,
            )
        )
    return NotificationDispatcher(channels=channels, enabled=settings.enabled)


# ---------------------------------------------------------------------------
# Process-wide default dispatcher singleton.
#
# Why a singleton: every call site (kill_switch.py, reconciliation.py,
# order_executor.py, risk_service.py) wants to fire an alert without being handed a
# dispatcher instance explicitly threaded through several layers of unrelated
# function signatures -- none of those modules' existing callers construct or pass
# around a "notification context" object today, and adding one everywhere only for
# this feature would be a much larger, riskier change than this delivery's objective
# asked for. `set_dispatcher`/`reset_dispatcher` exist specifically so tests (and any
# future explicit wiring, e.g. a long-running process that wants to rebuild the
# dispatcher after changing env vars at runtime) are not stuck with whatever was built
# on first use.
# ---------------------------------------------------------------------------

_dispatcher: NotificationDispatcher | None = None
_dispatcher_lock = threading.Lock()


def get_dispatcher() -> NotificationDispatcher:
    """Return the process-wide default dispatcher, building it from the current
    environment on first use (double-checked locking so concurrent first callers
    don't race to build two).
    """
    global _dispatcher
    if _dispatcher is None:
        with _dispatcher_lock:
            if _dispatcher is None:
                _dispatcher = build_dispatcher()
    return _dispatcher


def set_dispatcher(dispatcher: NotificationDispatcher) -> None:
    """Override the process-wide default dispatcher. Intended for tests (install a
    `synchronous=True` dispatcher backed by fake channels) and for a long-running
    process that wants to rebuild it after changing configuration at runtime.
    """
    global _dispatcher
    with _dispatcher_lock:
        _dispatcher = dispatcher


def reset_dispatcher() -> None:
    """Drop the cached dispatcher so the next `get_dispatcher()` call rebuilds it
    from the current environment. Mainly a test teardown helper.
    """
    global _dispatcher
    with _dispatcher_lock:
        _dispatcher = None
