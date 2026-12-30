"""Short-lived, HMAC-signed preview->confirm tokens.

This is the mechanism that makes "预览-确认两步" an actual security
boundary rather than a UI convention a client could skip: ``confirm``
endpoints MUST call :func:`verify_token` and MUST reject any request that
doesn't carry a token this module issued, for this exact action, whose
payload hash matches what is being confirmed, and that has not expired or
already been consumed. Without all four of those, "confirm" would just be
a second route that accepts the same free-form input "preview" does,
which is exactly the bypass the product boundary forbids.

Pure standard library (hmac/hashlib/json/time/secrets) -- no dependency on
fastapi, sqlalchemy, or any project-specific model, so this module's
behavior can be (and is, in tests/web_dashboard/test_security_tokens.py)
unit-tested directly.
"""
from __future__ import annotations

import hashlib
import hmac
import json
import secrets
import time
from dataclasses import dataclass
from typing import Any

_SEPARATOR = "."


class TokenError(Exception):
    """Raised by :func:`verify_token` for any invalid/expired/mismatched/replayed token."""


@dataclass(frozen=True)
class IssuedToken:
    token: str
    expires_at: float


def _payload_hash(action: str, payload: dict[str, Any]) -> str:
    """Stable hash of the action + payload, order-independent for dict keys."""
    canonical = json.dumps(payload, sort_keys=True, separators=(",", ":"), default=str)
    return hashlib.sha256(f"{action}:{canonical}".encode("utf-8")).hexdigest()


def issue_token(
    secret: bytes,
    *,
    action: str,
    payload: dict[str, Any],
    ttl_seconds: int,
    nonce: str | None = None,
) -> IssuedToken:
    """Issue a token binding ``action`` + ``payload`` + an expiry + a single-use nonce.

    The returned token string is self-contained (nonce/expiry/action/payload
    hash + signature, base-free plain text joined by '.') so verification
    needs no server-side lookup to check the signature -- but callers that
    want single-use enforcement (the dashboard does, via
    ``web_dashboard/backend/db.py``'s ``consume_preview_token``) must still
    track consumed nonces themselves; this module only proves the token
    wasn't forged or altered and hasn't expired.
    """
    nonce = nonce or secrets.token_hex(16)
    expires_at = time.time() + ttl_seconds
    expires_at_ms = int(round(expires_at * 1000))
    phash = _payload_hash(action, payload)
    message = _SEPARATOR.join([action, phash, nonce, str(expires_at_ms)])
    signature = hmac.new(secret, message.encode("utf-8"), hashlib.sha256).hexdigest()
    token = _SEPARATOR.join([message, signature])
    return IssuedToken(token=token, expires_at=expires_at)


def verify_token(
    secret: bytes,
    token: str,
    *,
    action: str,
    payload: dict[str, Any],
    now: float | None = None,
) -> str:
    """Verify ``token`` was issued by :func:`issue_token` for this exact ``action``+``payload``.

    Returns the token's nonce on success (the caller should then check it
    against its own consumed-nonce store and reject a replay). Raises
    :class:`TokenError` with a human-readable reason on any failure --
    wrong signature, expired, wrong action, or payload that doesn't match
    what was actually previewed.
    """
    now = now if now is not None else time.time()
    parts = token.split(_SEPARATOR)
    if len(parts) != 5:
        raise TokenError("token 格式不合法")
    token_action, phash, nonce, expires_at_ms_str, signature = parts
    message = _SEPARATOR.join([token_action, phash, nonce, expires_at_ms_str])
    expected_signature = hmac.new(secret, message.encode("utf-8"), hashlib.sha256).hexdigest()
    if not hmac.compare_digest(signature, expected_signature):
        raise TokenError("token 签名校验失败（可能被篡改或使用了错误的密钥）")
    if token_action != action:
        raise TokenError(f"token 签发时的操作类型为 {token_action!r}，与当前请求的 {action!r} 不一致")
    try:
        expires_at_ms = int(expires_at_ms_str)
    except ValueError as exc:
        raise TokenError("token 过期时间字段不合法") from exc
    if now * 1000 > expires_at_ms:
        raise TokenError("token 已过期，请重新发起预览（preview）")
    expected_hash = _payload_hash(action, payload)
    if not hmac.compare_digest(phash, expected_hash):
        raise TokenError("confirm 提交的内容与 preview 时不一致，拒绝执行（防止绕过预览步骤直接提交不同的请求）")
    return nonce
