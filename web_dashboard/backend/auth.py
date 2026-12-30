"""API authentication for every ``/api/dashboard`` endpoint.

Clients must send ``Authorization: Bearer <token>`` matching the
``DASHBOARD_API_TOKEN`` environment variable (constant-time comparison). Fails
closed: if ``DASHBOARD_API_TOKEN`` is unset/empty, every request is refused
with 503 rather than served unauthenticated.

The audit-log ``actor`` is taken from the authenticated identity
(``DASHBOARD_ACTOR``, default ``"api-token"``), never from the request body.
Both variables are read per request so rotating them needs no code change.
"""
from __future__ import annotations

import hmac
import os

from fastapi import Header, HTTPException, status

DEFAULT_ACTOR = "api-token"


def require_api_token(authorization: str | None = Header(default=None)) -> str:
    expected = os.environ.get("DASHBOARD_API_TOKEN", "")
    if not expected:
        raise HTTPException(
            status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
            detail="Dashboard API disabled: DASHBOARD_API_TOKEN is not configured.",
        )
    scheme, _, presented = (authorization or "").partition(" ")
    if scheme.lower() != "bearer" or not hmac.compare_digest(
        presented.strip().encode("utf-8"), expected.encode("utf-8")
    ):
        raise HTTPException(
            status_code=status.HTTP_401_UNAUTHORIZED,
            detail="Missing or invalid bearer token.",
            headers={"WWW-Authenticate": "Bearer"},
        )
    return os.environ.get("DASHBOARD_ACTOR") or DEFAULT_ACTOR
