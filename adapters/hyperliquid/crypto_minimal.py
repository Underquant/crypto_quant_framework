"""Illustrative, NON-AUDITED, standard-library-only EVM signing primitives.

================================================================================
 SECURITY WARNING -- READ BEFORE USING WITH ANY REAL FUNDS
================================================================================
This module exists only because the sandbox this adapter was authored in has
no network access and none of the usual audited crypto dependencies
installed (`eth_account`, `eth_abi`, `web3`, `coincurve`, `ecdsa`,
`pycryptodome`, ...). To make the Hyperliquid adapter's authentication path
*exercisable and testable* at all, this module hand-rolls, in pure Python
using only `hashlib`/`hmac`/`int`/`pow`:

  * Keccak-256 (the Ethereum hash, NOT NIST SHA3-256 -- different padding)
  * secp256k1 elliptic-curve point arithmetic
  * RFC 6979 deterministic-nonce ECDSA signing
  * Minimal EIP-712 typed-data hashing (domain separator + struct hash)
  * Ethereum address derivation from a private key

Each primitive has been self-tested in development against known test
vectors / self-consistency checks (see
``tests/adapters/hyperliquid/test_crypto_minimal.py``):

  * ``keccak256(b"abc")`` matches the published Keccak-256 test vector.
  * secp256k1 group order check: ``N * G == point at infinity``.
  * ECDSA sign/verify round-trips correctly and is deterministic (same
    inputs -> byte-identical signature every time, per RFC 6979).

However, self-consistency is **not** the same as a security audit, and it is
**not** the same as verified wire-compatibility with Hyperliquid's actual
signing scheme:

  1. This implementation has NOT been reviewed by a cryptography expert, has
     NOT been tested against side-channel / timing attacks, and almost
     certainly leaks timing information through variable-time modular
     exponentiation/point multiplication (Python big-int math is not
     constant-time). A network attacker or co-tenant on shared infrastructure
     could potentially extract key material through timing analysis.
  2. The exact byte-level encoding Hyperliquid expects for its "phantom
     agent" / L1 action signing scheme (msgpack serialization of the action,
     the exact EIP-712 domain fields for mainnet vs. testnet, field ordering)
     could NOT be verified against the real API or the official
     ``hyperliquid-python-sdk`` in this environment (no network access, and
     ``eth_account``/the official SDK are not installed here). The
     structure implemented below follows the publicly documented shape of
     Hyperliquid's "Agent" EIP-712 struct, but has NOT been confirmed
     byte-for-byte against a real signed request/response pair.
  3. Production software MUST replace this entire module with
     ``eth_account`` (or another audited library) before signing anything
     that touches mainnet or any account holding real funds. See
     ``adapters/hyperliquid/README.md`` for the exact swap-in point
     (:class:`HyperliquidWalletAuth` in ``auth.py`` is the only caller of
     this module -- replacing its internals is a contained change).

Do not use this module to sign anything of value. It exists to make the
*shape* of the authentication integration (AuthStrategy -> SignedRequest ->
body_extra) testable end-to-end without a network dependency.
================================================================================
"""
from __future__ import annotations

import hashlib
import hmac

# --- secp256k1 domain parameters (SEC2) -------------------------------------

_P = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEFFFFFC2F
_N = 0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141
_Gx = 0x79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798

