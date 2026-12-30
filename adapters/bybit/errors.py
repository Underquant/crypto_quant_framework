"""Bybit V5 retCode -> unified exception mapping.

Bybit returns HTTP 200 for almost every business-logic failure (the
failure is signaled by ``retCode``/``retMsg`` in the JSON body, not the
HTTP status), so this adapter never trusts HTTP status alone for
anything except transport-level failures (connection refused, DNS,
timeouts) and the literal HTTP 429.

RISK FLAG FOR HUMAN REVIEW: this table is a best-effort mapping of the
retCodes referenced in Bybit's V5 docs as of the time this adapter was
written. Bybit adds/renumbers codes between API versions and this
sandbox has no live network access to Bybit to verify every entry against
the current production error-code reference (see adapters/bybit/README.md
"known limitations"). Treat any code NOT in this table as
:class:`ExchangeError` (the catch-all) rather than guessing, and review
this table against the live Bybit V5 error-code reference
(https://bybit-exchange.github.io/docs/v5/error) before relying on it
for anything beyond testnet dry-runs.
"""
from __future__ import annotations

from exchange_interface.errors import (
    AuthenticationError,
    ExchangeError,
    InsufficientBalanceError,
    InvalidOrderParamsError,
    InvalidSymbolError,
    NetworkError,
    OrderNotFoundError,
    RateLimitError,
)

RET_CODE_SUCCESS = 0

# retCode -> unified exception class.
RET_CODE_MAP: dict[int, type[ExchangeError]] = {
    # --- Generic / auth ------------------------------------------------------
    10001: InvalidOrderParamsError,    # Parameter error
    10002: AuthenticationError,        # Invalid request, timestamp/recv_window out of range
    10003: AuthenticationError,        # Invalid API key
    10004: AuthenticationError,        # Error sign (signature mismatch)
    10005: AuthenticationError,        # Permission denied for this API key
    10006: RateLimitError,             # Too many visits (rate limited)
    10010: AuthenticationError,        # Unmatched IP; check API key IP allowlist
    10016: ExchangeError,              # Service error / internal exchange error
    10017: ExchangeError,              # Request path not found
    10018: RateLimitError,             # Exceeded IP rate limit
    10029: RateLimitError,             # Request duplicated / frequency limited
    # --- Orders ----------------------------------------------------------------
    110001: OrderNotFoundError,        # Order does not exist
    110003: InvalidOrderParamsError,   # Order price is out of permissible range
    110004: InsufficientBalanceError,  # Insufficient wallet balance
    110005: ExchangeError,             # Position status unavailable (e.g. in liquidation)
    110007: InsufficientBalanceError,  # Insufficient available balance
    110012: InsufficientBalanceError,  # Insufficient available balance (margin)
    110013: InvalidOrderParamsError,   # Risk/margin parameter error
    110017: InvalidOrderParamsError,   # Reduce-only rule not satisfied
    110020: OrderNotFoundError,        # Position already closed / order already processed
    110021: InvalidOrderParamsError,   # Qty exceeds max order qty
    110025: OrderNotFoundError,        # Position not found (e.g. set-leverage with no position context)
    110043: ExchangeError,             # Leverage not modified (benign no-op, not a real failure)
    110045: InsufficientBalanceError,  # Insufficient available balance to add margin
    # --- Spot-specific balance / order codes -----------------------------------
    130021: InsufficientBalanceError,  # Balance insufficient (spot)
    130074: ExchangeError,             # Margin mode cannot be the same as current status
    # --- Unified-account / position codes ---------------------------------------
    170007: ExchangeError,             # Timeout waiting for response from matching engine
    170131: InsufficientBalanceError,
    170132: InsufficientBalanceError,
    170190: OrderNotFoundError,
    170213: OrderNotFoundError,        # Order does not exist (unified-account wording)
    170216: OrderNotFoundError,        # Order has already been finished/canceled
    181001: InvalidOrderParamsError,   # category is null / invalid
    182000: InvalidSymbolError,        # Symbol invalid
}

# Bybit reuses 10001 ("parameter error") for many distinct problems,
# including an unknown/unsupported symbol. We only use the message text
# as a *fallback* heuristic for that one ambiguous code, never as the
# primary signal, and never for a code that already has a clean mapping.
_SYMBOL_HINT_SUBSTRINGS = ("symbol", "instrument", "not supported symbols")


def raise_for_bybit_result(ret_code: int, ret_msg: str, *, default_retry_after: float = 1.0) -> None:
    """Raise the unified exception matching Bybit's ``retCode``/``retMsg``.

    Returns normally (no-op) when ``ret_code == 0`` (success). Every
    adapter REST call in ``rest_client.py`` MUST route its response
    through this function before touching ``result`` -- see README
    section 3.2 for the general contract.
    """
    if ret_code == RET_CODE_SUCCESS:
        return

    message = f"Bybit error {ret_code}: {ret_msg}"
    exc_cls = RET_CODE_MAP.get(ret_code)

    if exc_cls is None:
        lowered = ret_msg.lower()
        if ret_code == 10001 and any(hint in lowered for hint in _SYMBOL_HINT_SUBSTRINGS):
            raise InvalidSymbolError(message, raw_code=ret_code, raw_message=ret_msg)
        raise ExchangeError(message, raw_code=ret_code, raw_message=ret_msg)

    if exc_cls is RateLimitError:
        raise RateLimitError(
            message, raw_code=ret_code, raw_message=ret_msg, retry_after_seconds=default_retry_after
        )
    raise exc_cls(message, raw_code=ret_code, raw_message=ret_msg)


def raise_for_http_status(status: int, body_text: str) -> None:
    """Map a transport-level HTTP failure outside Bybit's normal JSON envelope.

    Bybit almost always returns HTTP 200 with a non-zero retCode for
    business-logic failures (see :func:`raise_for_bybit_result`); this
    function only handles the rarer case of a genuine HTTP-layer error
    (e.g. an edge proxy/WAF rejecting the request before it reaches
    Bybit's application layer, or infra-level 5xx).
    """
    if status == 429:
        raise RateLimitError(f"Bybit HTTP 429 rate limited: {body_text}", raw_code=status)
    if status in (401, 403):
        raise AuthenticationError(f"Bybit HTTP {status}: {body_text}", raw_code=status)
    if status >= 500:
        raise ExchangeError(f"Bybit server error HTTP {status}: {body_text}", raw_code=status)
    if status >= 400:
        raise ExchangeError(f"Bybit HTTP {status}: {body_text}", raw_code=status)


__all__ = [
    "RET_CODE_MAP",
    "RET_CODE_SUCCESS",
    "raise_for_bybit_result",
    "raise_for_http_status",
    "NetworkError",
]
