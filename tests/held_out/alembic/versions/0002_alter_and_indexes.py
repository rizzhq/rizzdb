"""Alter members table, add ON DELETE SET DEFAULT FK, CHECK, partial & expression indexes, comments.

Revision ID: 0002_alter_and_indexes
Revises: 0001_initial
Create Date: 2026-12-31 00:01:00
"""

from __future__ import annotations

import sqlalchemy as sa
from alembic import op

revision = "0002_alter_and_indexes"
down_revision = "0001_initial"
branch_labels = None
depends_on = None


def upgrade() -> None:
    op.add_column("members", sa.Column("note", sa.Text(), nullable=False, server_default=sa.text("''")))
    op.alter_column("members", "role", server_default=sa.text("'viewer'"))
    op.add_column(
        "members",
        sa.Column("backup_tenant_id", sa.BigInteger(), nullable=False, server_default=sa.text("0")),
    )
    op.create_foreign_key(
        "fk_members_backup",
        "members",
        "tenants",
        ["backup_tenant_id"],
        ["id"],
        ondelete="SET DEFAULT",
    )
    op.create_check_constraint(
        "ck_members_role",
        "members",
        "role IN ('owner', 'member', 'viewer')",
    )
    op.create_index(
        "uq_members_active_email",
        "members",
        ["tenant_id", sa.text("lower(email)")],
        unique=True,
        postgresql_where=sa.text("deleted_at IS NULL"),
    )
    op.create_index(
        "ix_tenants_lower_slug",
        "tenants",
        [sa.text("lower(slug)")],
        unique=False,
    )
    op.execute(sa.text("COMMENT ON INDEX uq_members_active_email IS 'Active member email uniqueness'"))


def downgrade() -> None:
    op.drop_index("ix_tenants_lower_slug", table_name="tenants")
    op.drop_index("uq_members_active_email", table_name="members")
    op.drop_constraint("ck_members_role", "members", type_="check")
    op.drop_constraint("fk_members_backup", "members", type_="foreignkey")
    op.drop_column("members", "backup_tenant_id")
    op.alter_column("members", "role", server_default=sa.text("'member'"))
    op.drop_column("members", "note")
