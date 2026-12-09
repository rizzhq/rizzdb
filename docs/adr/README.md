# Architecture Decision Records

One file per decision: `NNNN-<slug>.md`, referred to as `ADR-NNNN` everywhere, created with
`scripts/records.py adr new "Title" --issue ISS-XXXX` (defaults to `status: accepted`; pass
`--proposed` for a draft; checks `origin/main` before allocating the next sequential number;
keep new ADRs concise, ~30–60 lines like [ADR-0045](0045-binaries-stay-on-the-system-allocator.md)).
See [the development process](../development-process.md#adr-lifecycle) for when to write one.

An ADR's state is its front matter: `status` (`proposed` | `accepted` → `superseded` or
`deprecated`), `created`, `superseded-by` (the whole decision replaced),
`superseded-in-part-by`, `amended-by` (other ADRs that change it), `issues` (the issues that
made or amended it) and `note` (what the fields do not say, such as a phase that amended it).
The bullets under the title are its history as written (acceptance, audit, amendments). The
body of an accepted ADR is never rewritten: a reversed decision gets a new ADR and the old one
is marked superseded; anything smaller, including a cut, is a dated entry added with
`scripts/records.py adr amend ADR-NNNN --issue ISS-XXXX` in the same commit as the change. List
them with `scripts/records.py adr list` (`--all` for superseded ones).

**Audit of 2026-11-26:** all 40 ADRs were checked against the code and later ADRs (P2 decision log
row 72). Three are current as written (ADR-0021, ADR-0028, ADR-0036), two were already
superseded (ADR-0001, ADR-0007) and 35 got an `Amendments (ADR audit, 2026-11-26)` section.
"Superseded in part" means a decision of the ADR was replaced or cut while the rest stands. Two
ADRs differ from the code with no later decision behind the difference: ADR-0009 (validity
bitmap, Arrow conversion) and ADR-0011 (a seeded deterministic executor).

**Lint tooling (2026-11-30, decision log row 136):** where an ADR says a rule is enforced by
`scripts/check-disallowed.sh`, `scripts/check_foundation_names.py` or
`scripts/check_index_gates.py`, the rule is now part of `cargo xtask check-disallowed`
(`tools/xtask`), which reads Rust tokens instead of lines. The rules are unchanged except that
test code is recognised by its `cfg` at any depth and code inside a macro's input is checked.

## Reviews

Review logs for ADRs that are not covered by a phase spec are archived in [`archive/adr-reviews/`](../archive/adr-reviews/):

- [2026-10-31: agent review of ADR-0001–ADR-0011](../archive/adr-reviews/2026-10-31-agent-review-0001-0011.md)
- [2026-10-31: agent review of ADR-0001–ADR-0012, round 2](../archive/adr-reviews/2026-10-31-agent-review-0001-0012-round2.md)
- [2026-11-02: agent review of ADR-0013–ADR-0021](../archive/adr-reviews/2026-11-02-agent-review-0013-0021.md)
