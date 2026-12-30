"""Unified timestamp handling.

All timestamps in this framework are stored as timezone-aware UTC
``datetime`` objects internally, and as integer milliseconds-since-epoch
("epoch ms") at the wire/storage boundary. Exchange adapters MUST convert
their native timestamp representation (seconds, ms, ns, ISO strings, ...)
into :class:`Timestamp` as the very first step after receiving data, so
that every other layer of the framework only ever sees one consistent
representation.
"""
from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone


@dataclass(frozen=True, slots=True)
class Timestamp:
    """A UTC instant, canonically represented as epoch milliseconds.

    Use :meth:`now`, :meth:`from_ms`, :meth:`from_seconds`, or
    :meth:`from_datetime` to construct one — never build epoch_ms by hand
    from an exchange payload without going through one of these, so unit
    mistakes (s vs ms vs ns) are caught in one place.
    """

    epoch_ms: int

    @staticmethod
    def now() -> "Timestamp":
        return Timestamp(epoch_ms=int(datetime.now(tz=timezone.utc).timestamp() * 1000))

    @staticmethod
    def from_ms(epoch_ms: int) -> "Timestamp":
        return Timestamp(epoch_ms=int(epoch_ms))

    @staticmethod
    def from_seconds(epoch_s: float) -> "Timestamp":
        return Timestamp(epoch_ms=int(round(epoch_s * 1000)))

    @staticmethod
    def from_datetime(dt: datetime) -> "Timestamp":
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=timezone.utc)
        return Timestamp(epoch_ms=int(dt.astimezone(timezone.utc).timestamp() * 1000))

    def to_datetime(self) -> datetime:
        return datetime.fromtimestamp(self.epoch_ms / 1000, tz=timezone.utc)

    def to_seconds(self) -> float:
        return self.epoch_ms / 1000

    def __lt__(self, other: "Timestamp") -> bool:
        return self.epoch_ms < other.epoch_ms

    def __le__(self, other: "Timestamp") -> bool:
        return self.epoch_ms <= other.epoch_ms
