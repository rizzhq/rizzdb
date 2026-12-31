"""Initial tenants, members, and account_status enum schema.

Revision ID: 0001_initial
Revises:
Create Date: 2026-12-31 00:00:00
"""

from __future__ import annotations

import sqlalchemy as sa
from alembic import op
from sqlalchemy.dialects import postgresql

revision = "0001_initial"
down_revision = None
branch_labels = None
depends_on = None


def upgrade() -> None:
    account_status = postgresql.ENUM("draft", "active", "archived", name="account_status")
    account_status.create(op.get_bind(), checkfirst=False)

    op.create_table(
        "tenants",
        sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=False),
        sa.Column("slug", sa.Text(), nullable=False, unique=True),
        sa.Column(
            "status",
            postgresql.ENUM("draft", "active", "archived", name="account_status", create_type=False),
            nullable=False,
        ),
        sa.Column("settings", postgresql.JSONB(), nullable=False),
        sa.Column("created_at", sa.DateTime(timezone=True), nullable=False),
        comment="Multi-tenant organization registry",
    )

    op.create_table(
        "members",
        sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=False),
        sa.Column(
            "tenant_id",
            sa.BigInteger(),
            sa.ForeignKey("tenants.id", name="fk_members_tenant", ondelete="CASCADE"),
            nullable=False,
        ),
        sa.Column("email", sa.Text(), nullable=False, comment="Primary member email"),
        sa.Column("role", sa.Text(), nullable=False, server_default=sa.text("'member'")),
        sa.Column("deleted_at", sa.DateTime(timezone=True), nullable=True),
        sa.CheckConstraint("length(email) > 3", name="ck_members_email_len"),
    )


def downgrade() -> None:
    op.drop_table("members")
    op.drop_table("tenants")
    postgresql.ENUM(name="account_status").drop(op.get_bind(), checkfirst=False)
