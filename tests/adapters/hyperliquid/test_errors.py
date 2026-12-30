"""Tests for the Hyperliquid error-message classification table (errors.py).

See errors.py's module docstring for the documented limitations of
substring-based classification -- these tests cover the happy paths plus a
couple of the known edge cases, not an exhaustive guarantee.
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

from adapters.hyperliquid.errors import map_error_message, map_transport_exception


class TestMapErrorMessage:
    def test_rate_limit_by_http_status(self) -> None:
        err = map_error_message("whatever", http_status=429)
        assert isinstance(err, RateLimitError)
        assert err.raw_code == 429

    def test_server_error_by_http_status(self) -> None:
        err = map_error_message("internal error", http_status=503)
        assert isinstance(err, ExchangeTimeoutError)

    def test_insufficient_margin(self) -> None:
        err = map_error_message("Insufficient margin to place order")
        assert isinstance(err, InsufficientBalanceError)

    def test_insufficient_balance(self) -> None:
        err = map_error_message("insufficient balance for withdrawal")
        assert isinstance(err, InsufficientBalanceError)

    def test_order_not_found(self) -> None:
        err = map_error_message("Order was never placed, already canceled, or filled")
        assert isinstance(err, OrderNotFoundError)

    def test_unknown_asset(self) -> None:
        err = map_error_message("Unknown asset FOO")
        assert isinstance(err, InvalidSymbolError)

    def test_invalid_price_params(self) -> None:
        err = map_error_message("Price must be divisible by tick size")
        assert isinstance(err, InvalidOrderParamsError)

    def test_signature_auth_error(self) -> None:
        err = map_error_message("Invalid signature")
        assert isinstance(err, AuthenticationError)

    def test_rate_limit_by_text(self) -> None:
        err = map_error_message("rate limit exceeded, slow down")
        assert isinstance(err, RateLimitError)
        assert err.retry_after_seconds is not None

    def test_unclassified_falls_back_to_base_exchange_error(self) -> None:
        err = map_error_message("some totally novel message hyperliquid invented yesterday")
        assert type(err) is ExchangeError
        assert "some totally novel message" in err.raw_message

    def test_raw_message_preserved_even_when_classified(self) -> None:
        err = map_error_message("Insufficient margin")
        assert err.raw_message == "Insufficient margin"

    def test_case_insensitive_matching(self) -> None:
        err = map_error_message("INSUFFICIENT MARGIN")
        assert isinstance(err, InsufficientBalanceError)


class TestMapTransportException:
    def test_timeout_like_exception_maps_to_timeout_error(self) -> None:
        class FakeTimeout(Exception):
            pass

        FakeTimeout.__name__ = "ConnectTimeout"
        err = map_transport_exception(FakeTimeout("boom"))
        assert isinstance(err, ExchangeTimeoutError)

    def test_generic_exception_maps_to_network_error(self) -> None:
        err = map_transport_exception(ConnectionRefusedError("refused"))
        assert isinstance(err, NetworkError)
        assert not isinstance(err, ExchangeTimeoutError)
