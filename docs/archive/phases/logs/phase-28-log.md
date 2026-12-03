# Phase 28 log

Spec: [phase-28-process-and-tooling.md](../phase-28-process-and-tooling.md). Every claim here
rests on **local checks only** until GitHub Actions starts jobs again (item 7).

## Implementation notes

- **2026-11-26, environment.** `cargo-nextest 0.9.152` and the 16 repositories of `refs/` were
  present at session start (the setup script of row 68 works). Actions refused run
  `45814372360` for billing. Baseline on `9b9f1c0`: clippy clean, `ci` profile 1 274 passed,
  57 skipped, 138 s on the 4-vCPU session host.
- **2026-11-26, measured before approval.** The loom build lists 99 lib tests; the filter
  `loom` selects 49 (43 loom, 6 `bloom::tests::*`). The loom build has 16 warnings (14 in
  `rizzdb-txn`, 2 in `rizzdb-lsm`). `cargo clippy --release -D warnings` fails in `rizzdb-lsm`
  (variant `Unaccounted` never constructed); later crates not reached.
- **2026-11-26, shellcheck.** Not installed; installing it (`pip install shellcheck-py`) was
  refused by the session's permission classifier, for the reviewer and for the coordinator.
  Not worked around: the script lint runs without it locally and says so (spec, Lints).
- **2026-11-26, item 1 (local checks only).** Commits `411992c`, `910bbdc`, `2da8684`.
  - *Loom.* The loom build had 15 distinct warnings (14 in `rizzdb-txn`, 1 in `rizzdb-lsm`,
    reported twice: lib and lib test; the "16" above counted that duplicate). Fixes, each by
    the narrowest `cfg`: test helpers used only by non-loom tests from `cfg(test)` to
    `cfg(all(test, not(loom)))` (`Session::inner`, `collect_key_range`,
    `CloseState::{outermost_entries, held_here}`, `exact_root`, `IndexBuild::for_tests`,
    `LsmAuthority::{freeze, multi_get_per_key}`, `Candidates::contains`); `RefAuthority::def`
    `cfg(not(loom))` inside its `cfg(test)` impl (the impl's `apply_rows` is used by loom
    tests); the five existing `cfg_attr(not(test), allow(dead_code))` in `index.rs` widened to
    `any(not(test), loom)` (no new `allow`); `reset_rollover` `cfg(not(loom))` (its two callers
    are); `ChunkMode::Unaccounted` and its match arm `cfg(debug_assertions)` (the only
    constructor is); `gi` in `colscan.rs` `cfg(debug_assertions)`; `violation`'s `name` joins
    the existing `let _ = op` of release builds. `lsm::publish::loom` renamed `loom_tests`.
    The command of the spec passes with `-D warnings`: **43 passed** (2 + 1 + 40 in the three
    crates' lib test binaries), 8.5 s; the loom build lists 99 lib tests, of which `loom_`
    selects 43, none `bloom`. Selected, by module (count): `build::loom_flag` 2,
    `catalog::loom_tests` 5, `close::loom_tests` 2, `handover::loom_tests` 2,
    `index::loom_tests` 4, `keylog::loom_tests` 1, `loom_read_guard` 1,
    `loom_read_guard::index` 1, `lsm::publish::loom_tests` 12, `pipeline::loom_tests` 3,
    `registry::loom_tests` 2, `storage::loom_tests` 2, `synchronous::loom_tests` 2,
    `txn::loom_tests` 2, `view::loom_tests` 2.
  - *Loom-name rule.* `check-disallowed.sh` gains it (`loom_names`, fixture
    `tests/fixtures/loom/names.rs`): fixture 4/4 flagged, 142 files of `crates/*/src` clean.
  - *Release clippy.* `cargo clippy --workspace --all-targets --release -- -D warnings`
    passes after three fixes: the `Unaccounted` variant above; `block_charge.rs`'s
    `chunk_charge_matches_its_allocation` calls the debug-only `read_chunk_unaccounted`, so the
    test is `cfg(debug_assertions)` (it never compiled in release); `row_groups.rs` imports
    `Close` and `GroupBounds` for a debug-only test, moved into that test. No later crate had
    a finding.
  - *Doctest.* `rizzdb-query`'s crate example runs on `SimVfs` (create, table, three rows in
    one commit, a filtered `SUM` grouped by category, drop, `Engine::open` on the same
    `SimVfs`, the same answer). `rizzdb-log` was already a dev-dependency. `cargo test --doc
    --workspace`: 1 passed (the only doctest). `RUSTDOCFLAGS="-D warnings" cargo doc
    --workspace --no-deps` passes.
  - *`Engine::open`.* The doc now lists what the function and the recovery it calls refuse;
    the old sentence was stale, not the code: an LSM component is opened under
    `RowStorage::Lsm` and refused (`Unsupported`) only under `RowStorage::Reference`
    (`open_authority`); the full-state-only refusal of `FullStateTarget::open` in `rizzdb-log`
    is not on `Engine::open`'s path. No code defect, no decision-log row.
  - *Python cache* removed, `__pycache__/` ignored. `AGENTS.md`, `development-process.md`
    (full tier names release clippy and loom warning-free; script lint when `scripts/`
    changes) and `ci.yml` (`full`: release clippy step; loom `loom_` and `-D warnings`)
    changed; `ci.yml` parses as YAML (PyYAML). Per-push checks: fmt, clippy, lint script,
    `ci` profile 1 274 passed, 57 skipped.
  - *Commit note.* `411992c` carries the file move of `publish/loom.rs` without the `mod`
    rename (staged earlier by `git mv`), so the loom build of that one commit does not
    compile; `2da8684` completes it. History not rewritten.
  - Lines: `crates/` production code 22 changed lines (attributes and one binding), doc
    comment +15/−5; tests: doctest +50/−5, test files +3/−2; shell 39, fixture 19.