# Gy is *derived* from the curve equation y^2 = x^3 + 7 (mod p) rather than
# transcribed by hand, to avoid introducing a transcription error in a
# security-sensitive constant. p % 4 == 3 so the principal square root is
# pow(rhs, (p+1)//4, p); this picks the unique Gy with the right parity
# because secp256k1's published Gy value is the even=False (odd) root and
# we verify that below the point actually lies on the curve.
_Gy = pow((pow(_Gx, 3, _P) + 7) % _P, (_P + 1) // 4, _P)

Point = tuple[int, int] | None


def _inv_mod(a: int, m: int) -> int:
    return pow(a, -1, m)


def point_add(p1: Point, p2: Point) -> Point:
    """Add two points on secp256k1 (or double ``p1`` if ``p1 == p2``)."""
    if p1 is None:
        return p2
    if p2 is None:
        return p1
    x1, y1 = p1
    x2, y2 = p2
    if x1 == x2 and (y1 + y2) % _P == 0:
        return None  # point at infinity
    if x1 == x2 and y1 == y2:
        lam = (3 * x1 * x1) * _inv_mod(2 * y1, _P) % _P
    else:
        lam = (y2 - y1) * _inv_mod((x2 - x1) % _P, _P) % _P
    x3 = (lam * lam - x1 - x2) % _P
    y3 = (lam * (x1 - x3) - y1) % _P
    return (x3, y3)


def scalar_mult(k: int, point: Point) -> Point:
    """Double-and-add scalar multiplication. NOT constant-time."""
    result: Point = None
    addend = point
    k = k % _N if point is not None else k
    while k:
        if k & 1:
            result = point_add(result, addend)
        addend = point_add(addend, addend)
        k >>= 1
    return result


G: tuple[int, int] = (_Gx, _Gy)
assert (G[1] * G[1]) % _P == (pow(G[0], 3, _P) + 7) % _P, "G is not on secp256k1"
CURVE_ORDER = _N
CURVE_P = _P


# --- Keccak-256 (Ethereum's hash; differs from NIST SHA3-256 in padding) ----

_RC = [
    0x0000000000000001, 0x0000000000008082, 0x800000000000808A, 0x8000000080008000,
    0x000000000000808B, 0x0000000080000001, 0x8000000080008081, 0x8000000000008009,
    0x000000000000008A, 0x0000000000000088, 0x0000000080008009, 0x000000008000000A,
    0x000000008000808B, 0x800000000000008B, 0x8000000000008089, 0x8000000000008003,
    0x8000000000008002, 0x8000000000000080, 0x000000000000800A, 0x800000008000000A,
    0x8000000080008081, 0x8000000000008080, 0x0000000080000001, 0x8000000080008008,
]
_ROTC = [1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44]
_PILN = [10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1]
_MASK64 = (1 << 64) - 1


def _rol64(x: int, n: int) -> int:
    n %= 64
    x &= _MASK64
    return ((x << n) | (x >> (64 - n))) & _MASK64


def _keccak_f1600(st: list[int]) -> list[int]:
    for rnd in range(24):
        bc = [st[i] ^ st[i + 5] ^ st[i + 10] ^ st[i + 15] ^ st[i + 20] for i in range(5)]
        for i in range(5):
            t = bc[(i + 4) % 5] ^ _rol64(bc[(i + 1) % 5], 1)
            for j in range(0, 25, 5):
                st[i + j] ^= t
        t = st[1]
        for i in range(24):
            j = _PILN[i]
            bc0 = st[j]
            st[j] = _rol64(t, _ROTC[i])
            t = bc0
        for j in range(0, 25, 5):
            row = st[j:j + 5]
            for i in range(5):
                st[j + i] = (row[i] ^ ((~row[(i + 1) % 5]) & row[(i + 2) % 5])) & _MASK64
        st[0] ^= _RC[rnd]
    return st


def keccak256(data: bytes) -> bytes:
    """Ethereum-style Keccak-256 (pre-NIST padding: 0x01 ... 0x80)."""
    rate = 136  # bytes; capacity = 64 bytes for 256-bit output
    st = [0] * 25
    buf = bytearray(data)
    pad_len = rate - (len(buf) % rate)
    if pad_len == 1:
        buf.append(0x81)
    else:
        buf.append(0x01)
        buf.extend([0] * (pad_len - 2))
        buf.append(0x80)
    for off in range(0, len(buf), rate):
        block = buf[off:off + rate]
        for i in range(0, rate, 8):
            st[i // 8] ^= int.from_bytes(block[i:i + 8], "little")
        _keccak_f1600(st)
    out = bytearray()
    while len(out) < 32:
        for i in range(rate // 8):
            out += st[i].to_bytes(8, "little")
            if len(out) >= 32:
                break
        if len(out) < 32:
            _keccak_f1600(st)
    return bytes(out[:32])


# --- RFC 6979 deterministic ECDSA (HMAC-SHA256 only, as specified) ----------

def _bits2int(data: bytes, qlen_bits: int) -> int:
    x = int.from_bytes(data, "big")
    excess = len(data) * 8 - qlen_bits
    if excess > 0:
        x >>= excess
    return x


def _int2octets(x: int, rlen_bytes: int) -> bytes:
    return x.to_bytes(rlen_bytes, "big")


def _bits2octets(data: bytes, n: int, qlen_bits: int, rlen_bytes: int) -> bytes:
    z1 = _bits2int(data, qlen_bits)
    z2 = z1 - n
    if z2 < 0:
        z2 = z1
    return _int2octets(z2 % n, rlen_bytes)


def _rfc6979_k(n: int, priv: int, msg_hash: bytes) -> int:
    hashfunc = hashlib.sha256
    qlen_bits = n.bit_length()
    rlen = (qlen_bits + 7) // 8
    v = b"\x01" * hashfunc().digest_size
    k = b"\x00" * hashfunc().digest_size
    x = _int2octets(priv, rlen)
    h1_oct = _bits2octets(msg_hash, n, qlen_bits, rlen)
    k = hmac.new(k, v + b"\x00" + x + h1_oct, hashfunc).digest()
    v = hmac.new(k, v, hashfunc).digest()
    k = hmac.new(k, v + b"\x01" + x + h1_oct, hashfunc).digest()
    v = hmac.new(k, v, hashfunc).digest()
    while True:
        t = b""
        while len(t) < rlen:
            v = hmac.new(k, v, hashfunc).digest()
            t += v
        cand = _bits2int(t, qlen_bits)
        if 1 <= cand < n:
            return cand
        k = hmac.new(k, v + b"\x00", hashfunc).digest()
        v = hmac.new(k, v, hashfunc).digest()


def ecdsa_sign_recoverable(priv: int, msg_hash32: bytes) -> tuple[int, int, int]:
    """Sign a 32-byte hash, returning (r, s, recovery_id) with low-s normalization.

    This is the standard Ethereum-style recoverable ECDSA signature format
    (r, s, v where v in {0, 1}, +27 by convention in some encodings -- this
    function returns the raw 0/1 recovery id; callers decide the encoding).
    """
    if not (0 < priv < _N):
        raise ValueError("private key out of range for secp256k1")
    k = _rfc6979_k(_N, priv, msg_hash32)
    r_point = scalar_mult(k, G)
    assert r_point is not None
    r = r_point[0] % _N
    k_inv = _inv_mod(k, _N)
    z = int.from_bytes(msg_hash32, "big")
    s = (k_inv * (z + r * priv)) % _N
    recid = r_point[1] & 1
    if s > _N // 2:
        s = _N - s
        recid ^= 1
    if r_point[0] >= _N:
        recid += 2
    return r, s, recid


def ecdsa_verify(pub: tuple[int, int], msg_hash32: bytes, r: int, s: int) -> bool:
    """Self-verification helper used by tests; not used on the hot signing path."""
    if not (0 < r < _N and 0 < s < _N):
        return False
    z = int.from_bytes(msg_hash32, "big")
    w = _inv_mod(s, _N)
    u1 = (z * w) % _N
    u2 = (r * w) % _N
    point = point_add(scalar_mult(u1, G), scalar_mult(u2, pub))
    return point is not None and point[0] % _N == r


def private_key_to_address(priv: int) -> str:
    """Derive the 20-byte Ethereum address (checksum-less, lowercase hex) from a private key."""
    pub = scalar_mult(priv, G)
    assert pub is not None
    pub_bytes = pub[0].to_bytes(32, "big") + pub[1].to_bytes(32, "big")
    digest = keccak256(pub_bytes)
    return "0x" + digest[-20:].hex()


# --- Minimal EIP-712 typed-data hashing -------------------------------------
# Implements only the generic "hash a domain + a single flat struct of
# primitive fields" case, which is sufficient for Hyperliquid's documented
# phantom-agent signing scheme (an "Agent" struct with string/bytes32
# fields). It does NOT implement the full EIP-712 spec (nested structs,
# arrays, dynamic type encoding beyond string/bytes) -- extend carefully and
# re-verify against real signed payloads if a future action type needs more.

def encode_type(primary_type: str, fields: list[tuple[str, str]]) -> bytes:
    field_str = ",".join(f"{t} {n}" for n, t in fields)
    return f"{primary_type}({field_str})".encode()


def type_hash(primary_type: str, fields: list[tuple[str, str]]) -> bytes:
    return keccak256(encode_type(primary_type, fields))


def _encode_value(sol_type: str, value: object) -> bytes:
    if sol_type == "string":
        assert isinstance(value, str)
        return keccak256(value.encode())
    if sol_type == "bytes32":
        if isinstance(value, bytes):
            assert len(value) == 32
            return value
        if isinstance(value, str) and value.startswith("0x"):
            b = bytes.fromhex(value[2:].rjust(64, "0"))
            return b
        raise TypeError(f"unsupported bytes32 value: {value!r}")
    if sol_type == "address":
        addr = value.lower().replace("0x", "") if isinstance(value, str) else value
        return bytes(12) + bytes.fromhex(addr.rjust(40, "0"))  # left-padded to 32 bytes
    if sol_type == "uint256":
        assert isinstance(value, int)
        return value.to_bytes(32, "big")
    if sol_type == "bool":
        return (bytes(31) + (b"\x01" if value else b"\x00"))
    raise TypeError(f"unsupported EIP-712 field type: {sol_type}")


def hash_struct(primary_type: str, fields: list[tuple[str, str]], values: dict[str, object]) -> bytes:
    encoded = type_hash(primary_type, fields)
    for name, sol_type in fields:
        encoded += _encode_value(sol_type, values[name])
    return keccak256(encoded)


def domain_separator(name: str, version: str, chain_id: int, verifying_contract: str) -> bytes:
    domain_fields = [("name", "string"), ("version", "string"), ("chainId", "uint256"), ("verifyingContract", "address")]
    return hash_struct(
        "EIP712Domain",
        domain_fields,
        {"name": name, "version": version, "chainId": chain_id, "verifyingContract": verifying_contract},
    )


def eip712_digest(domain_sep: bytes, struct_hash: bytes) -> bytes:
    """The final digest that gets ECDSA-signed: keccak256(0x1901 || domainSeparator || structHash)."""
    return keccak256(b"\x19\x01" + domain_sep + struct_hash)
