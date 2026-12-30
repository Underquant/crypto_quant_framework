"""Hyperliquid wallet-signature AuthStrategy.

Hyperliquid authenticates write requests (``POST /exchange``) with an
EIP-712 signature over the action payload, produced by an EVM wallet
private key -- not an API key/secret pair. This module implements
:class:`HyperliquidWalletAuth`, the ``AuthStrategy`` subclass the README's
section 3.3 calls for.

How it plugs into the generic ``AuthStrategy`` contract::

    sign(method, path, params) -> SignedRequest(body_extra={"signature": {...}})

``params`` is the exact "action" dict the trading adapter is about to POST
(already JSON-serializable primitives: strings, ints, and Decimal-as-str).
The returned ``SignedRequest.body_extra`` carries the signature object
(``r``, ``s``, ``v``) plus the ``nonce`` Hyperliquid expects merged into the
top-level request body -- never into headers or query params, because
Hyperliquid's ``/exchange`` endpoint expects the signature embedded in the
JSON body alongside ``action`` and ``nonce``.

Public-data-only usage (``GET``/``POST /info`` for market data, which
Hyperliquid does not require a signature for) should use
``exchange_interface.auth.NullAuth`` instead -- this class is only needed by
the trading adapters.

SECURITY: see ``crypto_minimal.py`` and ``README.md`` for the full warning.
In short: the actual EIP-712 signing math here is a non-audited, pure
standard-library implementation. Swap it for ``eth_account`` before using a
wallet that holds anything you cannot afford to lose.
"""
from __future__ import annotations

import os
import time
from typing import Any

from exchange_interface.auth import AuthStrategy, SignedRequest
from exchange_interface.errors import AuthenticationError

from adapters.hyperliquid import crypto_minimal as crypto

# Hyperliquid's documented "Agent" EIP-712 struct used to sign L1 actions.
# This wraps the action's own hash (the "connectionId") rather than signing
# the action's fields directly -- this indirection is what lets one struct
# shape cover every action type. See module docstring for the caveat that
# this has not been verified byte-for-byte against the live API.
_AGENT_FIELDS = [("source", "string"), ("connectionId", "bytes32")]
_AGENT_DOMAIN_NAME = "Exchange"
_AGENT_DOMAIN_VERSION = "1"
_AGENT_VERIFYING_CONTRACT = "0x0000000000000000000000000000000000000000"


def _action_connection_id(action: dict[str, Any], nonce: int, vault_address: str | None) -> bytes:
    """Hash the action payload into the 32-byte 'connectionId' the Agent struct signs.

    Hyperliquid's real implementation msgpack-encodes the action dict (with
    a specific key-ordering convention) before hashing. msgpack is not
    available in this sandbox (no third-party packages), so this uses a
    deterministic, sorted-key JSON encoding instead as an illustrative
    stand-in. This is the single biggest wire-compatibility gap in this
    module -- see README "Known limitations". Do not assume this produces
    a connectionId Hyperliquid's real backend would accept.
    """
    import json

    canonical = json.dumps(action, sort_keys=True, separators=(",", ":")).encode()
    payload = canonical + nonce.to_bytes(8, "big")
    if vault_address:
        payload += bytes.fromhex(vault_address.lower().replace("0x", "").rjust(40, "0"))
    return crypto.keccak256(payload)


class HyperliquidWalletAuth(AuthStrategy):
    """Signs Hyperliquid actions with an EVM wallet private key (EIP-712 style).

    Args:
        private_key_hex: Hex-encoded private key, no ``0x`` prefix required.
            If omitted, read from the ``HYPERLIQUID_PRIVATE_KEY`` environment
            variable. Never pass a literal private key as a hardcoded
            string in application code.
        signature_chain_id: The chain id Hyperliquid expects inside the
            signed domain (NOT necessarily the REST host's network) --
            see ``config.py`` for the testnet/mainnet values.
        vault_address: Optional vault/sub-account address this session
            trades on behalf of, if any.
    """

    def __init__(
        self,
        private_key_hex: str | None = None,
        *,
        signature_chain_id: int,
        vault_address: str | None = None,
    ) -> None:
        resolved = private_key_hex or os.environ.get("HYPERLIQUID_PRIVATE_KEY")
        if not resolved:
            raise AuthenticationError(
                "No Hyperliquid private key provided: pass private_key_hex or set "
                "HYPERLIQUID_PRIVATE_KEY. Refusing to construct an auth strategy with no key."
            )
        resolved = resolved.strip()
        if resolved.startswith(("0x", "0X")):
            resolved = resolved[2:]
        try:
            self._priv = int(resolved, 16)
        except ValueError as exc:
            raise AuthenticationError("HYPERLIQUID_PRIVATE_KEY is not valid hex") from exc
        if not (0 < self._priv < crypto.CURVE_ORDER):
            raise AuthenticationError("Hyperliquid private key is out of range for secp256k1")

        self._signature_chain_id = signature_chain_id
        self._vault_address = vault_address
        self._address = crypto.private_key_to_address(self._priv)

    def identity(self) -> str:
        """Return the wallet address (never the private key)."""
        return self._address

    def sign(self, method: str, path: str, params: dict[str, Any]) -> SignedRequest:
        """Sign an outgoing action. ``params`` is treated as the action payload.

        ``method``/``path`` are accepted for interface compatibility but are
        not part of Hyperliquid's signature (Hyperliquid signs the action +
        nonce + vault address, not the HTTP envelope).
        """
        nonce = int(time.time() * 1000)
        connection_id = _action_connection_id(params, nonce, self._vault_address)

        domain_sep = crypto.domain_separator(
            _AGENT_DOMAIN_NAME, _AGENT_DOMAIN_VERSION, self._signature_chain_id, _AGENT_VERIFYING_CONTRACT
        )
        source = "b" if self._vault_address else "a"
        struct_hash = crypto.hash_struct(
            "Agent", _AGENT_FIELDS, {"source": source, "connectionId": connection_id}
        )
        digest = crypto.eip712_digest(domain_sep, struct_hash)

        try:
            r, s, v = crypto.ecdsa_sign_recoverable(self._priv, digest)
        except Exception as exc:  # pragma: no cover - defensive; signing is pure math
            raise AuthenticationError(f"failed to sign Hyperliquid action: {exc}") from exc

        signature = {
            "r": "0x" + r.to_bytes(32, "big").hex(),
            "s": "0x" + s.to_bytes(32, "big").hex(),
            "v": 27 + v,
        }
        body_extra: dict[str, Any] = {"signature": signature, "nonce": nonce}
        if self._vault_address:
            body_extra["vaultAddress"] = self._vault_address
        return SignedRequest(body_extra=body_extra)
