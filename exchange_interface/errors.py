"""Unified, exchange-agnostic exception hierarchy.

Every concrete adapter MUST catch its exchange's native errors (HTTP
status codes, exchange-specific error codes/messages, websocket close
codes) at the adapter boundary and re-raise one of these types. Nothing
above the adapter boundary should ever see a raw exchange exception —
that is the whole point of the abstraction: strategy/risk/execution code
written against :class:`RateLimitError` etc. works unmodified against
Binance, Bybit, or Hyperliquid.

Guidance for mapping a new exchange's errors (see README "Error mapping"
section for the full table):

* HTTP 429 / exchange rate-limit codes -> :class:`RateLimitError`
  (set ``retry_after_seconds`` when the exchange provides it, e.g. via a
  ``Retry-After`` header).
* "insufficient balance/margin" business codes -> :class:`InsufficientBalanceError`
* "order not found/already processed" -> :class:`OrderNotFoundError`
* "unknown/invalid symbol" -> :class:`InvalidSymbolError`
* "invalid price/qty/notional" -> :class:`InvalidOrderParamsError`
* connection refused/timeout/DNS/websocket drop -> :class:`NetworkError`
* auth/signature failures -> :class:`AuthenticationError`
* anything else exchange-specific that does not map cleanly ->
  :class:`ExchangeError` (the catch-all base), with the native code/message
  preserved on ``raw_code``/``raw_message`` for debugging.
"""
from __future__ import annotations


class ExchangeError(Exception):
    """Base class for all unified exchange errors.

    Attributes:
        raw_code: The exchange's own error code, if any, preserved for
            debugging/logging. Never branch application logic on this —
            branch on the exception type instead.
        raw_message: The exchange's own error message/text, if any.
    """

    def __init__(
        self,
        message: str,
        *,
        raw_code: str | int | None = None,
        raw_message: str | None = None,
    ) -> None:
        super().__init__(message)
        self.raw_code = raw_code
        self.raw_message = raw_message


class NetworkError(ExchangeError):
    """Transport-level failure: connection refused, timeout, DNS, dropped socket, etc."""


class AuthenticationError(ExchangeError):
    """API key / signature / wallet-signature rejected by the exchange."""


class RateLimitError(ExchangeError):
    """Exchange rejected the request due to rate limiting (HTTP 429 or equivalent)."""

    def __init__(
        self,
        message: str,
        *,
        raw_code: str | int | None = None,
        raw_message: str | None = None,
        retry_after_seconds: float | None = None,
    ) -> None:
        super().__init__(message, raw_code=raw_code, raw_message=raw_message)
        self.retry_after_seconds = retry_after_seconds


class InsufficientBalanceError(ExchangeError):
    """Not enough free balance/margin to execute the requested action."""


class OrderNotFoundError(ExchangeError):
    """Referenced order id (client or exchange) does not exist or was already terminal."""


class InvalidSymbolError(ExchangeError):
    """Symbol is unknown, delisted, or not tradable on the requested market type."""


class InvalidOrderParamsError(ExchangeError):
    """Order parameters violate exchange trading rules (tick size, lot size, min notional, ...)."""


class ExchangeTimeoutError(NetworkError):
    """Request sent but no response within the expected time budget.

    Distinguished from a generic :class:`NetworkError` because callers
    often need to treat "sent but unknown outcome" specially (e.g. query
    order status before retrying to avoid duplicate submission).
    """
