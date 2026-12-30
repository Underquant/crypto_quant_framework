"""Hyperliquid error-response mapping to exchange_interface.errors.*.

Hyperliquid does not use a fixed exchange-wide numeric error-code registry
the way Binance/Bybit do. Its errors arrive as:

  * HTTP status codes (429 for rate limiting, 4xx/5xx generically), and
  * a free-text ``error`` string inside the JSON response body (for both
    ``/info`` and ``/exchange`` endpoints), and
  * for ``/exchange`` order actions specifically, a per-order ``status``
    of ``"error"`` with a message string inside ``response.data.statuses[i]``
    (Hyperliquid can partially succeed a batch of orders).

Because there is no stable code enum to switch on, this module classifies
errors by **substring matching on the lowercased message text**. This is a
deliberate, documented trade-off:

LIMITATIONS of this approach (read before trusting it blindly):
  * Hyperliquid can change its error wording at any time without a version
    bump; a wording change silently downgrades a specific error into the
    generic ``ExchangeError`` catch-all instead of raising, say,
    ``InsufficientBalanceError``. Treat the classification table below as a
    best-effort heuristic, not a contract.
  * Substring matching can produce false positives if an unrelated message
    happens to contain a matched keyword (e.g. a symbol literally named
    "LIMIT" inside another sentence). The patterns below are ordered from
    most to least specific and checked in order to reduce this risk, but it
    is not eliminated.
  * This mapping was written from Hyperliquid's publicly documented error
    message conventions; it has NOT been validated against a live
    request/response pair in this environment (no network access during
    development -- see README "Known limitations").
  * When nothing matches, the adapter raises the generic ``ExchangeError``
    and preserves the original text on ``raw_message`` / status code on
    ``raw_code`` so callers can still see what happened and extend this
    table.
"""
from __future__ import annotations

from exchange_interface.errors import (
    AuthenticationError,
    ExchangeError,
    ExchangeTimeoutError,
    InsufficientBalanceError,
    InvalidOrderParamsError,
    InvalidSymbolError,
    NetworkError,
    OrderNotFoundError,
    RateLimitError,
)

# Ordered (specific -> generic) substring -> exception-class table.
# Checked against the lowercased error message text.
_MESSAGE_RULES: list[tuple[str, type[ExchangeError]]] = [
    ("insufficient margin", InsufficientBalanceError),
    ("insufficient balance", InsufficientBalanceError),
    ("insufficient funds", InsufficientBalanceError),
    ("not enough", InsufficientBalanceError),
    ("order was never placed", OrderNotFoundError),
    ("order has already been", OrderNotFoundError),
    ("could not find order", OrderNotFoundError),
    ("unknown order", OrderNotFoundError),
    ("order not found", OrderNotFoundError),
    ("does not exist", OrderNotFoundError),
    ("unknown asset", InvalidSymbolError),
    ("unknown coin", InvalidSymbolError),
    ("invalid coin", InvalidSymbolError),
    ("invalid asset", InvalidSymbolError),
    ("not a valid symbol", InvalidSymbolError),
    ("tick size", InvalidOrderParamsError),
    ("lot size", InvalidOrderParamsError),
    ("price must be", InvalidOrderParamsError),
    ("size must be", InvalidOrderParamsError),
    ("order size", InvalidOrderParamsError),
    ("min trade", InvalidOrderParamsError),
    ("invalid price", InvalidOrderParamsError),
    ("invalid size", InvalidOrderParamsError),
    ("must be a multiple of", InvalidOrderParamsError),
    ("signature", AuthenticationError),
    ("unauthorized", AuthenticationError),
    ("user or api wallet", AuthenticationError),
    ("does not have permission", AuthenticationError),
    ("invalid nonce", AuthenticationError),
    ("rate limit", RateLimitError),
    ("too many requests", RateLimitError),
]


def map_error_message(message: str, *, http_status: int | None = None) -> ExchangeError:
    """Classify a Hyperliquid error string (plus optional HTTP status) into a unified exception.

    Args:
        message: The raw ``error`` text from the response body (or any
            other diagnostic text available).
        http_status: The HTTP status code of the response, if available.
            Takes priority for 429/5xx/network-adjacent classification.

    Returns:
        An *instance* of the appropriate ``exchange_interface.errors``
        subclass (not raised -- callers raise it themselves so this
        function stays easy to unit test).
    """
    lowered = (message or "").lower()

    if http_status == 429:
        return RateLimitError(f"Hyperliquid rate limit: {message}", raw_code=429, raw_message=message)
    if http_status is not None and http_status >= 500:
        return ExchangeTimeoutError(
            f"Hyperliquid server error (HTTP {http_status}): {message}", raw_code=http_status, raw_message=message
        )

    for pattern, exc_cls in _MESSAGE_RULES:
        if pattern in lowered:
            if exc_cls is RateLimitError:
                return RateLimitError(message, raw_code=http_status, raw_message=message, retry_after_seconds=1.0)
            return exc_cls(message, raw_code=http_status, raw_message=message)

    return ExchangeError(f"Unclassified Hyperliquid error: {message}", raw_code=http_status, raw_message=message)


def map_transport_exception(exc: Exception) -> ExchangeError:
    """Map a transport-level exception (aiohttp/httpx/websockets) to NetworkError/ExchangeTimeoutError.

    Adapters must call this at every network boundary so no native
    transport exception (e.g. ``httpx.ConnectError``, ``httpx.TimeoutException``,
    ``websockets.exceptions.ConnectionClosed``) ever escapes past the adapter.
    """
    name = type(exc).__name__.lower()
    if "timeout" in name:
        return ExchangeTimeoutError(f"Hyperliquid request timed out: {exc}")
    return NetworkError(f"Hyperliquid network error ({type(exc).__name__}): {exc}")
