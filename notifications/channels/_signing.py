"""Shared helpers for the Feishu/DingTalk custom-bot channels: HMAC-SHA256 signing
and webhook-URL redaction (the bot token lives in the URL, so a URL must never be
logged verbatim)."""
from __future__ import annotations

import base64
import hashlib
import hmac
import re

_URL_SECRET_RE = re.compile(r"(access_token=|/hook/)[^&/?#]+")
_URL_SIGN_RE = re.compile(r"(sign=)[^&#]+")


def hmac_sha256_b64(key: bytes, msg: bytes) -> str:
    return base64.b64encode(hmac.new(key, msg, digestmod=hashlib.sha256).digest()).decode("utf-8")


def redact_webhook_url(url: str) -> str:
    """``https://oapi.dingtalk.com/robot/send?access_token=abc&sign=x`` ->
    ``https://oapi.dingtalk.com/robot/send?access_token=***&sign=***``; Feishu's
    ``.../bot/v2/hook/<token>`` -> ``.../bot/v2/hook/***``."""
    return _URL_SIGN_RE.sub(r"\1***", _URL_SECRET_RE.sub(r"\1***", url))
