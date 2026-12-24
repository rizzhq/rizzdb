# Suggestion box, 2026-11-26 to 2026-12-04 (triaged)

The suggestion box's entries up to its first triage on 2026-12-04 (ISS-0069), kept as they were
written (the table first, then the dated lines that followed it). None of them is open here:
the open ones moved to [the suggestion box](../suggestions.md) in its one-line form, the
others went to issues, were already done, or were dropped. Where each went:

| Entries (by subject) | Disposition |
| --- | --- |
| Actions not run since 2026-11-14; the `ci.yml` schedule never started | Done: `nightly.yml` runs the full checks every night |
| The loom filter matches `bloom`; the loom build not warning-clean | Done: filter `loom_`, `-D warnings` (`AGENTS.md`) |
| `cargo test --doc` runs zero doctests | Open in the box |
| ADR-0009's validity bitmap | In ISS-0016 (packed validity) |
| ADR-0011's deterministic executor | In ISS-0017 |
| ADRs promised amendment notes on earlier ones; a cuts table's "ADR amended" column | Open in the box (as a `records.py` check) |
| `shellcheck` missing in the cloud environment; `ruff` unpinned; the gateway self-test fakes `flask` | Open in the box (one entry); `ruff` is pinned in `scripts.yml` |
| A stop hook pushes `Draft` specs | Dropped: phase specs are gone, an issue file is its spec |
| Full checks per work item | Done: full checks once at issue close |
| The `ultra` review level | Done: the process no longer names it |
| ShellCheck findings in `check-scripts.sh`, `check-disallowed.sh`, `fetch-refs.sh`; `count-lines.sh` | Dropped: those scripts are Python or `cargo xtask` now |
| Agents sharing one checkout: index, `target/`, pushes, restarts, disk (eleven entries) | Open in the box (one entry) |
| `eshop_paced_analytics_skips_above_its_capacity` fails in the `ci` profile under load | Done: `rizzdb-bench` is out of the `ci` profile |
| The e-shop counts skipped slots by the `measuring` flag | Open in the box |
| A deletion commit over the 500-line limit; spec-template and estimate lines; spec "verify first" and pre-fix assertions; review mutants handed over by id; race-mutant seams | Dropped: P2–P3 rules for phase specs, cuts and reviews that the issue process no longer has |
| `cargo doc` not in the per-push checks (two entries) | Open in the box |
| `DeltaRoot::heap_bytes` over-counts | Dropped: `DeltaRoot` is gone (the index root was redesigned) |
| P3's line-count criterion | Dropped: P3 (MS-0004) is closed |
| The shallow cloud checkout | Open in the box |
| Timing guards on the shared session host; the 200-run load rule; `stress-ng` | Open in the box (one entry) |
| Pinned crash-loop seeds not in the per-push profile (two entries) | Done: `nightly.yml` runs the slow tier every night; seeds re-pinned 2026-12-02 |
| `check-move.py` and `check-mir` improvements; split and move rules; a test-split script; a nextest profile per cut (eighteen entries) | Dropped: the P3 refactoring that used them is closed; reopen from here if a large move comes back |
| The column scan's memtable order is not visible in its rows | Open in the box |
| `try_attach`'s last attempt by `max > bound` | Open in the box |
| `TestHooks` attach hook, one-method `ReadFaults`, `locks::assert_held`, loom interleaving counts, `check_bitmap_index_fresh` for clean rows, the 60 s real-time `stall_timeout` | In ISS-0017 |
| `AtomicU64::fetch_update` deprecated; specs written from memory | Dropped: no general rule follows |
| `create` accepts foreign entries; `create_dir_durable` race | ISS-0071 |
| A one-row commit after large commits takes 238–285 ms | ISS-0076 |
| `gce-startup.sh` library mode | Done: ported to `gce_startup.py` |
| No GC-pass counter, no retained-WAL accessor | In ISS-0028 |
| DuckDB release pinning; per-command wall times | In ISS-0013 |
| Two empty files left at `/` by a heredoc | Dropped: that container is gone |
| The gateway bootstrap still runs the `gce-startup.sh` shim | Open in the box |
| A `git commit` refused by the permission check; waiting on background `nextest` | Dropped: tied to that session's harness |
| `check-disallowed` rule on `cfg(any(test, feature = "testing"))` under loom | Open in the box |
| `differential::representations_load_after_crash` fails for seed 11835445646767657356 | Done: the seed passes on 2026-12-04 |
| Real-time tests in the `ci` profile (`a_waiters_hold_excludes_its_wait`, `wait_until_covered_times_out_on_sim_clock`) | ISS-0072 |
| `wait_until_covered` spins | ISS-0077 |
| A `slow-timeout` with `terminate-after` for the `ci` profile | Done: `.config/nextest.toml` |
| `lto = "thin"` | In ISS-0018 |
| Event and cohort analytics in the style of bitmapist | Done: ISS-0007, `rizzdb-bench` `events_cohort` |
| `SUM(expr)`, `IF NOT EXISTS` | ISS-0073 |
| `settle` reports settled with a frozen memtable | ISS-0070 |
| Crash seeds and `item_8` after the row cache | Done (accepted 2026-12-02) |
| `MIN`/`MAX` by an index's end | ISS-0074 |
| Insert-only runs keep a flush's small row groups | ISS-0075 |

## The entries as written

