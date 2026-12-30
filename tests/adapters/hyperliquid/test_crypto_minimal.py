"""Unit tests for the illustrative pure-Python crypto primitives.

These tests validate self-consistency and known test vectors. They do
**not** and cannot validate wire-compatibility with Hyperliquid's real
signing scheme (that would require either network access to the live API
or the audited `eth_account`/official SDK to cross-check against, neither
of which is available in this environment). See crypto_minimal.py's module
docstring and the adapter README for the full caveat.

Every test in this module is implicitly about an "example-only, NOT
production-usable" implementation -- flagged here once at module level
rather than repeating it in every docstring.
"""
from __future__ import annotations

from adapters.hyperliquid import crypto_minimal as crypto


class TestKeccak256:
    def test_known_vector_abc(self) -> None:
        # Published Keccak-256 (not NIST SHA3-256) test vector for "abc".
        assert crypto.keccak256(b"abc").hex() == (
            "4e03657aea45a94fc7d47ba826c8d667c0d1e6e33a64a036ec44f58fa12d6c45"[:64]
        )

    def test_output_is_32_bytes(self) -> None:
        assert len(crypto.keccak256(b"")) == 32
        assert len(crypto.keccak256(b"x" * 1000)) == 32

    def test_deterministic(self) -> None:
        assert crypto.keccak256(b"same input") == crypto.keccak256(b"same input")

    def test_different_inputs_differ(self) -> None:
        assert crypto.keccak256(b"a") != crypto.keccak256(b"b")


class TestSecp256k1:
    def test_generator_is_on_curve(self) -> None:
        x, y = crypto.G
        assert (y * y) % crypto.CURVE_P == (pow(x, 3, crypto.CURVE_P) + 7) % crypto.CURVE_P

    def test_group_order_gives_point_at_infinity(self) -> None:
        # N * G must be the point at infinity -- a strong structural check
        # on both the curve constants and the point-arithmetic
        # implementation (doubling, addition, and modular inverse must all
        # be correct simultaneously for this to hold).
        assert crypto.scalar_mult(crypto.CURVE_ORDER, crypto.G) is None

    def test_scalar_mult_by_one_is_identity(self) -> None:
        assert crypto.scalar_mult(1, crypto.G) == crypto.G

    def test_point_addition_commutative(self) -> None:
        p2 = crypto.scalar_mult(2, crypto.G)
        p3 = crypto.scalar_mult(3, crypto.G)
        assert crypto.point_add(p2, p3) == crypto.point_add(p3, p2)


class TestEcdsaSigning:
    """Signing is illustrative / example-only -- see module docstring."""

    def test_sign_then_verify_round_trips(self) -> None:
        priv = 0x1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCD % crypto.CURVE_ORDER
        if priv == 0:
            priv = 1
        pub = crypto.scalar_mult(priv, crypto.G)
        msg_hash = crypto.keccak256(b"example action payload")
        r, s, v = crypto.ecdsa_sign_recoverable(priv, msg_hash)
        assert crypto.ecdsa_verify(pub, msg_hash, r, s)

    def test_signing_is_deterministic(self) -> None:
        priv = 0xABCDEF1234567890ABCDEF1234567890ABCDEF1234567890ABCDEF12345678 % crypto.CURVE_ORDER
        if priv == 0:
            priv = 1
        msg_hash = crypto.keccak256(b"deterministic check")
        sig1 = crypto.ecdsa_sign_recoverable(priv, msg_hash)
        sig2 = crypto.ecdsa_sign_recoverable(priv, msg_hash)
        assert sig1 == sig2, "RFC6979 deterministic nonce must give byte-identical signatures"

    def test_different_messages_give_different_signatures(self) -> None:
        priv = 0x42
        sig1 = crypto.ecdsa_sign_recoverable(priv, crypto.keccak256(b"message one"))
        sig2 = crypto.ecdsa_sign_recoverable(priv, crypto.keccak256(b"message two"))
        assert sig1 != sig2

    def test_signature_components_in_valid_range(self) -> None:
        priv = 0x9999
        r, s, v = crypto.ecdsa_sign_recoverable(priv, crypto.keccak256(b"range check"))
        assert 0 < r < crypto.CURVE_ORDER
        assert 0 < s <= crypto.CURVE_ORDER // 2  # low-s normalization enforced
        assert v in (0, 1, 2, 3)

    def test_rejects_out_of_range_private_key(self) -> None:
        import pytest

        with pytest.raises(ValueError):
            crypto.ecdsa_sign_recoverable(0, crypto.keccak256(b"x"))
        with pytest.raises(ValueError):
            crypto.ecdsa_sign_recoverable(crypto.CURVE_ORDER, crypto.keccak256(b"x"))


class TestAddressDerivation:
    def test_address_format(self) -> None:
        addr = crypto.private_key_to_address(0x1)
        assert addr.startswith("0x")
        assert len(addr) == 42

    def test_deterministic_per_key(self) -> None:
        assert crypto.private_key_to_address(0x1) == crypto.private_key_to_address(0x1)

    def test_different_keys_give_different_addresses(self) -> None:
        assert crypto.private_key_to_address(0x1) != crypto.private_key_to_address(0x2)


class TestEip712Hashing:
    def test_domain_separator_deterministic(self) -> None:
        d1 = crypto.domain_separator("Exchange", "1", 421614, "0x0000000000000000000000000000000000000000")
        d2 = crypto.domain_separator("Exchange", "1", 421614, "0x0000000000000000000000000000000000000000")
        assert d1 == d2
        assert len(d1) == 32

    def test_domain_separator_changes_with_chain_id(self) -> None:
        d1 = crypto.domain_separator("Exchange", "1", 421614, "0x0000000000000000000000000000000000000000")
        d2 = crypto.domain_separator("Exchange", "1", 42161, "0x0000000000000000000000000000000000000000")
        assert d1 != d2

    def test_struct_hash_changes_with_value(self) -> None:
        fields = [("source", "string"), ("connectionId", "bytes32")]
        h1 = crypto.hash_struct("Agent", fields, {"source": "a", "connectionId": b"\x00" * 32})
        h2 = crypto.hash_struct("Agent", fields, {"source": "b", "connectionId": b"\x00" * 32})
        assert h1 != h2