- **2026-11-26, item 2 (local checks only; shellcheck not run).** Commits `cdd0fc2`,
  `2cd4d15`.
  - *Slot fixture.* `tests/fixtures/slot/reads.rs`: 4 `// VIOLATION:` lines (no marker; the
    line two after a marker; the line after a marker that sat on a read; a chain split by
    rustfmt) and the allowed forms (marker on the line, on the line before, `Row::slot`, a
    `#[cfg(test)]` module and the rest of the file after it). The slot check is the function
    `slot_reads`; `check-disallowed.sh` reports `slot reads ok (59 files; fixture: 4/4
    flagged)`. Hit counts of every fixture now: disallowed 27/27, slot 4/4, probe 8/8,
    dispatch 18/18, removed identifiers 18/18, loom names 4/4.
  - *Scratch-copy proof.* In a copy of the tracked `scripts/`, `crates/`, `tests/` and the
    root manifests (scratch directory, not the repository), the line `// slot: the marker on
    the line before allows the read` was deleted from the fixture: `check-disallowed.sh`
    exited 1 with "the slot check reported 5 fixture lines (4 marked), expected the 4" and
    named the unmarked read.
  - *`check-scripts.sh`.* `bash -n` on 4 scripts (5 with the campaign script, 8 after
    item 4), `ruff check --no-cache` and `py_compile` (`PYTHONPYCACHEPREFIX` in a temporary
    directory; nothing is written beside `main.py`) on 1 Python file. Missing `shellcheck`
    without the skip variable: exit 1, "'shellcheck' is not installed (install: pip install
    ruff shellcheck-py)". With `CHECK_SCRIPTS_SKIP_SHELLCHECK=1`: passes, last line
    `shellcheck: SKIPPED`. Failure paths checked in a scratch copy: a `bash -n` syntax error
    and a ruff `F841` each make it exit 1 (still ending `shellcheck: SKIPPED`).
  - *ruff findings* (ruff 0.16.9, its default rule set, no configuration file): 2 in the
    gateway, `DTZ011` (`datetime.date.today()`) and `DTZ003` (`datetime.utcnow()`); neither is
    a Phase 30b defect, both fixed (`datetime.now(timezone.utc)`; the stored launch line is
    byte-for-byte the same format; the launch day was the service's local day, and nothing in
    the service or its build sets `TZ`, so it was UTC already). No `# noqa` and no disable
    line added. `bash -n` found nothing. The gateway change is not deployed by this item.
  - *Workflow.* `.github/workflows/scripts.yml` (push to `main` on `scripts/**` and itself,
    `workflow_dispatch`; `pip install ruff`, then the script) parses as YAML (PyYAML).
  - Lines: shell 81 (`check-scripts.sh`) + 34/−15 (`check-disallowed.sh`), YAML 25, Python
    3/−3; fixture 31.
