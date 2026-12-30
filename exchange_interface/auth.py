"""Authentication strategy abstraction.

Two very different auth schemes must fit under one abstraction:

* **API Key + Secret** (Binance, Bybit): sign a request by HMAC-ing a
  canonical string with a shared secret, attach key + signature as
  headers/query params.
* **Wallet private-key signature** (Hyperliquid): sign a request/action
  payload with an ECDSA wallet key (EIP-712 style typed-data signing),
  attach the signature (and wallet address) to the payload.

Both are "take a request-shaped payload, return the credentials/headers
needed to authorize it" — so :class:`AuthStrategy` expresses exactly that
and nothing more. Concrete per-exchange subclasses (implemented by each
adapter, NOT by this framework) decide what "payload" and "signed
request" mean for their venue.
"""
from __future__ import annotations

from abc import ABC, abstractmethod
from dataclasses import dataclass, field
from typing import Any


@dataclass(frozen=True, slots=True)
class SignedRequest:
    """The authorization material to attach to an outgoing request.

    Adapters decide how to apply these to their HTTP/WS client; the
    shapes are intentionally generic (plain dicts) rather than tied to a
    specific HTTP library.
    """

    headers: dict[str, str] = field(default_factory=dict)
    query_params: dict[str, str] = field(default_factory=dict)
    body_extra: dict[str, Any] = field(default_factory=dict)
    """Extra fields to merge into a signed JSON body (e.g. Hyperliquid's signature object)."""


class AuthStrategy(ABC):
    """Base class every exchange-specific authentication strategy must implement.

    Subclasses are written by each exchange adapter, e.g.
    ``BinanceHmacAuth(AuthStrategy)`` wrapping API key + secret, or
    ``HyperliquidWalletAuth(AuthStrategy)`` wrapping a wallet private key
    and EIP-712 signing. The rest of the framework only depends on this
    base class, never on a concrete subclass, so trading/market-data
    interfaces can be constructed with whichever auth strategy the
    adapter provides.
    """

    @abstractmethod
    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        """Produce the signed/authorized request material for one call.

        Args:
            method: HTTP verb or logical action name (e.g. "POST", "place_order").
            path: Endpoint path or logical action identifier.
            params: The request's logical parameters (already serialized to
                JSON-compatible primitives) that must be included in the
                signature computation.

        Returns:
            A :class:`SignedRequest` the adapter merges into its outgoing call.
        """
        raise NotImplementedError

    @abstractmethod
    def identity(self) -> str:
        """A stable identifier for the credential in use (API key id or wallet address).

        Used for logging/metrics only — never log secrets, only this id.
        """
        raise NotImplementedError


class NullAuth(AuthStrategy):
    """No-op auth strategy for unauthenticated/public-only usage (e.g. public market data)."""

    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        return SignedRequest()

    def identity(self) -> str:
        return "anonymous"
