---
id: MS-0035
title: "Real-world application workloads: analytics and search stacks on one engine"
status: planned
created: 2026-12-14
---

# MS-0035 — Real-world application workloads: analytics and search stacks on one engine

## Goal

Prove the positioning ("one engine instead of PostgreSQL + ClickHouse / Elasticsearch + CDC") on
workloads taken from real open-source applications that run exactly that split stack today,
instead of on workloads written for RizzDB. For each chosen application, reproduce its schema,
data shape and query shapes in plain PostgreSQL SQL, run the same data and queries on RizzDB and
on the reference databases it replaces ([references](../references.md)), and record where RizzDB
wins, loses, or lacks a feature. Gaps become ordinary engine issues; nothing in the engine is
specific to one application ([Measurements](../development-process.md#measurements)).

Candidates, in the order proposed (the user picks the set at activation):

- **Plausible Analytics** (PostgreSQL + ClickHouse): small web-analytics schema (`events`,
  `sessions` with collapsing updates); breakdowns, top pages, funnels over a time range. The
  cheapest first workload.
- **PostHog** (PostgreSQL + ClickHouse + Kafka + Redis): `events` with JSON `properties` and
  `person_properties`, `persons` and `person_distinct_id`; trends, property breakdowns, funnels,
  retention, cohort filters, and person merges that must become visible to analytics in the same
  transaction (today Kafka + `ReplacingMergeTree`, eventually consistent).
- **Langfuse** (PostgreSQL + ClickHouse + Redis + S3): LLM traces, observations and scores that are
  inserted and then updated; tests update-heavy ingest next to dashboard aggregates.
- **Mastodon** (PostgreSQL + Redis + Elasticsearch/OpenSearch): OLTP timelines plus full-text
  search over statuses and accounts; tests the search side instead of the analytics side.
- **ClickBench** (`hits`, web analytics): not an application, but the public baseline the
  analytics side is compared on, with published ClickHouse and DuckDB figures.

Out of scope as whole applications: running an application's own test suite or ORM against
`rizzdb-server` (PostHog alone uses `SELECT ... FOR UPDATE` and advisory locks, which are
non-goals), ClickHouse dialect features (`argMax`, `windowFunnel`, Kafka engines), and very large
stacks (Sentry, GitLab) that add setup cost without new query shapes.

Depends on `MS-0034` (PostgreSQL behaviour parity), `MS-0023` (window functions, views,
`FULL JOIN`, `UUID`, `TIMESTAMPTZ` / `ISS-6bgk`), `MS-0010` (parallel analytical execution), and
`MS-0024` (hosted-server ops & deployment). Exit criteria and a protocol are set with the user
before it becomes active.
