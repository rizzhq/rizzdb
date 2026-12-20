---
id: ISS-0k9k
title: "LIMIT stops a primary-key range scan early"
status: planned
priority: P2
milestone: MS-0010
depends: []
created: 2026-12-14
---

# ISS-0k9k — LIMIT stops a primary-key range scan early

## Goal

`SELECT id FROM items WHERE id > 100 LIMIT 10` on a 50,000-row table takes about 3 ms, the same
as reading the whole key range: the `LIMIT` does not stop the primary-key range scan, so the
query reads every row above the bound and then keeps ten. The same holds through a derived
table or `WITH` item that flattens into such a statement. A scan with no `ORDER BY`, or
ordered by the key, can stop after `OFFSET + LIMIT` rows.

Done when a `LIMIT` (with or without `OFFSET`) over a key-ordered range scan with no other
blocking operator stops the scan after the rows it needs, checked by a test that counts rows
read and by a timing that no longer grows with the range.
