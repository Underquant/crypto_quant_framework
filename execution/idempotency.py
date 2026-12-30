"""Deterministic client_order_id generation for idempotent order submission."""
from __future__ import annotations

import hashlib
import uuid

from execution.interfaces import IdempotencyKeyGenerator
from strategy.interfaces import OrderIntent

_MAX_LEN = 64  # storage.sqlite_models.OrderRecord.client_order_id is String(64); stay well under it.
_PREFIX = "exec-"


class DeterministicIdempotencyKeyGenerator(IdempotencyKeyGenerator):
    """Derives a stable client_order_id from an OrderIntent plus a caller-supplied decision_id.

    Why a ``decision_id`` is required for true idempotency
    --------------------------------------------------------
    ``OrderIntent`` itself carries no timestamp or decision marker -- two calls to
    :meth:`generate` with equal ``OrderIntent`` field values but representing
    *different* strategy decisions (e.g. the same signal firing again an hour later)
    are, by field values alone, indistinguishable from a *retry* of the same decision.
    The caller is responsible for supplying a ``decision_id`` that is stable across
    retries of the *same* decision and changes for a *new* decision -- e.g.
    ``f"{strategy_run_id}:{symbol.canonical}:{side}"`` for a scheduled rebalance pass,
    or a dashboard ``request_id`` for a manual one. ``execution.order_executor`` always
    reuses the one client_order_id it generated for the whole lifetime of one
    ``execute()`` call (including its internal retries), so within a single call this
    matters only for *cross-process-restart* retries (the dashboard/strategy glue code
    calling ``execute()`` again after a crash, with the "same" logical decision).

    If ``decision_id`` is omitted, this falls back to a random id -- this provides NO
    cross-call idempotency at all (every call gets a fresh id, so retrying blind after a
    crash cannot be deduplicated against a prior attempt by this class) and must only be
    used when the caller has its own, separate idempotency mechanism, or is a one-shot
    manual/test call that genuinely does not need one. This is flagged here, loudly, and
    again in ``execution/README.md``, because silently defaulting to code that *looks*
    idempotent but is not is exactly the kind of mistake this module exists to prevent.
    """

    def generate(self, intent: OrderIntent, *, decision_id: str | None = None) -> str:
        if decision_id is None:
            return f"{_PREFIX}novel-{uuid.uuid4().hex[:24]}"
        fingerprint = "|".join(
            [
                decision_id,
                intent.symbol.canonical,
                intent.side.value,
                intent.order_type.value,
                str(intent.quantity),
                str(intent.price) if intent.price is not None else "",
                intent.time_in_force.value,
                str(intent.reduce_only),
            ]
        )
        digest = hashlib.sha256(fingerprint.encode("utf-8")).hexdigest()[:24]
        key = f"{_PREFIX}{digest}"
        assert len(key) <= _MAX_LEN  # guard against a future prefix change silently overflowing the DB column
        return key
