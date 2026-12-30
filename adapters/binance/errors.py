"""Binance -> unified exception mapping.

Binance signals errors two ways this adapter must handle:

1. **Transport-level**: non-2xx HTTP status with no parseable Binance body
   (proxy errors, 5xx from Binance's edge, connection issues) -- handled in
   ``rest_client.py`` directly (NetworkError/ExchangeTimeoutError).
2. **Business-level**: HTTP 4xx/5xx (sometimes even 200 on some legacy
   endpoints) with a JSON body ``{"code": <int>, "msg": <str>}`` -- handled
   here by :func:`map_binance_error`.

Reference: https://developers.binance.com/docs/binance-spot-api-docs/errors
(error codes are shared, with minor additions, between Spot and USDT-M
Futures).

Mapping table (Binance code -> unified exception)
--------------------------------------------------
-1000 UNKNOWN                          -> ExchangeError
-1001 DISCONNECTED                     -> NetworkError
-1002 UNAUTHORIZED                     -> AuthenticationError
-1003 TOO_MANY_REQUESTS                -> RateLimitError
-1006 UNEXPECTED_RESP                  -> ExchangeError
-1007 TIMEOUT                          -> ExchangeTimeoutError
-1015 TOO_MANY_ORDERS                  -> RateLimitError
-1016 SERVICE_SHUTTING_DOWN            -> ExchangeError
-1020 UNSUPPORTED_OPERATION            -> ExchangeError
-1021 INVALID_TIMESTAMP                -> AuthenticationError (clock skew / recvWindow)
-1022 INVALID_SIGNATURE                -> AuthenticationError
-1100 ILLEGAL_CHARS                    -> InvalidOrderParamsError
-1101..-1105 param count/empty/too many -> InvalidOrderParamsError
-1111 BAD_PRECISION                    -> InvalidOrderParamsError
-1114 TIF_NOT_REQUIRED_FOR_MARKET      -> InvalidOrderParamsError
-1115 INVALID_TIF                      -> InvalidOrderParamsError
-1116 INVALID_ORDER_TYPE               -> InvalidOrderParamsError
-1117 INVALID_SIDE                     -> InvalidOrderParamsError
-1118 EMPTY_NEW_CL_ORD_ID              -> InvalidOrderParamsError
-1121 BAD_SYMBOL                       -> InvalidSymbolError
-1125 INVALID_LISTEN_KEY               -> AuthenticationError
-2010 NEW_ORDER_REJECTED (often        -> InsufficientBalanceError (balance/filter
      "insufficient balance"/filters)     rejections both surface as -2010; see
                                           note below -- message text is inspected)
-2011 CANCEL_REJECTED                  -> OrderNotFoundError
-2013 NO_SUCH_ORDER                    -> OrderNotFoundError
-2014 BAD_API_KEY_FMT                  -> AuthenticationError
-2015 REJECTED_MBX_KEY (bad key/ip/perm)-> AuthenticationError
-2018 BALANCE_NOT_SUFFICIENT (futures) -> InsufficientBalanceError
-2019 MARGIN_NOT_SUFFICIENT (futures)  -> InsufficientBalanceError
-2022 REDUCE_ONLY_REJECT (futures)     -> InvalidOrderParamsError
-4003..-4999 futures param validation  -> InvalidOrderParamsError (default)
HTTP 429 / 418 (IP ban)                -> RateLimitError (Retry-After honored)
HTTP 5xx with no body                  -> NetworkError

Anything not in this table falls through to the generic ``ExchangeError``
base class with ``raw_code``/``raw_message`` preserved -- callers must
never depend on seeing a specific subclass for an unmapped code, only on
the guaranteed ones above.
"""
from __future__ import annotations

from typing import Any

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

# Codes that unambiguously mean "insufficient balance/margin" regardless of
# message text.
_INSUFFICIENT_BALANCE_CODES = {-2018, -2019}

# Codes that unambiguously mean "order not found / already final".
_ORDER_NOT_FOUND_CODES = {-2011, -2013}

# Codes that mean "bad/unknown symbol".
_INVALID_SYMBOL_CODES = {-1121}

