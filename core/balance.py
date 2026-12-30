"""Account balance model."""
from __future__ import annotations

from dataclasses import dataclass
from decimal import Decimal

from core.timestamp import Timestamp


@dataclass(frozen=True, slots=True)
class Balance:
    """Balance of one asset in one account (spot wallet or margin/perp wallet)."""

    asset: str
    free: Decimal
    locked: Decimal
    updated_at: Timestamp

    @property
    def total(self) -> Decimal:
        return self.free + self.locked