- **2026-11-26, item 3 (local checks only; shellcheck not run).** Commit `5e4834c`.
  - *Flags* from `crates/rizzdb-bench/src/main.rs` (`crash`) and Phase 26 notes 35 and 63:
    `rizzdb-experiment crash --storage reference|lsm|column --seed N --async-percent 0|50
    --rows 300 --iterations 2`; the backup stream is on unless `--no-backups`, so no flag.
  - *The run.* `scripts/crash-campaign.sh 2800` on the 4-vCPU session host, binary built from
    `8bd6dcb` (the script itself not yet committed; no change under `crates/`); the
    manifest and verification downloads of item 4 ran beside it (network, little CPU).
    `summary.txt`, verbatim:

    ```text
    crash campaign: seeds 2800-2849 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on
    binary: rizzdb-experiment, profile release-checked, commit 8bd6dcb161d957a02a098828d4b53e15abc95001
    runs: 300, passed: 300, failed: 0, elapsed: 496 s
    ```

    301 files in the output directory (300 run outputs and the summary). Backup counters
    summed over the 300 outputs: 1 975 backups started, 1 395 restored, 580 refused. No
    failure, so no decision-log row.
  - *Workflow.* `.github/workflows/crash-campaign.yml` (`workflow_dispatch`, input
    `first_seed`, `timeout-minutes: 60`, `upload-artifact` with `if: always()`) parses as YAML
    (PyYAML); not run (Actions billing, item 7).
  - Lines: shell 76, YAML 34.
- **2026-11-26, item 4 (local checks only; shellcheck not run).** Commits `86e25a3`
  (scripts, `.gitignore`, `bench-gcp.md`), `56b9166` (`runs.tsv`), `e6cafb5` (the absent
  file to `local/`), `e6efc06` (the pure deletion), `10b4e19` (`docs/experiments/README.md`).
  - *Gateway.* Sequential requests through the session's proxy (no key handling in the
    scripts); no 401/403 and no retry was needed. `GET /runs` lists 74 runs; `docs/experiments/raw/`
    had 71 run directories, and the 3 never in git are `20261114-smoke1`, `gw-test-1`,
    `p25-post-4`.
  - *`manifest.sh`*: 74 runs, **1 196 files**, 5 min 1 s; `docs/experiments/runs.tsv` has
    1 196 lines (74 distinct runs). It was written to the scratch directory and copied into
    the repository minutes later, with the gateway still listing the same 74 runs. Cross-check:
    the SHA-256 of each of the 1 126 equal local files is on its line of `runs.tsv`.
  - *`verify-raw.sh`* (4 min 52 s): **compared 1 127, equal 1 126, different 0, absent 1**,
    exit 1 (correct: not all equal). The absent file is `p22-post-4/status`, 129 bytes ("lost:
    guest-kernel ext4 oops …"): the run's listing has no `status` (the run was lost before
    writing one); the file was written in the repository with the results document. It was
    moved to `docs/experiments/local/p22-post-4/status` (`git mv`); kept in total 129 bytes,
    below the 200 KiB stop line, so no decision for the coordinator.
  - *Deletion.* `e6efc06` deletes exactly the 1 126 files reported equal (the tracked list
    equals the `equal` list; the working tree matched `HEAD` before the deletion): 240 967
    deleted lines, no other change. `git ls-files docs/experiments/raw` is empty. The last
    commit that contains the directory is `e6cafb53876f61f8a6ddd6226b78ccd61dc049a3`, recorded
    in `docs/experiments/README.md`.
  - *Old links.* 13 relative links `](../../../specs/logs/raw/…)` in 11 results documents (the spec counted 15)
    now go dead on GitHub; accepted by the spec, not rewritten.
  - *Commit sizes.* `runs.tsv` (1 196 generated lines) is a commit of its own above the
    500-line guideline; the deletion is the spec's exempt pure deletion.
  - `bash -n` on 8 scripts, ruff and `py_compile` clean; no `# noqa` added.
  - Lines: shell 232 (fetch-run 70, manifest 67, verify-raw 95); `bench-gcp.md` 14,
    `.gitignore` 1; README 31; data 1 196.