# Codes that mean "signature/timestamp/key rejected".
_AUTH_ERROR_CODES = {-1002, -1021, -1022, -1125, -2014, -2015}

# Codes that mean "rate limited / too many requests or orders".
_RATE_LIMIT_CODES = {-1003, -1015}

# Codes that mean "malformed order/request parameters".
_INVALID_PARAM_CODES = {
    -1100,
    -1101,
    -1102,
    -1103,
    -1104,
    -1105,
    -1111,
    -1114,
    -1115,
    -1116,
    -1117,
    -1118,
    -2022,
}

_TIMEOUT_CODES = {-1007}
_NETWORK_CODES = {-1001}

# Substrings Binance uses in the -2010 message to distinguish "insufficient
# balance" from other order-rejection reasons (filter failures, etc.) that
# also surface as -2010. Matched case-insensitively.
_DASH_2010_BALANCE_HINTS = ("insufficient balance", "account has insufficient balance")


def map_binance_error(
    http_status: int,
    body: dict[str, Any] | None,
    *,
    retry_after_seconds: float | None = None,
) -> ExchangeError:
    """Translate a Binance error response into the unified exception hierarchy.

    This function **returns** the exception instead of raising it so the
    caller (``rest_client.py``) controls the raise site and traceback, but
    every call site must always ``raise`` the returned value -- never
    swallow it.
    """
    if http_status in (429, 418):
        return RateLimitError(
            f"Binance rate limit (HTTP {http_status})",
            raw_code=http_status,
            raw_message=(body or {}).get("msg"),
            retry_after_seconds=retry_after_seconds,
        )

    if not body or "code" not in body:
        if http_status >= 500:
            return NetworkError(f"Binance server error (HTTP {http_status})", raw_code=http_status)
        return ExchangeError(f"Binance request failed (HTTP {http_status})", raw_code=http_status)

    code = int(body["code"])
    message = str(body.get("msg", ""))

    if code in _AUTH_ERROR_CODES:
        return AuthenticationError(message or "authentication rejected", raw_code=code, raw_message=message)
    if code in _RATE_LIMIT_CODES:
        return RateLimitError(
            message or "rate limited", raw_code=code, raw_message=message, retry_after_seconds=retry_after_seconds
        )
    if code in _INSUFFICIENT_BALANCE_CODES:
        return InsufficientBalanceError(message or "insufficient balance/margin", raw_code=code, raw_message=message)
    if code in _ORDER_NOT_FOUND_CODES:
        return OrderNotFoundError(message or "order not found", raw_code=code, raw_message=message)
    if code in _INVALID_SYMBOL_CODES:
        return InvalidSymbolError(message or "invalid symbol", raw_code=code, raw_message=message)
    if code in _INVALID_PARAM_CODES:
        return InvalidOrderParamsError(message or "invalid order parameters", raw_code=code, raw_message=message)
    if code in _TIMEOUT_CODES:
        return ExchangeTimeoutError(message or "request timed out", raw_code=code, raw_message=message)
    if code in _NETWORK_CODES:
        return NetworkError(message or "disconnected", raw_code=code, raw_message=message)

    if code == -2010:
        # -2010 is overloaded by Binance: used for both "insufficient
        # balance" AND other order-rejection reasons (e.g. filter
        # failures, self-trade prevention). Disambiguate on message text;
        # default to InvalidOrderParamsError (the more common non-balance
        # case) when it doesn't match a balance hint.
        lowered = message.lower()
        if any(hint in lowered for hint in _DASH_2010_BALANCE_HINTS):
            return InsufficientBalanceError(message, raw_code=code, raw_message=message)
        return InvalidOrderParamsError(message or "order rejected", raw_code=code, raw_message=message)

    # Futures-specific param validation range is broad (-4000s); treat as
    # invalid params by default rather than a bare ExchangeError, since the
    # overwhelming majority of that range is request validation.
    if -4999 <= code <= -4000:
        return InvalidOrderParamsError(message or "invalid futures order parameters", raw_code=code, raw_message=message)

    return ExchangeError(message or f"Binance error {code}", raw_code=code, raw_message=message)
