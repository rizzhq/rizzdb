"""Frozen SQLAlchemy target metadata for the Alembic held-out migration suite."""

from __future__ import annotations

import sqlalchemy as sa
from sqlalchemy.dialects import postgresql

metadata = sa.MetaData()

account_status = postgresql.ENUM(
    "draft",
    "active",
    "archived",
    name="account_status",
    create_type=False,
)

tenants = sa.Table(
    "tenants",
    metadata,
    sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=False),
    sa.Column("slug", sa.Text(), nullable=False, unique=True),
    sa.Column("status", account_status, nullable=False),
    sa.Column("settings", postgresql.JSONB(), nullable=False),
    sa.Column("created_at", sa.DateTime(timezone=True), nullable=False),
    comment="Multi-tenant organization registry",
)

sa.Index("ix_tenants_lower_slug", sa.func.lower(tenants.c.slug))

members = sa.Table(
    "members",
    metadata,
    sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=False),
    sa.Column(
        "tenant_id",
        sa.BigInteger(),
        sa.ForeignKey("tenants.id", name="fk_members_tenant", ondelete="CASCADE"),
        nullable=False,
    ),
    sa.Column("email", sa.Text(), nullable=False, comment="Primary member email"),
    sa.Column("role", sa.Text(), nullable=False, server_default=sa.text("'viewer'")),
    sa.Column("deleted_at", sa.DateTime(timezone=True), nullable=True),
    sa.Column("note", sa.Text(), nullable=False, server_default=sa.text("''")),
    sa.Column(
        "backup_tenant_id",
        sa.BigInteger(),
        sa.ForeignKey("tenants.id", name="fk_members_backup", ondelete="SET DEFAULT"),
        nullable=False,
        server_default=sa.text("0"),
    ),
    sa.Column("bio", sa.Text(), nullable=True),
    sa.CheckConstraint("length(email) > 3", name="ck_members_email_len"),
    sa.CheckConstraint("role IN ('owner', 'member', 'viewer')", name="ck_members_role"),
)

sa.Index(
    "uq_members_active_email",
    members.c.tenant_id,
    sa.func.lower(members.c.email),
    unique=True,
    postgresql_where=members.c.deleted_at.is_(None),
)

audit_logs = sa.Table(
    "audit_logs",
    metadata,
    sa.Column("id", sa.BigInteger(), primary_key=True, autoincrement=False),
    sa.Column(
        "tenant_id",
        sa.BigInteger(),
        sa.ForeignKey("tenants.id", name="fk_audit_tenant", ondelete="CASCADE"),
        nullable=False,
    ),
    sa.Column("action", sa.Text(), nullable=False),
    sa.Column("payload", postgresql.JSONB(), nullable=False),
    sa.Column("created_at", sa.DateTime(timezone=True), nullable=False),
)
