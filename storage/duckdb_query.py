"""DuckDB-backed query layer over the Parquet market-data store.

DuckDB reads the Parquet partitions directly (no separate ingestion
step) and is used for analytical/time-window queries and joins across
multiple logical tables (e.g. candles joined with funding events).
Hive-style partition columns (``exchange=``, ``symbol=``, ``date=``) are
exposed as real columns automatically by DuckDB's ``read_parquet(...,
hive_partitioning=true)``.
"""
from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path

import duckdb


@dataclass
class DuckDBQueryEngine:
    """Thin wrapper around a DuckDB connection for querying partitioned Parquet data."""

    database: str = ":memory:"

    def __post_init__(self) -> None:
        self._conn = duckdb.connect(self.database)

    def query_time_window(
        self,
        glob_pattern: str,
        start_ms: int,
        end_ms: int,
        *,
        timestamp_column: str = "timestamp_ms",
    ) -> list[dict[str, object]]:
        """Return all rows in ``[start_ms, end_ms)`` from the Parquet files matched by ``glob_pattern``."""
        sql = f"""
            SELECT *
            FROM read_parquet(?, hive_partitioning=true)
            WHERE {timestamp_column} >= ? AND {timestamp_column} < ?
            ORDER BY {timestamp_column}
        """
        rows = self._conn.execute(sql, [glob_pattern, start_ms, end_ms]).fetchall()
        columns = [d[0] for d in self._conn.description]
        return [dict(zip(columns, row)) for row in rows]

    def join_time_window(
        self,
        left_glob: str,
        right_glob: str,
        start_ms: int,
        end_ms: int,
        *,
        join_on: str = "timestamp_ms",
        timestamp_column: str = "timestamp_ms",
    ) -> list[dict[str, object]]:
        """Join two partitioned Parquet sources on ``join_on`` within a time window."""
        sql = f"""
            SELECT *
            FROM read_parquet(?, hive_partitioning=true) AS left_tbl
            JOIN read_parquet(?, hive_partitioning=true) AS right_tbl
            USING ({join_on})
            WHERE left_tbl.{timestamp_column} >= ? AND left_tbl.{timestamp_column} < ?
            ORDER BY left_tbl.{timestamp_column}
        """
        rows = self._conn.execute(sql, [left_glob, right_glob, start_ms, end_ms]).fetchall()
        columns = [d[0] for d in self._conn.description]
        return [dict(zip(columns, row)) for row in rows]

    def sql(self, query: str, params: list[object] | None = None) -> list[dict[str, object]]:
        """Escape hatch for arbitrary ad-hoc SQL against the DuckDB connection."""
        rows = self._conn.execute(query, params or []).fetchall()
        columns = [d[0] for d in self._conn.description]
        return [dict(zip(columns, row)) for row in rows]

    def close(self) -> None:
        self._conn.close()
