"""Unit tests for Binance error-code -> unified exception mapping."""
from __future__ import annotations

import pytest

from adapters.binance.errors import map_binance_error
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


@pytest.mark.parametrize(
    "code,expected_type",
    [
        (-1021, AuthenticationError),  # INVALID_TIMESTAMP
        (-1022, AuthenticationError),  # INVALID_SIGNATURE
        (-1002, AuthenticationError),  # UNAUTHORIZED
        (-2014, AuthenticationError),  # BAD_API_KEY_FMT
        (-2015, AuthenticationError),  # REJECTED_MBX_KEY
        (-1125, AuthenticationError),  # INVALID_LISTEN_KEY
        (-1003, RateLimitError),  # TOO_MANY_REQUESTS
        (-1015, RateLimitError),  # TOO_MANY_ORDERS
        (-2013, OrderNotFoundError),  # NO_SUCH_ORDER
        (-2011, OrderNotFoundError),  # CANCEL_REJECTED
        (-1121, InvalidSymbolError),  # BAD_SYMBOL
        (-2018, InsufficientBalanceError),  # BALANCE_NOT_SUFFICIENT (futures)
        (-2019, InsufficientBalanceError),  # MARGIN_NOT_SUFFICIENT (futures)
        (-1111, InvalidOrderParamsError),  # BAD_PRECISION
        (-1117, InvalidOrderParamsError),  # INVALID_SIDE
        (-2022, InvalidOrderParamsError),  # REDUCE_ONLY_REJECT (futures)
        (-1007, ExchangeTimeoutError),  # TIMEOUT
        (-1001, NetworkError),  # DISCONNECTED
        (-4164, InvalidOrderParamsError),  # futures param-validation range default
        (-9999, ExchangeError),  # unmapped code -> generic base class
    ],
)
def test_error_code_maps_to_expected_type(code: int, expected_type: type) -> None:
    error = map_binance_error(400, {"code": code, "msg": f"synthetic test message for {code}"})
    assert isinstance(error, expected_type)
    assert error.raw_code == code


def test_dash_2010_with_balance_hint_maps_to_insufficient_balance() -> None:
    error = map_binance_error(400, {"code": -2010, "msg": "Account has insufficient balance for requested action."})
    assert isinstance(error, InsufficientBalanceError)


def test_dash_2010_without_balance_hint_maps_to_invalid_order_params() -> None:
    error = map_binance_error(400, {"code": -2010, "msg": "Order would trigger immediately."})
    assert isinstance(error, InvalidOrderParamsError)
    assert not isinstance(error, InsufficientBalanceError)


def test_http_429_maps_to_rate_limit_with_retry_after() -> None:
    error = map_binance_error(429, {"code": -1003, "msg": "Too many requests"}, retry_after_seconds=12.0)
    assert isinstance(error, RateLimitError)
    assert error.retry_after_seconds == 12.0


def test_http_418_ip_ban_maps_to_rate_limit() -> None:
    error = map_binance_error(418, {"msg": "IP banned"})
    assert isinstance(error, RateLimitError)


def test_http_5xx_with_no_body_maps_to_network_error() -> None:
    error = map_binance_error(502, None)
    assert isinstance(error, NetworkError)


def test_http_4xx_with_no_body_maps_to_generic_exchange_error() -> None:
    error = map_binance_error(404, None)
    assert isinstance(error, ExchangeError)
    assert not isinstance(error, NetworkError)


def test_raw_code_and_message_preserved_for_debugging() -> None:
    error = map_binance_error(400, {"code": -1121, "msg": "Invalid symbol."})
    assert error.raw_code == -1121
    assert error.raw_message == "Invalid symbol."
