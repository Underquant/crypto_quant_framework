"""add web_dashboard_audit_log table

Revision ID: 0002
Revises: 0001
Create Date: 2026-12-22
"""
from __future__ import annotations

from collections.abc import Sequence

import sqlalchemy as sa
from alembic import op

revision: str = "0002"
down_revision: str | None = "0001"
branch_labels: Sequence[str] | str | None = None
depends_on: Sequence[str] | str | None = None


def upgrade() -> None:
    op.create_table(
        "web_dashboard_audit_log",
        sa.Column("id", sa.Integer(), primary_key=True, autoincrement=True),
        sa.Column("timestamp_ms", sa.BigInteger(), nullable=False),
        sa.Column("request_id", sa.String(64), nullable=False),
        sa.Column("actor", sa.String(128), nullable=False),
        sa.Column("action_type", sa.String(32), nullable=False),
        sa.Column("step", sa.String(32), nullable=False),
        sa.Column("request_json", sa.JSON(), nullable=False),
        sa.Column("risk_result_json", sa.JSON(), nullable=True),
        sa.Column("execution_result_json", sa.JSON(), nullable=True),
    )
    op.create_index("ix_web_dashboard_audit_log_timestamp_ms", "web_dashboard_audit_log", ["timestamp_ms"])
    op.create_index("ix_web_dashboard_audit_log_request_id", "web_dashboard_audit_log", ["request_id"])
    op.create_index("ix_web_dashboard_audit_log_action_type", "web_dashboard_audit_log", ["action_type"])


def downgrade() -> None:
    op.drop_table("web_dashboard_audit_log")
