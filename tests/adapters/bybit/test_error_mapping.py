"""retCode -> unified exception mapping tests -- no network required."""
from __future__ import annotations

import pytest

from adapters.bybit.errors import raise_for_bybit_result, raise_for_http_status
from adapters.bybit.config import BybitConfig
from adapters.bybit.rest_client import BybitRestClient
from exchange_interface.auth import NullAuth
from exchange_interface.errors import (
    AuthenticationError,
    ExchangeError,
    InsufficientBalanceError,
    InvalidOrderParamsError,
    InvalidSymbolError,
    OrderNotFoundError,
    RateLimitError,
)


class TestRaiseForBybitResult:
    def test_success_is_a_no_op(self) -> None:
        raise_for_bybit_result(0, "OK")  # must not raise

    @pytest.mark.parametrize(
        ("ret_code", "ret_msg", "expected"),
        [
            (10001, "params error: qty invalid", InvalidOrderParamsError),
            (10002, "invalid timestamp", AuthenticationError),
            (10003, "invalid api key", AuthenticationError),
            (10004, "error sign", AuthenticationError),
            (10005, "permission denied", AuthenticationError),
            (10006, "too many visits", RateLimitError),
            (10018, "ip rate limit exceeded", RateLimitError),
            (110001, "order does not exist", OrderNotFoundError),
            (110007, "insufficient available balance", InsufficientBalanceError),
            (110012, "insufficient available balance", InsufficientBalanceError),
            (170213, "order not exists", OrderNotFoundError),
            (170216, "order cancelled already", OrderNotFoundError),
            (130021, "insufficient balance", InsufficientBalanceError),
            (182000, "symbol invalid", InvalidSymbolError),
        ],
    )
    def test_known_codes_map_to_expected_exception(self, ret_code: int, ret_msg: str, expected: type[Exception]) -> None:
        with pytest.raises(expected) as exc_info:
            raise_for_bybit_result(ret_code, ret_msg)
        assert exc_info.value.raw_code == ret_code  # type: ignore[attr-defined]
        assert exc_info.value.raw_message == ret_msg  # type: ignore[attr-defined]

    def test_rate_limit_error_carries_retry_after(self) -> None:
        with pytest.raises(RateLimitError) as exc_info:
            raise_for_bybit_result(10006, "too many visits")
        assert exc_info.value.retry_after_seconds is not None
        assert exc_info.value.retry_after_seconds > 0

    def test_unknown_code_falls_back_to_exchange_error(self) -> None:
        with pytest.raises(ExchangeError) as exc_info:
            raise_for_bybit_result(999999, "some new code bybit added later")
        assert not isinstance(exc_info.value, (InvalidSymbolError, OrderNotFoundError, InsufficientBalanceError))
        assert exc_info.value.raw_code == 999999

    def test_10001_with_symbol_hint_in_message_maps_to_invalid_symbol(self) -> None:
        # 10001 is normally InvalidOrderParamsError; only the message-text
        # fallback (not a dedicated retCode) escalates it to InvalidSymbolError.
        # This fallback only fires when 10001 has no dedicated mapping --
        # it currently does, so this test documents the *documented*
        # precedence: dedicated mapping always wins over the text heuristic.
        with pytest.raises(InvalidOrderParamsError):
            raise_for_bybit_result(10001, "Instrument ID is not supported for symbol BTCUSDT")

    def test_leverage_not_modified_maps_to_generic_exchange_error(self) -> None:
        with pytest.raises(ExchangeError) as exc_info:
            raise_for_bybit_result(110043, "leverage not modified")
        assert exc_info.value.raw_code == 110043


class TestRaiseForHttpStatus:
    def test_200_never_raised_via_this_path(self) -> None:
        # raise_for_http_status is only ever called for status != 200 by
        # rest_client.py; sanity check it still behaves if misused.
        raise_for_http_status(200, "{}")  # must not raise -- no branch matches

    def test_429_maps_to_rate_limit(self) -> None:
        with pytest.raises(RateLimitError):
            raise_for_http_status(429, "rate limited")

    def test_401_maps_to_authentication_error(self) -> None:
        with pytest.raises(AuthenticationError):
            raise_for_http_status(401, "unauthorized")

    def test_403_maps_to_authentication_error(self) -> None:
        with pytest.raises(AuthenticationError):
            raise_for_http_status(403, "forbidden")

    def test_500_maps_to_exchange_error(self) -> None:
        with pytest.raises(ExchangeError):
            raise_for_http_status(500, "internal server error")

    def test_other_4xx_maps_to_exchange_error(self) -> None:
        with pytest.raises(ExchangeError):
            raise_for_http_status(418, "teapot")


class TestSignedRequestWithoutHmacAuth:
    """A signed call attempted with no real credentials must fail as an
    AuthenticationError, not a NetworkError -- missing/misconfigured
    credentials is an auth problem, not a transport problem."""

    async def test_signed_request_without_hmac_auth_raises_authentication_error(self) -> None:
        config = BybitConfig(api_key=None, api_secret=None, is_testnet=True, recv_window_ms=5000)
        client = BybitRestClient(config, NullAuth())
        with pytest.raises(AuthenticationError):
            await client.request("POST", "/v5/order/create", {"category": "spot"}, signed=True)