| Date | Phase or issue | Suggestion | Status |
| --- | --- | --- | --- |
| 2026-11-26 | P3 / 28 | The Actions workflow has not run since 2026-11-14; start the full matrix by hand once the minutes return on 2026-12-01 and record the first result, including the fast job's duration on the hosted runner | open |
| 2026-11-26 | P3 / 28 | The loom command's filter `loom` also matches `bloom` tests, and the loom build is not warning-clean; give it an exact module filter and `-D warnings` | open |
| 2026-11-26 | P3 / 28 | `cargo test --doc --workspace` runs zero doctests; either add a compiling create/write/query/reopen example or drop the command from the checks | open |
| 2026-11-26 | P3 / 28 | ADR audit: ADR-0009 promises a validity bitmap and a mechanical Arrow conversion, the code has `Vec<bool>` validity; decide with P4's batch design (packed validity, or amend the ADR's claim) | open |
| 2026-11-26 | P3 / 28 | ADR audit: ADR-0011 decides a seeded deterministic executor for all simulation concurrency; none exists (tests call `Engine::maintain` or step manual executors). Decide in P3 Phase 30b, where the engine gets its own maintenance driver: build it, or supersede that decision | open |
| 2026-11-26 | P3 / 28 | ADR audit: later ADRs promised "an amendment note on acceptance" on earlier ones (0011, 0012, 0013, 0015, 0016, 0018, 0022, 0030) that was never written; a lint could check that every "amends ADR N" in a new ADR has a matching entry in ADR N | open |
| 2026-11-26 | P3 / 28 | The cloud environment has no `shellcheck`, and a session may not install it (`pip install shellcheck-py` is refused by the permission classifier). Add `shellcheck` (and keep `ruff`) to the environment's setup script so `scripts/check-scripts.sh` runs in full | open |
| 2026-11-26 | P3 / 28 | A stop hook asks to commit and push untracked files at every turn end, so a draft spec reaches `main` before its review; either the process says drafts are committed as `Draft`, or the hook ignores `docs/specs/*` in `Draft` | open |
| 2026-11-26 | P3 / 28 | The process asks for the full checks at every work item's done gate; on the 4-vCPU session host one full tier is about an hour, so the coordinator runs it once per review batch (on the commit that holds the batch and its fixes). Say so in the process, or state that per item is intended | open |
| 2026-11-26 | P3 / process | The process names review levels `high` and `ultra`; the `/code-review` skill has low, medium, high, xhigh, max. Row 84 maps `ultra` to `max`; rename the level in the process document | open |
| 2026-11-26 | P3 / 28 | `scripts.yml` installs `ruff` unpinned (`pip install ruff`), and ruff's default rule set changes between releases (0.16.9 locally flags `DTZ*`): pin the version in the workflow and in `AGENTS.md`'s setup line, or commit a `ruff.toml` that selects the rules, so a hosted run and a local run lint alike | open |
| 2026-11-26 | P3 / 28 | Agents share one working tree and its index: a path staged by `git mv` in one step rides along in the next `git commit` of other paths (it happened in `411992c`). Commit with `git commit <paths>` or check `git diff --cached --stat` before each commit; the AGENTS.md rule "add your files by path" does not cover renames already staged | open |
| 2026-11-26 | P3 / 29a | `scripts/check-scripts.sh` fails locally with ShellCheck 0.11.0 (`pip install shellcheck-py`) on `gce-startup.sh` (SC2046, SC2140), `check-disallowed.sh` and `fetch-refs.sh` (SC2164): pin the ShellCheck version the lint expects, or fix the findings, so a local run and the hosted one agree | open |
| 2026-11-26 | P3 / 28 | Note on the ruff-pinning row: `scripts.yml` now installs `pipx install ruff==0.16.9` (the version the local lint runs with); `AGENTS.md`'s setup line and the `check-scripts.sh` install hint still name no version, and the runner's preinstalled `shellcheck` may differ from the local 0.11.0 | open |
| 2026-11-26 | P3 / 29a | `rizzdb-bench::eshop eshop_paced_analytics_skips_above_its_capacity` (latency p50 against service p50) failed in two of three `--profile ci` runs while the full-check run competed for the 4 vCPUs, and passed alone: a load-sensitive test in the per-push profile; apply the load-sensitive rule (200 runs under load) or move it out of `ci` | open |
| 2026-11-26 | P3 / 29a | Removing a widely used type (`AnyManifest`) or a test encoder breaks every test file at once, so a "≤ 500 lines per commit, each passing" rule forces either one large commit or throwaway intermediate test files; say in the process that a deletion commit may exceed the limit when it is mostly deletions, or that intermediate commits may drop tests that a later commit of the same push rewrites | open |
| 2026-11-26 | P3 / 29a | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps` (full tier) fails since `b58991f` on two intra-doc links from public items to private ones in `rizzdb-log/src/wal.rs`; the per-push checks build no documentation, so a docs break waits for the next full run. Add `cargo doc` of the touched crates to the per-push list, or let `clippy` deny `rustdoc::private_intra_doc_links` through a doc check in CI's push job | open |
| 2026-11-26 | P3 / 29a | Spec items that delete a field counted in an estimate (`shadow_prefix` in `DeltaRoot::heap_bytes`) name one term; the formula may hold others that the deletion also makes stale (the chunk's `16 * words` for two bit arrays, one now gone). A spec template line "list every accounting term the deletion touches" would keep the implementer from choosing | open |
| 2026-11-26 | P3 / 29a | `DeltaRoot::heap_bytes` over-counts 8 bytes per 64 entries since `Chunk.shadows` went (the per-chunk term still counts two bit arrays). Correct it where flush thresholds are next measured (it shifts the write-buffer figure) | open |
| 2026-11-26 | P3 / 29 | P3's criterion "the production line count goes down" counts the import blocks of split files and the re-exports of new crates; the splits and the full index extraction add about 1 500 such lines against about 750 deleted so far. Either the criterion is read on deleted code only, or the count excludes `use`/`mod` lines; the user's decision | open |
| 2026-11-26 | P3 / 29b | The cloud checkout of the repository is shallow (about 100 commits), so `git log` and `scripts/check-move.py` on older commits need a full clone elsewhere; a reviewer re-running the script on a move commit needs that commit and its parent. Fetch with enough depth (`git fetch --deepen`) in the setup, or note it in `AGENTS.md`. | open |
| 2026-11-26 | P3 / 29a | A timing guard of 3 % on a 5-run median (item 10, Q2/Q3 at 1 M lines, about 10 ms a query) cannot be met or refuted on the shared 4-vCPU host while other jobs run: identical binaries differ by up to 20 % between 5-run sets. Run such guards on an idle machine, or state the guard as a paired ratio over many ABBA-interleaved runs with an A/A control | open |
| 2026-11-26 | P3 / 29a | The slow-tier crash-loop tests with pinned seeds (`crash_loop.rs`: `SEED_LSM`, `PIN_LSM`, `PIN_LSM_PREALLOCATED`, ...) are not in the per-push `ci` profile, so an engine change that moves the tiny-settings operation counts (here `9867e73`, 8 bytes per chunk off `DeltaRoot::heap_bytes`) breaks their coverage asserts unseen until the batch gate. Either add a per-push check that runs only the pinned seeds' coverage asserts in a release build (`rizzdb-experiment crash` with each test's arguments; seconds for the async pins, about 30 s for `SEED_LSM` on an idle host), or say in the process that a change to memtable accounting or to the flush and compaction triggers runs `crash_loop` before its push | open |
| 2026-11-26 | P3 / 29a | Several agents edit, build and push from one checkout: a measurement binary built there picks up another agent's uncommitted changes (item 10's R and first F binaries had item 7's), a restore of one's own files can revert a foreign hunk in the same file, a push carries others' local commits, and the shared `target/` filled the disk. Give each agent its own worktree and target directory (or build measured binaries from `git archive` of an exact tree), and commit by `git apply --cached` of one's own diff | open |
| 2026-11-26 | P3 / 29a | Several agents in one checkout share one `target/` (29 GB) and one index: the session's disk allowance ran down to 1 GB, a benchmark binary was built with another agent's uncommitted changes in it, and one agent's `git checkout --` reverted another's uncommitted log notes. Give each implementing agent its own worktree and target directory (and budget the disk for it), with only the coordinator merging to `main` | open |
| 2026-11-26 | P3 / 29a | A 3 % performance stop rule cannot be evaluated on the shared session host (the same binary against itself varies by 15–20 % between 5-run sets; even 101-run paired sets move by 2–4 %). Decide such questions on the measurement host, or state the rule against a control set's spread from the start | open |
| 2026-11-26 | P3 / 29a | Every change to a crate's feature set (items 7–9) gives every dependent artifact and test binary a new hash in the shared `target/debug`, and the old ones stay: the disk allowance (about 70 GB) filled twice in one afternoon. The items 7–9 agent freed space by deleting `target/debug/incremental` and the older duplicates (same name, other hash, untouched for 30 min) of the test executables in `target/debug/deps` (9 and 18 GB). A periodic `cargo sweep`-like cleanup of superseded artifacts, or a target directory per agent, avoids it | open |
| 2026-11-26 | P3 / 29a | `eshop_paced_analytics_skips_above_its_capacity` failed in each of four full `--profile ci` runs at host load 10–13 during items 7–9 and passed alone every time; with the shared host it is no longer an occasional failure but a fixed one in the per-push profile | open |
| 2026-11-26 | P3 / 29b | `check-move.py` was proven on splits inside one crate and on Phase 19's moves, never on a crate folded into another: its first real use (item 2) hit three gaps (re-exports compared with the ceiling only, integration-test crates unresolved, `fnmatch` globs crossing `/`), each a stop and a script fix before the move. Before the next new kind of move (29c's crates), rehearse it in a scratch worktree with the script, as item 1 did for the splits | open |
| 2026-11-26 | P3 / 29a | The slow tier (56 tests the `ci` profile leaves out) holds the crash loops with pinned seeds; an engine change that shifts them is seen only at the batch gate (it was seen earlier by chance, in a review run). Run the three pinned-seed tests in the per-push profile at a reduced size, or run the slow tier after every item that touches flush, compaction or memory accounting | open |
| 2026-11-26 | P3 / 29b | A split loses imports that only intra-doc links or a `cfg`-gated line use: rustc calls an import used only by a doc link unused (and `cargo fix` deletes it), so the split's children need `#[cfg(doc)]`, `#[cfg(debug_assertions)]` or `#[cfg(test)]` imports that the single file never had (item 3: five such lines; one more for a parent import read only by `tests.rs`'s `use super::*`). The per-push checks catch none of the doc cases; only `cargo doc -D warnings` does. Run the documentation build and release clippy before committing a split, and state the rule (imports narrowed by `cfg` are allowed) in the spec's move discipline | open |
| 2026-11-26 | P3 / 29b | The spec's "`pub use child::*` in the parent" cannot hold for a child with no `pub` item (`manifest/wire.rs`): rustc warns that the glob re-exports nothing at `pub`, an error under `-D warnings`. Item 3 used a private `use wire::*`; the spec could say "`pub use`, or `use` for a child with no `pub` item" | open |
| 2026-11-26 | P3 / 29b | The split rule's globs ("`pub use child::*`, or a private `use` where the child has no `pub` item") miss two cases met by the `lsm.rs` split: a child whose widest items are `pub(crate)` (`env.rs`, `memtable.rs`, …) needs `pub(crate) use child::*` (a `pub use` warns, a private one breaks `crate::lsm::LsmEnv` outside), and a child holding only `impl` blocks (`apply.rs`, `index_trees.rs`) needs no glob (an unused import). The spec could say "a glob at the widest visibility the child's items have, none for a child of `impl` blocks only" | open |
| 2026-11-26 | P3 / 29b | `count-lines.sh` now counts tracked files only (`git ls-files`), so a split's new files count only once added to the index: an after-count taken before `git add` silently omits them. The script could warn when `crates/` holds untracked `.rs` files | open |
| 2026-11-27 | P3 / 29b | A container restart loses running agents and every result they had not written down: item 5's C4 pins and all notes on C1–C3 had to be redone (about an hour of pins re-run, the cuts re-read from `git show`). What would have saved it: each cut pushed with its log notes in the same push (not notes at the end of the item), and pin results appended to the log as soon as they are known. Resuming two agents in one checkout then made one agent's staged move ride in the other's commit (decision 99): a resumed agent should commit through a private index (`GIT_INDEX_FILE`) or from its own worktree, and never leave changes staged while another agent may commit | open |
| 2026-11-27 | P3 / 29b | Path-limited commits do not protect against a shared index: two agents worked in one checkout and `git commit` took the other's staged move (`a75db17`, reverted). Each agent needs its own index (`GIT_INDEX_FILE`) or its own worktree | open |
| 2026-11-27 | P3 / 29b | `count-lines.sh` counts a file-test module's `mod` declaration (its attributes and `mod x;`) as production and an inline test module's header and brace as test, so turning an inline test module into a file moves lines between classes (`index.rs`: +6 production, −8 test, plus rustfmt's joins after de-indentation, −6 test) although no test line changed class. The script could count a `mod x;` line under a test `cfg`, with its attributes, as test | open |
| 2026-11-27 | P3 / 29b | Finding the narrowest import set of a split by hand is slow and error-prone across five configurations (plain library, `testing`, all targets, release, loom). Generating every file with all traits of the source's imports and removing only what rustc reports unused made the trait-in-scope hazard mechanical; a small helper in `scripts/` that does this (and gates a name by the configurations that use it) would serve 29c's moves | open |
| 2026-11-27 | P3 / 29b | `check-move.py` cannot check any split of a file that holds `macro_rules!` (Q2 of item 7 split `rizzdb-core/src/query.rs`, whose two builder macros stayed, and became a cut checked by MIR only). A rule that accepts a split when the macros and every item after their definition stay in place, in order, would let such re-homings be moves | open |
| 2026-11-27 | P3 / 29b | A cross-crate MIR check needs a lot of scratch space (item 7's Q4: 26 GB for 12 targets, including the bench's test targets) and took the disk to 95 % next to a 27 GB `target/debug`. `check-mir.sh` could check free space first and report it, and the AGENTS.md note "a few GB" could say that a move that touches the bench needs tens | open |
| 2026-11-27 | P3 / 29b | Agents in one checkout share `scripts/`: the scripts agent's push of its fix carried my unpushed commits (Q1–Q3 of item 7) to `origin/main` before Q1's MIR verdict. A shared checkout means one agent's push publishes another's local commits; separate worktrees, or a rule that only the commits' author pushes, would keep each agent's gate its own | open |
| 2026-11-27 | P3 / 29b | Item 8's estimate (+80 production) counted the six probe delegates but not what `Table.storage` handed out: 34 distinct authority methods reached through it and the probe's `lsm()`, each needing a forwarding method once the fields are private (36 delegates, +206). An estimate for a visibility change could start from a count of the methods reached through the field (`grep` of the field's uses and of the handles they return) | open |
| 2026-11-27 | P3 / 29b | Committing through a private index is a five-step shell recipe, and one slip (I ran `git rm --cached` for a deleted fixture, which writes the shared index) touched the other agent's index; I reset that one path. A small `scripts/commit-own.sh PATHS -- MESSAGE` that does the private-index steps, including deletions, and checks `git show --stat HEAD` would make the rule mechanical | open |
| 2026-11-27 | P3 / 29b | The column scan's memtable order ("active, then frozen newest first", spec cut C2 and `ColumnScanInput`'s doc) is not visible in its rows: reversing it passes `scan_equals_merge_all` (the newest entry at or below the snapshot decides across holders). Either the order matters only for a counter or tie-break that no test pins, or the documented order is not a requirement; a counter test or a doc note would settle which | open |
| 2026-11-27 | P3 / 30a | Item 4's "verify first" was settled in minutes by the check itself: a temporary hard check in `finish`, then `nextest --profile ci` over the two crates (893 tests, 85 s), named the one caller whose write is a no-op (the full-state driver). A spec review that rests on "both callers already do X" could run that kind of temporary assertion over the suite before approval, so the item is not found blocked at implementation | open |
| 2026-11-27 | P3 / 30a | A defect test whose fix changes a signature (item 8's `bitmap_column` → `Option`) cannot be run on the parent as written; I ran a subset that compiles there. The spec could name, per item, which assertion is the runtime pre-fix failure and which only compiles after the fix, so the log's quoted failure is the one the reviewer expects | open |
| 2026-11-27 | P3 / 30a | Item 9's budget `max(batch, owed)` makes `TestHooks::conflict_prune_batch` inert in the engine (the table always owes at least what a partial prune would leave), so `conflict_table_decides_like_p0_with_two_tables_and_small_prunes` no longer exercises a prune stopped inside a commit's entries, and one commit after a long-held horizon prunes the whole backlog in the commit section. If partial prunes in the engine matter, the hook could cap the budget in test builds, or the budget could be `max(batch, 2 × recorded by the last commit)` | done: row 110 amends the budget (`0579f63`) |
| 2026-11-27 | P3 / 30a | The real bitmap-index build (`SyncBuild`) has no `before_attach` hook, so an attach overflow cannot be produced from a public path (item 17 called `restart_after_overflow` on the control), and every `Txn` write reads the row or its key before the uniqueness probe, so `ReadFaults` cannot fail the probe alone (item 18 called the reader directly). A `TestHooks` attach hook and a per-call fault filter (`ReadFaults` armed for one method) would let such tests run end to end | open |
| 2026-11-27 | P3 / 30a | The pinned toolchain deprecates `AtomicU64::fetch_update` (renamed `try_update`) and `-D warnings` refuses it; specs written from memory name the old method. A spec that names a std API could be checked against `rust-toolchain.toml`'s version | open |
| 2026-11-27 | P3 / 30a | Recovery removes any `*.tmp` and any `wal-spare-*` name in an opened database directory, and `create` accepts a directory holding sub-directories or symlinks (`StdVfs::list` shows regular files only). One definition of "the engine's leftover" shared by `create` and `open` would close both (item 25 does the `open` half). |
| 2026-11-27 | P3 / 30a | The 200-run load rule cannot reproduce a microsecond-wide race (item 21: 0 of 600 before the fix, under 8 busy loops or four parallel copies), so "before" counts say little for such a test; the rule could accept a temporary delay probe in the window as the pre-fix evidence. And `stress-ng` is not on the host: name the busy-loop equivalent (`2 × nproc` shell loops) in the process, so every log does not restate it | open |
| 2026-11-27 | P3 / 30a | `eshop` counts a paced query's skipped slots by the `measuring` flag at the query's end, so a query straddling the window's start or end adds or drops slots outside the window; a load-independent slot count needs the slots counted by scheduled time inside the window (item 23, 4 of 200 under load) | open |
| 2026-11-27 | P3 / 30a | Two crash tests took 421 s and 486 s once each with almost no CPU (`engine_recovers_after_crash_to_a_model_state` in release, `async_and_sync_histories_recover_to_a_prefix`; one seed 10646864465736333409): a 60 s real-time `stall_timeout` after a halted device. A simulated clock for the stall timeout would make such seeds take seconds; a slow passing test should print its seed. |
| 2026-11-27 | P3 / 30a | A test-gap row that asks for a "deterministic" kill of a race mutant (item 10's old load-then-decrement code in `make`) cannot get one from behaviour: single-threaded, the old code and `take_skip` agree. It took a `#[cfg(test)]` seam (a thread-local count of takes). A review row naming a race survivor could say whether a seam is accepted, or ask for a loom model (`rizzdb-log` is not in the loom command) | open |
| 2026-11-27 | P3 / 30a | The reviewer's `prune_probe.rs` shows a one-row commit taking 238–285 ms in release right after 100 commits of 10 000 rows, before any GC (nothing prunable; the batch C fix leaves it unchanged). Not the prune; possibly the publish or apply work left by the large commits landing on the next commit. Worth a look against ADR-0019's 5 ms single-row p99 | open |
| 2026-11-27 | P3 / 30a | A mutant that drops a lock ("the step takes no `checkpoint_run`") is invisible to behaviour when a second check under the lock covers the window; it took a debug assertion that the lock is held (`try_lock` gives `WouldBlock`). A `locks::assert_held` helper beside `locks::ranked` would make "this runs with X held" checkable everywhere a doc says it | open |
| 2026-11-28 | P3 / 30a | `filtered_counts_over_an_index_built_online` needs a build whose attach tail is not empty, and no test hook runs between an index build's catch-up and its attach (`SyncBuild::before_attach` exists, but only the in-crate test build sets it; `TestHooks` has none for indexes): the test rebuilds until the stats show a tail, up to about 100 builds under load (bound 1 000). A `TestHooks` before-attach hook for index builds would make it one build | open |
| 2026-11-28 | P3 / 30a | `create_dir_durable` removes what its own `create_dir` made; a concurrent opener that found that directory already made (its `create_dir` never returned `Ok`) still returns `Ok` on a directory the failed call then removes (reviewer's race probe: 456 of 2 000 rounds, 1 744 before `8610575`). Only no cleanup, or a lock around creation, would close it | open |
| 2026-11-28 | P3 / 30b | `gce-startup.sh` ran its VM setup (apt-get, mkfs, clone) at top level, so it could not be sourced for a test, and sourcing the pre-phase version to see a test fail ran that setup on the development container (`apt-get install`, stopped at `mkfs`). It now has a library mode (`RIZZDB_STARTUP_LIB=1`) and the self-test refuses a script without it; any script that changes the machine at top level wants the same guard before a test sources it | open |
| 2026-11-28 | P3 / 30b | The engine's statistics count no GC passes (only over-budget ones) and expose no retained WAL bytes, so the e-shop's per-window report leaves both out (item 10); item 4's GC task and item 6's `Event::GcPass` should come with a counter the harness can read at a window's ends, and a "WAL bytes retained" accessor beside `wal_appended_bytes` | open |
| 2026-11-28 | P3 / 30b | The gateway's self-test fakes `flask` and `google-auth` because neither is installed in the development or CI environment; a pinned test environment from `requirements.txt` (a venv in `check-scripts.sh`) would let it import the real libraries, which is where the implicit 120 s request default of `AuthorizedSession` was found by reading the wheel | open |
| 2026-11-28 | P3 / 30b | The close protocol's "current DuckDB release" has no fixed way to be found or pinned: the GitHub API answers 403 from the sandbox (release URLs had to be probed; v1.5.6 was the newest on 2026-11-28), and every version needs its zip's SHA-256 in `gce-startup.sh` before a launch | open |
| 2026-11-28 | P3 / 30b | The review of items 9–12 names its surviving mutants by id only (s5, s6, s14, s15, s19, c8–c12, g6b, g10); their definitions are in the review file, which the fixer may not read, and the notes handed over hold only the Rust ones. The fixer had to infer them from the rows and run a broader sweep of their own (38 script, 30 compare, 9 gateway mutants). A review that leaves mutants for a fix should put each one's replacement in the log or the notes | open |
| 2026-11-28 | P3 / 30b | "The newest DuckDB release" stays ambiguous. The tags v2.0.0 and v2.0.1 exist (`git ls-remote`), and PyPI's newest is 2.0.1 (2026-11-20), but their GitHub release URLs serve no `duckdb_cli-linux-amd64.zip` (404; the API is closed to the sandbox, so the assets cannot be listed). The newest release with that zip is v1.5.6, and that is what is pinned. The protocol should say "the newest release that publishes the CLI zip", or name where the 2.x CLI is published | open |
| 2026-11-28 | P3 / 30b | A suite's planned time cannot be computed from the repository: each command's wall time is only in the bucket's `*.time` files, and the results documents give whole-run totals. The `p3-close` estimate rests on configured durations plus guesses for loads and the build. The results documents should keep a per-command wall-time table | open |
| 2026-11-28 | P3 / 30b | One shell command nested a heredoc inside another heredoc with the same `EOF` delimiter. The outer heredoc ended early, so part of the test stubs ran in the shell and left two empty files, `/jq` and `/base64`, in the container's root. The safety check refuses removals at `/`, so they wait for a person. Scripts with heredocs of their own should be written with the editor | open |
| 2026-11-30 | P3 / scripts | The gateway's bootstrap still ends with `exec bash scripts/bench/gce-startup.sh`, so that file must stay as a shim in front of `scripts/bench/gce_startup.py`. At the gateway's next deploy, let the bootstrap run `python3 scripts/bench/gce_startup.py` when the clone has it (and the shim otherwise, for older commits); the shim can go once no measured commit predates the port. Also: the bash script's `apt-get update -qq && apt-get install …` hid a failed `update` from its ERR trap (the first command of an `&&` list is exempt); the port fails the run there | open |
- 2026-11-28 (30b items 9–12 gate): a private intra-doc link passed the per-push checks and
  the review and failed only at the gate's `cargo doc -D warnings`. `cargo doc` for the
  workspace takes about 10 s warm; consider adding it to the per-push list. The local gate
  script also exits 0 when a step fails, so its summary must be read line by line.
- 2026-11-28 (29c item 1): `check-move.py` rewrites only `crate::`/`self::`/`super::`-rooted
  or crate-name prefixes, so a moved item named in code through an imported module
  (`synchronous::PoisonOnUnwind(..)` in `ddl.rs`, `root::RootCell` at the crate root) cannot
  follow the move and needs a temporary re-export at the old path. A rewrite whose OLD is a
  module name imported in the scoped files (`synchronous::=crate::@crates/x/src/ddl.rs`),
  resolved through that import, would let such moves update their callers in the same commit.
  Also: `check-mir.sh` accepts a `git commit-tree` object, which lets a move be verified before
  it is committed on the branch (no amend needed when a check fails); worth one line in its
  usage text.
- 2026-11-28 (29c item 2): the ci profile still holds real-time tests that fail on a loaded
  host: `rizzdb-log`'s `sim::tests::a_waiters_hold_excludes_its_wait` (a 200 ms hold must
  appear as a wait of at least 150 ms, and the waiter's own hold must stay below 50 ms) failed
  once while the run took 172 s instead of about 105 s, and then passed alone and on a rerun.
  It could move to a profile that does not run in parallel with the suite, or allow a wider
  margin for the waiter's own hold.
- 2026-11-28 (29c item 2): the spec's rule "a cut that changes what an ADR describes amends it
  in the cut's commit" was checked only for the ADRs the cut's row names. B6 (`RowSource`)
  names none, although ADR-0041's header lists 0024 for it, so the amendment came one commit
  late. A spec's cuts table could carry an "ADR amended" column, filled from the ADR's
  header.
- 2026-11-28 (29c item 2): the loom models of the index prune finish in about 5 ms each with
  `preemption_bound` 3, so their run time tells nothing about coverage. Recording the
  number of explored interleavings (loom's `LOOM_LOG` or a counter in the model's closure)
  would show whether a rewiring like B8 changed what the models explore.
- 2026-11-28 (29c item 1 fixes): the permission check refused a fix agent's `git commit` and
  then the coordinator's commit of the same work; the phase waited for the user. A rule in the
  project settings that allows `git commit` on `main` for delegated agents would avoid the stop.
- 2026-11-28 (29c item 3): B13's "all in debug and release, in three configurations" has no
  command: the implementer assembled a nextest filter (93 tests over three crates) from the
  spec's prose and ran it six times by hand. A named nextest profile per such cut (or a
  `scripts/` wrapper taking the configuration matrix) would make the pin set reviewable and
  re-runnable by the reviewer.
- 2026-11-28 (29c item 3): `check_bitmap_index_fresh` fails by design after any commit since
  the attach (D keeps rows a fresh build has clean), which the B15 negative test had to work
  around by committing before the attach. A variant that compares only the bitmaps of clean
  rows would let the crash loop check an index after ordinary commits too.
- 2026-11-28 (29c item 3): `cargo nextest` runs in the background cannot be waited on with
  `sleep` (refused in the session) and a `Monitor` expires after 5 minutes; blocking on
  `tail --pid` worked. Recording that in `AGENTS.md`'s commands section would save the next
  agent the detour.
- 2026-11-28 (29c item 4): `check-disallowed.sh` rule (c) forbids every cfg naming both `test`
  and the `testing` feature except `all(feature = "testing", not(loom))`, so a test helper
  that loom models also use (the `LogWriter` family) has no gate between `cfg(test)` and the
  feature alone, which compiles it into the plain library under loom. Allowing
  `any(test, all(feature = "testing", not(loom)))` explicitly would let such helpers join the
  testing surface before their move.
- 2026-11-28 (29c item 4): splitting a test file by hand is error-prone; a small script that
  compares each item before and after (normalising whitespace and the intended
  substitutions) caught nothing here but made the claim checkable. It could live beside
  `scripts/check-move.py` for test-only splits.
- 2026-11-28 (29c item 5): `check-mir` had no equivalence for `std::rt::panic_fmt` and
  `core::panicking::panic_fmt` (fixed narrowly, row 119), and stops at a re-export with two
  `cfg` bindings (the loom switch); the second was avoided by `#[doc(hidden)]`.
- 2026-11-28 (29c item 5): `check-move.py` resolves a `crate::`-relative rewrite target in the
  old crate, so a file moving into another crate needed a glob matching both paths
  (`@crates/rizzdb-*/src/X.rs`); it also rejects a function-local `use` of an inline module
  that a split moved. And `check-mir`'s local-path rule reads a byte-string template `b"…"`
  as a path of a module named `b` on the side that has one (seen in the self-test).
- 2026-11-28 (29c item 5): docs/development-process.md names the `ultra` review level but does
  not define its procedure (reviewer's note, 29c item 3).
- 2026-11-28 (29c item 5): target/debug grew to 51 GB of stale incremental artifacts during
  the phase; a `cargo clean -p`/periodic removal step would keep the disk within bounds.
- 2026-11-28 (29c review fixes): `differential::representations_load_after_crash` fails for
  some seeds (`RIZZDB_SEED=11835445646767657356`, also at `4a93d69`): `TypeMismatch` from
  `index_lookup(ITEMS_INDEX, Text)`; probably the test's assumption that the category index
  is `IndexId::ZERO`, which a history that creates `items_id` first breaks (not checked).
- 2026-11-28 (29c item 6): two worktrees sharing one `CARGO_TARGET_DIR` overwrite each
  other's workspace artifacts (cargo hashes path packages relative to the workspace root), and
  the older sources then look up to date: a build at another commit left `rizzdb-base`
  stale in the main checkout until `cargo clean -p`. Never share a target directory across
  worktrees.
- 2026-11-29 (29c item 6): `check-mir`'s closure-path normalisation (`CLOSURE_PATH_RE`)
  accepts one trailing `::{closure#N}` only; a nested closure of another workspace crate
  (`{closure@rizzdb_index::pbitmap::PBitmap::iter::{closure#0}::{closure#0}}`, the inner
  closure of an `impl Iterator`) stays as printed, so the I1 move reports 39 differences that
  are no code difference. Allowing `(?:::\{(?:closure|coroutine)#\d+\})+` would cover it (not
  changed: a tool change is the coordinator's decision, as row 119 was).
- 2026-11-29 (Phase 29c item 6, I2): `check-mir` reports a pure move as NOT EQUAL when the
  move takes a dependency's last user out of a crate's library: rustc then loads that
  dependency only through another crate and prints its types by their definition path
  (`roaring::bitmap::RoaringBitmap`, `roaring::bitmap::iter::Iter`) instead of the re-export
  path (`roaring::RoaringBitmap`). 23 differences in I2, all of this class; a trial with
  `use roaring as _;` in `rizzdb-txn`'s `lib.rs` was EQUAL. Either the tool maps a
  dependency's definition paths to its public re-export paths, or a move commit keeps the
  dependency named; also, disk: one `check-mir` run needs about 4 GB on top of a
  `target/debug` that grew to 29 GB across feature sets (`rm -rf target/debug` freed 24 GB).
- 2026-11-29 (Phase 29c item 7): `check-mir` keys a nested body (a promoted constant, a static, which print their own path) by the parent module's prefix mapping, not by a deeper module's own mapping that its path map shows (`synchronous::testing` -> `rizzdb_index::testing` while `synchronous` -> `rizzdb_index::sync_rep`): moving an inline child module to another place than its parent took three test-support preparation commits (`6455a08`, `bb59d19`, `40ac2b9`). The tool could map nested bodies by the longest mapped module prefix, with a self-test case. Also: a move that takes code naming `roaring` out of a crate that does not name it needs row 123's `use roaring as _;` in the source crate (`8ca98ed`, `da9197a`); the tool could map a dependency's definition paths to its public re-export paths.
- 2026-11-29 (Phase 29c item 7): `rizzdb-txn`'s `tests::wait_until_covered_times_out_on_sim_clock` hung for 24 minutes in one ci-profile run on a loaded host (30 reruns pass in 0.03 s). Probably a test race: the waiter computes its deadline from the sim clock when it starts; if the 20 ms sleep and the one `clock.advance` happen before that, nothing advances the clock again. The test could advance in a loop until the waiter finishes (as `forced_queries_wait_for_a_reattach_within_the_bound` does), or the ci profile could give it a timeout.
- 2026-11-29 (29c item 7): with a background executor `wait_until_covered` spins with `yield_now` for its whole timeout (a core busy, not a liveness problem); a parked wait with a wake on coverage would be cheaper. Found while analysing a hung test.
- 2026-11-29 (Phase 29c item 8): `check-mir` prints at most 30 diff lines per body, which hides most of a body whose field projections all shift (a struct regrouping: 169 to 677 differing bodies per commit). An option to write whole normalised bodies to a file, or a mode that masks field indices and projections through named types, would let such a commit be checked by the tool itself; item 8 used a wrapper that replaces the module's `difflib` (session scratch, `29c-8/mirfull.py`, `classify2.py`).
- 2026-11-29 (Phase 29c, review of item 7, F12): `Move-Rewrites` takes path prefixes only, so a move that takes one item out of a file that stays needs a rewrite of the whole file's resolved paths (`rizzdb_txn::authority::` for `put_row`, `rizzdb_txn::handover::` for the attach, `rizzdb_txn::{facets, ordered}::` for I4), which would also let a staying item re-bound to a same-named moved one pass `check-move.py`. An item-level form (`rizzdb_txn::authority::put_row=rizzdb_index::writer::put_row`) would make the trailer say exactly what moved.
- 2026-11-29 (29c, coordinator): a seed can turn a 5 s test into a 9-minute one that still passes (a halted device with the default 60 s stall timeout, row 126 (d)); the ci profile shows it only as a SLOW line. A per-test `slow-timeout` with `terminate-after` in `.config/nextest.toml` for the ci profile (say 120 s) would fail such a run and print the test; and `tests/seed` could print the seed of a history that runs longer than a bound, since a stalled history's seed is otherwise known only from a debugger.
- 2026-11-29 (29c close, coordinator): after the index extraction the sync apply cost per mutation reads 2 to 16 % above the pre-29c binary in seven of eight smoke runs, inside each run's spread (row 127). The release profile has no LTO, so non-generic functions are not inlined across crates unless marked. For P4: measure on the measurement host with and without `lto = "thin"` before adding more `#[inline]` attributes by hand.
- 2026-11-29 (29c close, coordinator): criterion 9's protocol (five one-second rounds on the session host) cannot resolve a 5 to 10 % difference; four extra runs and one trial binary were spent reading noise. A latency criterion in a refactoring phase should name the smallest difference it must detect and a run length that can detect it.

- 2026-11-29 (30a item 12, implementer): `try_attach` tells the handover's last attempt from the others only by `max > bound` (the caller passes `usize::MAX`); the mutation cap's Retry-or-Overflow choice now depends on that too. A `last_attempt: bool` parameter would say it directly.
- 2026-11-29 (user): a use case to optimize for: event and cohort analytics in the style of
  [bitmapist](https://github.com/todoist/bitmapist) (Redis bitmaps; its server uses roaring
  bitmaps). Each event (`active`, `paid`, ...) per time bucket (hour, day, week, month) is a set
  of user ids; queries are bitmap AND/OR/XOR/NOT across events and buckets, counts (popcount) and
  retention cohort tables (of the users who did A in week N, how many did B in weeks N+1..N+k).
  For RizzDB: a table `(event, bucket, user_id)` with the bitmap path and facet counts of ADR-0032
  should answer this; worth a workload in `rizzdb-bench` that measures a cohort table (many
  intersections of large sets with cheap counts) and a high-rate append of marks against the
  bitmap index's write cost.
- 2026-12-01 (Phase 52 demo e-shop dogfooding): SQL aggregates currently only accept a column reference inside `SUM(col)`/`AVG(col)` (not arithmetic expressions like `SUM(qty * unit_price_cents)`), and `CREATE TABLE IF NOT EXISTS` / `CREATE INDEX IF NOT EXISTS` would simplify idempotent app startup.
- 2026-12-02 (CI run 46883883124, commit 10fbd3b): `rizzdb-txn::maintenance_driver
  settle_runs_until_no_task_has_work` failed once in the fast tier (`settle(WAIT)` returned `true`
  but `lsm_status(t).frozen == 1`; flushes 32, compactions 24); 30/30 local reruns passed. Either
  `settle` can report settled while a freeze is still being installed, or the test reads status
  before the flush is visible. Worth a look: `rizzdb::Db::settle` is public API.
- 2026-12-02 (full `cargo nextest run --workspace` at Phase 59 close): five `rizzdb-bench` tests
  fail on `main` independently of Phase 59: `crash_loop` `crash_loop_recovers_every_time`,
  `async_crash_loops_recover_a_prefix_on_{reference,lsm}_storage`,
  `async_crash_loops_recover_a_prefix_with_preallocated_segments` (pinned seed 98 "recovered a torn
  group") and `experiments` `item_8_harnesses_complete_at_small_scale`. `git bisect` (good
  `ac7c74a`, the last green nightly of 2026-11-30) names `696b8e8` (Phase 38, MVCC primary-key
  `RowCache`) as the first bad commit for the preallocated-segments crash loop. Verified on
  2026-12-02: every recovery succeeds with zero corruption (`installs_checked: 240`,
  `lsm_components_checked: 968`, `ordered_checked: 4`); `RowCache` answers point reads without
  `VfsReadFile::read_at`, shifting the `SimVfs` op counts so pinned seed 98 hit `torn_groups: 0`
  (and `item_8_harnesses_complete_at_small_scale` asserts `blocks_per_op >= 1.0` on warm point
  reads). The pinned crash seeds and `item_8` warm-read assert need updating for `RowCache`.
  **accepted** (2026-12-02): seeds re-pinned by a `release-checked` search (`crash_loop.rs`),
  `lsm_reads` runs without the row cache. The `ci.yml` schedule never started (03:00 on
  2026-12-02, 03:17 on 2026-12-03; hand-started runs fine, the schedule's actor a user); the
  full matrix moved to its own workflow, `nightly.yml` (02:41 UTC); `ci.yml` is the fast tier only.
- 2026-12-03: the demo's `ShopApp::new` reads `MAX(id)` of `orders` and `order_items` by a full row scan at every start (~0.75G instructions cold); `MIN`/`MAX` of an ordered-indexed or primary-key column without a filter could be answered by the index's first or last entry.
- 2026-12-04: an insert-only table's flushes (increasing keys) are moved down by trivial moves and keep a flush's small row groups at every level, so its column scans read ~8x more groups than a rewritten table's; an idle-time regroup of such runs (needing a persisted mark of the bounds a run was written with: `Origin` does not tell an intra-L0 merge's output) would fix it for every user, where `Database::compact_table` (ISS-0061) needs the operator to call it.