- **2026-11-26, shellcheck appeared.** ShellCheck 0.11.0 appeared at `/usr/local/bin/shellcheck`
  during the code review of items 1–4; the coordinator did not install it and reported it to
  the user. It is used as found (not reinstalled or upgraded). From now on the script lint
  runs in full in this session: `scripts/check-scripts.sh` without the skip variable.
- **2026-11-26, code-review fixes of items 1–4.** Commits `1b34ab3` (item 1), `0fc709f`
  (item 2), `f7a2bbe` (item 3), `2c465a3` (item 4). No change under `crates/`. Checks:
  `scripts/check-disallowed.sh` ok, `scripts/check-scripts.sh` (full, shellcheck 0.11.0 on 9
  scripts) ok, `bash -n` on every changed script, both changed workflows parse (PyYAML).
  Reproductions (scratch directory, never the repository, except fixture edits restored at
  once):
  - *Finding 1.* Before: shellcheck reported SC2046 ×3, SC2140, SC1091 (`gce-startup.sh`),
    SC2164, SC2016 (`check-disallowed.sh`), SC2164 (`fetch-refs.sh`); after:
    `check-scripts: ok (shellcheck on 9 scripts)`. The `gce-startup.sh` diff is 5 added
    comment lines and nothing else. Disable lines for Phase 30b to review:
    - `scripts/bench/gce-startup.sh`, before each of the 3 `run_cmd "commit-disk…"` calls
      with `$(fio_flag …)`: `# shellcheck disable=SC2046 # fio_flag prints zero or more
      flags that must split into words; Phase 30b reviews this`
    - `scripts/bench/gce-startup.sh`, before `rm -f "/mnt/$d"/fsync-"$tag"*`:
      `# shellcheck disable=SC2140 # the quoting is intended: two quoted parts, the glob
      outside quotes; Phase 30b reviews this`
    - `scripts/bench/gce-startup.sh`, before `. "$HOME/.cargo/env"`: `# shellcheck
      disable=SC1091 # rustup writes this file on the VM at run time; Phase 30b reviews this`
    - `scripts/check-disallowed.sh`, before `test_items='…'`: `# shellcheck disable=SC2016 #
      an awk program: $0 and $ are awk's, single quotes are intended`
  - *Finding 2.* Fake gateway (a `python3 http.server` subclass in the scratch directory)
    answering 500 for the second file: before, `sub/b.json` held "gateway error body" after
    exit 1; after, only `a.txt` exists and no `*.part`. Listing answering 500: before, DEST
    existed afterwards; after, it does not.
  - *Finding 3.* `CARGO_TARGET_DIR=<empty scratch dir>` with a stub `cargo` that exits 0: the
    script reports `BUILD FAILED … (exit 0, but no binary at <scratch>/release-checked/
    rizzdb-experiment)` and starts no run; before, it ran `target/release-checked/
    rizzdb-experiment`, whatever that was.
  - *Finding 4.* `CRASH_CAMPAIGN_TIMEOUT=1 CRASH_CAMPAIGN_SEEDS=2 scripts/crash-campaign.sh
    0099 <scratch>`: 12 runs, 4 passed (reference), 8 failed, each listed in `summary.txt` as
    `FAILED seed 99: rizzdb-experiment crash --storage lsm … (timed out after 1 s; output …)`,
    exit 1. A stub `cargo` that exits 101: `summary.txt` written with `status: build failed,
    no run started` and the build command line, exit 2. The full run is below.
  - *Finding 5.* An empty `raw/` in a scratch root: before, `compared 0 … ` and exit 0; after,
    "no file under docs/experiments/raw was compared", exit 1. One equal and one different
    file: exit 1; both equal: exit 0.
  - *Findings 6, 7.* Fake gateway listing a `RUNNING` VM: before, the manifest was written
    (exit 0); after, "VM rizzdb-bench-x (RUNNING, run r3) is active … nothing written", exit 1,
    no file. A `TERMINATED` VM is not active (the gateway's own rule in `POST /runs`): written.
    A 500 for one file: nothing written. The line check run on a crafted TSV flags an empty
    bytes field, a missing hash and a non-hex hash. A `stat` or `sha256sum` failure was not
    provoked; it now ends the pipeline non-zero. The second `GET /runs` (after the fetches)
    rejects a changed run list; not provoked.
  - *Finding 8.* For each of the 6 fixture files (slot, probe, dispatch, removed, loom ×2),
    emptied, deleted and stripped of its `// VIOLATION:` lines: `check-disallowed.sh` exits 1
    naming the fixture (18 cases). Before: a deleted `loom/names.rs` passed (exit 0).
  - *Finding 9.* A file with `fn loom_x() {}` and `mod loom_helpers {}`: before, nothing
    reported; after, both lines. The fixture `loom/names.rs` now has 13 violating lines
    (ungated `loom_` fn and mod, `#[cfg(test)]` only, `not(loom)`, a loom file declared
    without the cfg by `#[path]` or as `mod x_loom`, a gated top-level `fn loom_…`) and the
    allowed forms (inside a gated `loom_tests`/`loom_flag` module, attributes and a doc
    comment between the cfg and the module, `mod loom_tests;` from a file, a brace in a
    string); `loom/gated_loom.rs` is the loom-file case (1 violation). Report: `loom names ok
    (142 files; fixture: 14/14 flagged)`. What the rule can still miss: names generated by a
    macro; a cfg spread over several lines; a `#[path]` pointing at a loom file whose name
    does not end in `_loom.rs` or `loom_tests.rs`; and a loom file included from an ungated
    module of another name without `#[path]` (it trusts the path).
  - *Finding 10.* `first=010; $((first + 49))` is 57 in bash, `0099` is an arithmetic error;
    with `$((10#$first))` they are 59 and 148, and the run above started at seed 99.
  - *Finding 11.* The pathspec is `crates tests/model Cargo.toml Cargo.lock
    rust-toolchain.toml`; the `binary:` line names them.
  - *Finding 12.* `scripts.yml`: `pipx install ruff==0.16.9` (the version here), then
    `ruff --version`.
  - *Finding 13.* Fake gateway and the real proxy: a CONNECT refused by the egress proxy
    (`https://example.com`: curl exit 56, `%{http_connect}` 403) gives "the egress proxy
    refused the connection (CONNECT answered HTTP 403) … (curl exit 56: curl: (56) CONNECT
    tunnel failed, response 403)", not retried; a 401 with the gateway's `unauthorized` body
    gives "the gateway refused the key"; a 401 with another body and a 403 give "refused
    after the connection was made, so not by the egress proxy (HTTP 403, body: …)"; a
    refused local port keeps curl's text ("curl exit 7: … Couldn't connect to server").
    `manifest.sh` and `verify-raw.sh` fetch `GET /runs` through `fetch-run.sh --runs` and
    print the same messages.
  - *Success path.* `scripts/bench/fetch-run.sh gw-test-1 <scratch>` against the real
    gateway: 7 files (`commit-disk-nvme.txt`, `commit-disk-pd.txt`, `fio-nvme.json`,
    `fio-pd.json`, `host.txt`, `run.log`, `status`), exit 0, no `*.part` left.
  - *Campaign.* `scripts/crash-campaign.sh 2850` (default per-run limit 600 s) on the 4-vCPU
    session host, beside the other agent's work in the same checkout: its uncommitted changes
    under `crates/` (Phase 29a) were in the working tree, so the binary was built from
    `f7a2bbe` plus those changes, as the `binary:` line says. 301 files in the output
    directory. `summary.txt`, verbatim:

    ```text
    crash campaign: seeds 2850-2899 x storage {reference lsm column} x async {0 50} %, --rows 300 --iterations 2, backups on, per-run limit 600 s
    binary: rizzdb-experiment, profile release-checked, commit f7a2bbe6d44d0fc5820142c1a955a4dd6fbeb7b9 (with uncommitted changes under crates/, tests/model, Cargo.toml, Cargo.lock or rust-toolchain.toml)
    status: complete
    runs: 300, passed: 300, failed: 0, elapsed: 678 s
    ```

## Review log

Spec review, round 1 (fresh agent, 2026-11-26): no blocking finding, 8 major, 14 minor.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| spec | round 1, 1 (major) | Crash campaign: no rule for a failing run while engine changes are out of scope | Fixed: the criterion is "one full run, summary in the log"; a failure is placed in Phase 30a by a decision-log row and blocks the close while unplaced |
| spec | round 1, 2 (major) | The CI parts of criteria 2, 3 and the edited `ci.yml` cannot be verified without Actions | Fixed: criteria say "committed"; item 7 covers the first hosted run of every workflow |
| spec | round 1, 3 (major) | A `scripts` job inside `ci.yml` cannot have its own path filter | Fixed: a separate `scripts.yml` |
| spec | round 1, 4 (major) | `check-scripts.sh` per push contradicts "CI runs the same" | Fixed: not per push; runs when `scripts/` changes, locally and in `scripts.yml` |
| spec | round 1, 5 (major) | `development-process.md` not updated for the new full-tier command; tools missing from the environment | Fixed: the process document changes with item 1 (row 79); `AGENTS.md` setup line; suggestion-box line for the environment |
| spec | round 1, 6 (major) | Half of the README's headings had no verdict | Fixed: a verdict per heading |
| spec | round 1, 7 (major) | Comparison table too open for a protocol frozen once data exists | Fixed: the spec lists the parameters the document must fix; the check is "no open parameter" |
| spec | round 1, 8 (major) | Style fixes in `gce-startup.sh` are untestable | Fixed: no behavioural edit in that file in this phase |
| spec | round 1, 9–10 (minor) | Loom command not written out; `loom_` filter fragile against future `bloom_*` names | Fixed: the command is in the spec; `publish::loom` is renamed so one filter suffices; a permanent textual rule with a fixture |
| spec | round 1, 11 (minor) | Warning counts unmeasured | Fixed: measured (notes above) and in the spec |
| spec | round 1, 12 (minor) | `release-checked` not covered by release clippy | Recorded in the spec: debug assertions are on in that profile, so debug clippy covers it |
| spec | round 1, 13 (minor) | "logged there" is not the triage rule | Fixed: a decision-log row places it |
| spec | round 1, 14 (minor) | Doctest directory handling conditional | Fixed: `SimVfs` |
| spec | round 1, 15–18 (minor) | Raw output: comparison tool unnamed, gateway 404 ambiguity, recovery path, defaults | Fixed: `verify-raw.sh`, retry-then-stop, last commit recorded in the README, defaults stated |
| spec | round 1, 19 (minor) | Criterion 4's title against the fallback | Fixed: "that the bucket holds" |
| spec | round 1, 20 (minor) | Campaign archive is ephemeral locally | Fixed: summary verbatim in this log; the triage row closes with the hosted run |
| spec | round 1, 21 (minor) | The ADR index does not map RFC sections | Fixed: the banner lists ADR-0013–ADR-0021 with status; section claims only from ADR text |
| spec | round 1, 22 (minor) | Two hosted runs needed; status with item 7 pending | Fixed |
| spec | round 1, note | "amends ADR N" lint suggestion unaddressed | Out of scope, left for the user's triage (spec, Scope) |

No second round: no blocking finding, and every fix is a narrowing or a stated rule.

Document review of items 5 and 6 (fresh agent, 2026-11-26, at `701dfc3`): README and RFC
banner 0 blocking, 3 major, 6 minor, 3 nits; comparison table 2 blocking, 9 major, 4 minor,
1 nit. The reviewer checked the README's links, invariants (byte-identical), crate table,
commit pipeline, backup text and the banner's nine ADR statuses as clean.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 5 | docs review, A1 (major) | "Secondary indexes are derived … each with a coverage contract" contradicts ADR-0029 decision 1 (ordered-index trees are authority); the spec's verdict wording had the same error | Fixed in the README: ordered indexes are trees of the table, bitmap/facet indexes are derived with a coverage contract |
| 5 | docs review, A2 (major) | Missing present-day fact: the default configuration runs no background work | Fixed: a "Maintenance today" paragraph; the ordered-index build note |
| 5 | docs review, A3 (major) | The joint review's rows are 48–65, not 63–77; `p2-plan.md` still said "pending the joint review" | Fixed in both |
| 5 | docs review, A4–A8 (minor) | Phase 29's split not reflected; `DuplicateKey` omitted and "write skew … tested" overstated; sharding and object storage are not in P5; no link to the comparison table; `AGENTS.md` index line not updated | Fixed, each as proposed; the P3 plan's phase table names 29a and 29b |
| 5 | docs review, A9–A10 (minor, nit) | Banner: ADR-0023 does not name WAL format 2 as replaced; "amends" against the index's "superseded in part" | Fixed: the claim cites ADR-0018's amendments and header |
| 5 | docs review, A11–A12 (nit) | `rizzdb-column` is the row tree's memtable only; the env switches are debug-only; "since 2026-11-14" unsourced | Fixed |
| 6 | docs review, B1 (blocking) | The analytics section contradicted the common rules: "exactly as P2's suite" means the default configuration with no executor, a forced full compaction and a median of three DuckDB rounds | Fixed: the table's analytics row follows the common rules and one timing protocol for both systems; it says it is not P2's protocol and that the close measurement reports criterion 4 by P2's protocol beside it |
| 6 | docs review, B2 (blocking) | The steady-state rule was not mechanically evaluable and, read strictly, unreachable for one thread | Fixed: counters, when sampled, the condition (a completed flush), extension of the same run to 600 s, the mark for an unsatisfied run, run order; maintenance counts always reported |
| 6 | docs review, B3–B5 (major) | SQLite's `BIGINT PRIMARY KEY` is not a rowid alias; statements, drivers and the draw were not fixed; conflict handling undefined | Fixed: DDL and pragmas; the three statements, the RizzDB calls, the driver crates, the draw; retry on `WriteConflict` |
| 6 | docs review, B6–B7 (major) | Reporting ambiguous (median of what, percentile definition, ratio direction); run and load lifecycle | Fixed: per-metric median, exact nearest-rank percentiles, RizzDB ÷ competitor; a fresh load per run |
| 6 | docs review, B8–B11 (major) | Unlisted asymmetries (deferred work, background threads, analytics schema); on-disk size underdefined | Fixed: listed; PostgreSQL's checkpoint count and WAL bytes and every system's CPU time reported; size as `du -sb`, total and without WAL, three rows |
| 6 | docs review, B12–B16 (minor, nit) | "Default configuration" with a 4 GiB budget; "the server's figure replaces it" against "never edited"; "settles" names no API; version policy; the insert-id gaps | Fixed: stated as the one non-default setting; a pre-declared server row; the engine's settle point of Phase 30b; listed; stated intended |

Code review of items 1–4 (fresh agent, `/code-review` at `high`, 2026-11-26, range
`407983c..a9b8eec`): no blocking finding, no engine behaviour change; 4 major, 8 minor, 3 nits.

| Item | Source | Finding (symbol or file) | Resolution |
| --- | --- | --- | --- |
| 2 | code review, high, 1 (major) | `check-scripts.sh` fails on the tree once shellcheck runs (SC2046 ×3, SC2140, SC1091 in `gce-startup.sh`; SC2164, SC2016 in `check-disallowed.sh`; SC2164 in `fetch-refs.sh`) | Fixed in `0fc709f`, `1b34ab3`: `gce-startup.sh` comment-only disables with a reason for Phase 30b; `cd … \|\| exit 1`; SC2016 disabled on the awk program; the full lint passes |
| 4 | code review, high, 2 (major) | `fetch-run.sh` leaves an error body under a result's name; DEST created before the listing | Fixed in `2c465a3`: `<file>.part`, moved only on HTTP 200; DEST after the listing |
| 3 | code review, high, 3 (major) | `crash-campaign.sh` runs `target/release-checked/…` although the build honours `CARGO_TARGET_DIR` | Fixed in `f7a2bbe`: `--target-dir` on the build, the same directory for the run; a missing binary is a build failure |
| 3 | code review, high, 4 (major) | No per-run time limit, a hanging run is never reported; no summary on a build failure | Fixed in `f7a2bbe`: `timeout` (600 s, `CRASH_CAMPAIGN_TIMEOUT`), exit 124 "timed out" in `summary.txt`; summary on the build-failure path and after every seed; the workflow states the arithmetic |
| 4 | code review, high, 5 (minor) | `verify-raw.sh` passes with zero files compared | Fixed in `2c465a3`: zero compared fails |
| 4 | code review, high, 6 (minor) | `manifest.sh` writes while a VM is active | Fixed in `2c465a3`: refuses (nothing written) while `GET /runs` lists a non-`TERMINATED` VM, before and after the fetches |
| 4 | code review, high, 7 (minor) | `manifest.sh` ignores `stat`/`sha256sum` failures; lines unchecked before the move | Fixed in `2c465a3`: both checked; every line has four non-empty fields (bytes numeric, hash 64 hex) before `mv` |
| 1 | code review, high, 8 (minor) | A missing or empty fixture passes for the fixture-based rules | Fixed in `1b34ab3`: every fixture file must be readable and non-empty with a positive `// VIOLATION:` count (slot, probe, dispatch, removed, loom); `clippy.toml` must list a path |
| 1 | code review, high, 9 (minor) | The loom-name rule does not make the `loom_` filter exact (`fn loom_x`, `mod loom_helpers`) | Fixed in `1b34ab3`: `loom_` names only in loom files or gated loom modules; fixture extended; misses (macros) in the notes |
| 3 | code review, high, 10 (minor) | A leading-zero FIRST_SEED is octal | Fixed in `f7a2bbe`: `$((10#$first))` after the digit check |
| 3 | code review, high, 11 (minor) | The dirty check misses `tests/model` and `rust-toolchain.toml` | Fixed in `f7a2bbe` |
| 2 | code review, high, 12 (minor) | `pip install ruff` into the system Python fails under PEP 668 | Fixed in `0fc709f`: `pipx install ruff==0.16.9` |
| 4 | code review, high, 13 (nit) | The gateway scripts discard curl's error text; a proxy refusal and a gateway 401/403 read alike | Fixed in `2c465a3`: curl's text kept; CONNECT 403/407, the gateway's `unauthorized` 401 and other 401/403 told apart |
| 2 | code review, high, 14 (nit) | Gateway UTC change (`datetime.now(timezone.utc)`) | Neutral, takes effect on redeploy; no change |
| 1 | code review, high, 15 (nit) | The `full` job's 90-minute timeout is unmeasured on hosted runners | To be re-measured at the first hosted run (item 7); no change now |

## Close (2026-11-26)

- **Full checks at `701dfc3`** (separate worktree, host shared with other builds): fmt, clippy,
  `check-disallowed.sh`, nextest default profile 1 331 tests in 1 511 s, doctest, release
  clippy, loom (43 tests, 245 s), docs, `RIZZDB_STORAGE=column` 1 568 s, script lint: passed.
  `RIZZDB_LSM_TINY=1`: first run stopped by fail-fast after 28 tests; second run with
  `--no-fail-fast` 1 330 run, 1 329 passed, 1 failed
  (`eshop_paced_analytics_skips_above_its_capacity`: "latency p50 5.77 ms against service p50
  2.32 ms" in the first run), 1 916 s. The same test alone: 12 of 12 in each of the tiny and
  default configurations. Row 88.
- **Correction to the shellcheck note above:** `docs/suggestions.md` records that the Phase
  29a implementation agent installed it (`pip install shellcheck-py`, as `AGENTS.md`'s setup
  line says), not a step of the review.
- **Actions:** runs `45840343208` (CI, push) and `45832718182` (Scripts, push) failed with no
  step started. Item 7 stays open.
