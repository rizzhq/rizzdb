#!/usr/bin/env python3
"""check_mir.py: MIR equality before and after a commit (Phase 29b spec, "Move discipline",
"MIR equality"). Run through `scripts/check-mir.sh`.

Usage:
    scripts/check-mir.sh REV [--configs dev,test,release,testing] [--crates a,b]
                             [--work DIR] [--keep] [--no-mir-inline [--inlined-release-report]]
                             [--self-test]

Exit status: 0 EQUAL, 1 a difference (or a side that does not build), 2 a usage or tool error.

Method. The commit REV and its parent are checked out in two scratch worktrees (`--work DIR`,
or a `mktemp -d`; never the caller's checkout; removed at the end unless `--keep`). The targets
built are those of every package a changed file belongs to (`git show -M --name-status`): the
library in every configuration; an integration test whose files changed in `test`; a binary in
`dev`. `--crates a,b` replaces the derived package list (libraries only). A package deleted by
the commit is built on the parent's side only: its items are compared, as part of the union of
all built crates, with wherever they went (a fold such as `rizzdb-column` into
`rizzdb_lsm::memtable`). Each target is built with

    RUSTC_BOOTSTRAP=<crate> cargo rustc --locked -p <package> <target> <config> -- \\
        -Zunpretty=mir -Zmir-include-spans=off -Ztrim-diagnostic-paths=no

on the pinned stable toolchain. `RUSTC_BOOTSTRAP=<crate name>` unlocks the `-Z` flags for that
one crate only (dependencies and build scripts stay stable). `-Zunpretty=mir` prints the
optimized MIR of every body of the crate (the `--emit=mir` printer, without code generation);
`-Ztrim-diagnostic-paths=no` prints full paths (the default trims a name that is unique to its
last segment, which hides a change of module); `-Zmir-include-spans=off` drops the span
comments. Plain `--emit=mir` (stable, no `-Z` flag) was tried and is not used: it trims paths
(`fn f()` for `a::f`, with no way to turn that off), which hides a moved item's new module and a
callee that resolves to a same-named item elsewhere. The configurations: `dev` (no flag), `test` (`--profile test`: `cfg(test)` and the
test harness; the self dev-dependency turns `testing` on there), `release` (`--release`: MIR
inlining at the higher opt-level), `testing` (`--features testing`, for packages that have that
feature). Each side and crate has a target directory of its own under `--work`
(`RUSTC_BOOTSTRAP` stays constant in it; a dependency the commit changes is never taken from
the other side's build); they are removed at the end unless `--keep`, and their size printed.

Normalisations (each is a difference of location only):
- `<impl at FILE:L:C: L:C>` (rustc names an impl block by its span) becomes `<impl "HEADER">`,
  the header's source text from `impl` to its `{` with whitespace collapsed, or `derive NAME
  for TYPE` for a derive: a method is keyed by its block's header, so a split `impl` block keeps
  its methods' keys and a method moved to a block with other bounds does not.
- `{closure@FILE:L:C: L:C}` (and coroutine and async types) becomes `{closure}`: a closure's
  body is compared under its own key `f::{closure#N}`. So does `{closure@PATH::{closure#N}}`
  when PATH is in a crate of the workspace: rustc prints a closure of another crate by its
  path, so one that was local before a move between crates is printed that way after.
  A closure inside a closure ends in more than one `::{closure#N}`
  (`{closure@rizzdb_index::pbitmap::PBitmap::iter::{closure#0}::{closure#0}}`) and is the same.
- In a test descriptor (the `TestDesc` constant of a `#[test]`), `source_file` and the four
  line and column fields: where a test is written. The descriptor's name string is a module
  path and follows the path map below.
- The test crate's injected `extern crate test` is printed through whichever test module rustc
  picks (`tests::test::TestDesc`); every such path becomes `::test::...`.
- The harness's `main` and its promoted constant list every test of the crate in discovery
  order; they are dropped (libtest sorts tests by name before it runs them), and each test's
  descriptor is compared on its own.
- Any other `FILE.rs:L:C` span becomes `<span>` (counted in the output).
- The path `std::rt::panic_fmt` (exactly this path) becomes `core::panicking::panic_fmt`, the
  function it re-exports (std's `library/std/src/rt.rs`: `pub use core::panicking::{
  panic_display, panic_fmt};`; rust-src is not installed with the pinned toolchain, so this
  cites the std sources). rustc prints either path for the same call,
  depending on whether the crate's code names `core` (a `core::` path, or a macro such as
  `proptest!` that expands to one): a function moved out of such a crate prints the other path
  (Phase 29c item 5, the foundation moves; decision log row 119). Nothing else under
  `std::rt::` is mapped (`panic_display` shows the same pair but occurs in no move so far; the
  self-test keeps it a difference).
- A string that holds the run's own target directory of its side (`env!("CARGO_BIN_EXE_x")`,
  `WORK/target/before-test-x/debug/x`) is a location string (below) with that directory made
  `<target>`.
- Location strings: a string or byte-string constant or an allocation dump that holds a `.rs`
  path of its side's tree (with the `:LINE:COL` after it) has that path made `<file>`; one
  that is a module path of its side (`module_path!()`, proptest's test names) is mapped by the
  path map. These are the strings `file!()`, `line!()` inside `assert!`-style messages and
  `module_path!()` expand to. A compiled format template (`b"\\x06gr\\xc3\\xbcn \\xc0\\x08 at
  FILE\\x00"`, the `fmt::Arguments` encoding: a length byte below 0x80 and that many bytes of
  text, `\\xc0` an argument, `\\x00` the end) is read piece by piece: each piece's text is
  normalised as above and its length byte masked, and so are the template's lengths `[u8; N]`
  and `::<N, ` in the same body; they follow the length of the path. The text itself is
  compared (non-ASCII included); from a header byte other than `\\xc0` on, the rest of the
  template is compared as it is.
- Allocation ids (`allocN`, numbered in compilation order) are renamed per item by first use,
  and the item's allocation dumps sorted by the new names; a dump that holds only a string
  removed by the test-descriptor rule is dropped.
- Paths: local paths (rustc prints them without the crate) get their crate's name, each side
  by its own tree's root-level names (a module that leaves a crate still built, `scan_stats`
  from `rizzdb-txn` to `rizzdb-lsm`, is local only on the old side), so a fold's `view::X` and
  `rizzdb_column::view::X` are one path. A call into a generic inherent `impl` outside its
  type's module (`a::copy::<impl W<u8>>::c`) is spelled as rustc spells it inside
  (`W::<u8>::c`). Then the old side's paths are mapped to
  the new tree. The path map is inferred from the two source trees (the module tree walked from
  each crate root through `mod` lines and `#[path]`): an item path present on both sides maps
  to itself; an old item whose path is gone maps to the new item of the same name and kind (in
  this order: under its parent's new path; by an absolute `Move-Rewrites:` trailer, e.g.
  `rizzdb_column::=rizzdb_lsm::memtable::`; the one new item of that name; among several, the
  one with equal tokens). An old item with no match or two candidates fails. Bodies of `impl`
  methods (whose blocks have no name) are matched the same way by their path below the module.
  A module whose file the commit renamed maps to the renamed file's module when the old
  module is gone and the new one did not exist before (`rizzdb_core::query` ->
  `rizzdb_query::ast`; a module that became a crate's root, `rizzdb_model::seed` ->
  `rizzdb_seed`), before the rules above. A path printed through a re-export is followed to
  its definition by `check-move.py`'s resolver, which knows the items a module-level macro
  invocation makes (`rizzdb_query::sum` is `agg_builders!`'s `rizzdb_query::ast::sum`) and fails
  closed: where a name has more than one binding in some configuration (a `use` under a `cfg`
  beside a macro that makes the same name) or cannot be resolved (a macro it cannot read), the
  path is compared as printed and listed under "paths whose re-exports were not followed". The
  map is printed. Strings are not rewritten (a `module_path!()` that
  changes is a difference), apart from test names.

A move between crates changes what the MIR inliner may inline in `release` (a callee that was
in another crate is now local, or the reverse): on the column-scan move `252808e` the bodies
of 14 moved methods differ in `release` only, by inlined scopes, and are equal with
`--no-mir-inline` (adds `-Zinline-mir=no`). The flag is printed in the `rustc:` line. A move
between crates is checked that way (decision log row 100) and run as
`scripts/check-mir.sh REV --no-mir-inline --inlined-release-report`: after the verdict a second
run builds `release` with inlining (fresh worktrees under `WORK/inlined`) and prints each of
its differences as "to be explained", ending with `check-mir: release with MIR inlining: N
differences to be explained (the verdict above stands)`. That part never changes the exit
status; the log explains each difference (an inlined scope, a callee that became local).

Verdict: `check-mir: EQUAL (N items in M crates x K configurations)` when every MIR body of
one side has an identical body under the same key on the other in every configuration;
otherwise each item present on one side only and each item whose body differs (a short unified
diff), and exit 1.

What it sees: every body rustc builds in those configurations, with every callee and type
resolved by the compiler: a rebinding through an import or a glob, an item that left the build
(an orphan file, a `cfg` that now excludes it), a changed literal, operator, the order of
statements (an explicit `drop(a); drop(b)` included), a method moved between `impl` blocks of
different bounds, two same-named items exchanged. Two limits on drop order and layout: a
reordered struct field is seen only where a body of the built crates constructs the value (a
struct expression); not where a value is only moved and dropped (the drop glue that drops
fields in declaration order is not printed), and not in dependents of the touched packages,
which are not built (a crate that builds the struct elsewhere). What it does not see (the
textual `check-move.py` covers these): comments, documentation, visibility, `use` lines as
such, attributes that do not change code generation (`#[inline]`, lints), item order, the
names of types that have no body when nothing uses them, and configurations not built
(`loom`, other features, other targets, benches, examples).
Unused generic code is in the MIR (polymorphic bodies); macro-generated items are keyed by the
macro's span text. A change of `type_name` output (a type that moved) is not seen. A string
that names a `.rs` file of the tree, or is one of its module paths, is compared as a location
(another file named there is not seen; `check-move.py` compares the literal); a bare `line!()`
or `column!()` (a number, not a string) is compared as is, so code using one that moves to
another line is reported, not passed.

Self-test: `--self-test` builds scratch cargo crates (a few seconds per case, run in parallel)
and checks that these are EQUAL: a pure move with a `pub use` glob, a split `impl` block, an
inline test module made a file, a crate folded into a module of another, a generic inherent
`impl` moved to a child file, a root-level module (with tests) moved to another crate that is
still built, a module that becomes the root of a new crate, a `&str` and a format template
with non-ASCII text beside `file!()` moved to another file, a macro-made function called
through a new glob re-export, a closure of another crate, a test using `CARGO_BIN_EXE_x`, and a
module renamed into another crate under another name, and the AST moved to another crate with
a third crate that re-exports it (`check-move.py`'s fixture `q4t_honest_reexport`). And that
these are not: their twins (the macro's output changed, a call to another function with
another closure, changed text beside the `CARGO_BIN_EXE_x` path, a module renamed onto one that
existed), the third crate's re-export under a `cfg` beside a macro that makes another item of
that name (`cfg(any())`; `cfg(not(loom))` with the macro under `cfg(loom)`), the
rebinding probes of the review (an import removed so that a glob supplies the name, one added
over a glob, an item moved beside a private fn of the same name or into a file whose `use`
differs, a test module's import replaced by `use super::*`), an orphan destination, a
destination behind a `cfg`, `(x,)` to `(x)`, two same-named items exchanged, a changed
literal, operator and drop order, a changed constant in a module that becomes a crate, a method
moved to an `impl` with other bounds, a constant pattern that becomes a binding, a method call
that resolves through another trait after the move (`check-move.py` does not resolve method
calls), changed text beside a `file!()` location (ASCII, and non-ASCII in a `&str`) and a
changed `include!` file; a `panic_fmt` call printed through `std::rt` after a move out of a
crate that names `core` is EQUAL, a `panic_display` call is not. Four unit checks run the
nested-closure rule on literal MIR lines (review of Phase 29c item 6, F3; item 7, F10): a
workspace crate's nested closure path is erased (three levels), another crate's (also with a
workspace crate's name as a later segment) and one with a non-closure segment after a
`{closure#N}` stay as printed. The moved and split cases
carry `file!()`, `line!()` and `module_path!()` strings in assertions. It also checks the command line: `--configs ,` and a
`--work` inside the checkout are refused (the caller's `target/` stays), a relative `--work`
from a subdirectory works and leaves no worktree. About 25 s; `scripts/check-scripts.sh` runs
it.
"""

from __future__ import annotations

import argparse
import difflib
import importlib.util
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from pathlib import Path

import tomllib

HERE = Path(__file__).resolve().parent


def _load_check_move():
    spec = importlib.util.spec_from_file_location("check_move", HERE / "check-move.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules["check_move"] = mod
    spec.loader.exec_module(mod)
    return mod


cm = _load_check_move()

FLAGS = ("-Zunpretty=mir", "-Zmir-include-spans=off", "-Ztrim-diagnostic-paths=no")
CONFIGS = {"dev": (), "test": ("--profile", "test"), "release": ("--release",),
           "testing": ("--features", "testing")}
NAMED = {"fn", "struct", "enum", "union", "trait", "static", "const", "type"}


class UsageError(Exception):
    pass


def git(repo, *args):
    r = subprocess.run(["git", *args], cwd=repo, capture_output=True, text=True, check=False)
    if r.returncode != 0:
        raise UsageError(f"git {' '.join(args)}: {r.stderr.strip()}")
    return r.stdout


# ------------------------------------------------------------------------------------------
# Packages and targets
# ------------------------------------------------------------------------------------------


@dataclass
class Target:
    pkg: str
    kind: str  # "lib", "test" or "bin"
    name: str
    crate: str  # rustc's crate name
    root: str  # root file, relative to the tree
    features: tuple = ()

    @property
    def qual(self):
        """The qualifier its local paths get: the crate name, `test#name` or `bin#name`."""
        return self.crate if self.kind == "lib" else f"{self.kind}#{self.crate}"

    def label(self):
        return self.pkg if self.kind == "lib" else f"{self.pkg} ({self.kind} {self.name})"


@dataclass
class Package:
    name: str
    dir: str
    features: set
    lib: Target | None
    tests: dict = field(default_factory=dict)
    bins: dict = field(default_factory=dict)


def read_package(tree, d):
    path = Path(tree) / d / "Cargo.toml"
    if not path.is_file():
        return None
    data = tomllib.loads(path.read_text())
    if "package" not in data:
        return None
    name = data["package"]["name"]
    pre = f"{d}/" if d else ""
    sec = data.get("lib", {})
    lib_path = pre + sec.get("path", "src/lib.rs")
    lib = None
    if (Path(tree) / lib_path).is_file():
        crate = sec.get("name", name).replace("-", "_")
        lib = Target(name, "lib", crate, crate, lib_path)
    pkg = Package(name, d, set(data.get("features", {})), lib)
    for kind, auto in (("test", "tests"), ("bin", "src/bin")):
        found = {}
        base = Path(tree) / d / auto
        if base.is_dir():
            for f in sorted(base.iterdir()):
                if f.suffix == ".rs" and f.is_file():
                    found[f.stem] = f"{pre}{auto}/{f.name}"
                elif (f / "main.rs").is_file():
                    found[f.name] = f"{pre}{auto}/{f.name}/main.rs"
        if kind == "bin" and (Path(tree) / d / "src/main.rs").is_file():
            found[name] = f"{pre}src/main.rs"
        feats = {}
        for t in data.get(kind, []):
            if "path" in t:
                found[t["name"]] = pre + t["path"]
            feats[t["name"]] = tuple(t.get("required-features", ()))
        store = pkg.tests if kind == "test" else pkg.bins
        for n, p in found.items():
            store[n] = Target(name, kind, n, n.replace("-", "_"), p, feats.get(n, ()))
    return pkg


def package_dir(tree, path):
    """The directory of the package a file belongs to (its nearest `Cargo.toml` with a
    `[package]`), or None."""
    parts = path.split("/")
    for k in range(len(parts) - 1, -1, -1):
        d = "/".join(parts[:k])
        pkg = read_package(tree, d)
        if pkg is not None:
            return pkg
    return None


def touched_targets(tree, paths, only=None):
    """{qual: Target} of one side for the changed files `paths` of that side."""
    out = {}
    for path in paths:
        pkg = package_dir(tree, path)
        if pkg is None:
            continue
        if only is not None and pkg.name not in only:
            continue
        rel = path[len(pkg.dir) + 1:] if pkg.dir else path
        if rel.startswith("tests/"):
            first = rel.split("/")[1].removesuffix(".rs")
            hits = [t for n, t in pkg.tests.items() if n == first]
            if not hits:  # a shared helper (`tests/common/mod.rs`): every test that uses it
                hits = [t for t in pkg.tests.values()
                        if re.search(rf"\bmod\s+{re.escape(first)}\s*;",
                                     (Path(tree) / t.root).read_text())]
            for t in hits:
                out[t.qual] = t
        elif rel.startswith("src/bin/") or rel == "src/main.rs":
            first = pkg.name if rel == "src/main.rs" else rel.split("/")[2].removesuffix(".rs")
            if first in pkg.bins:
                out[pkg.bins[first].qual] = pkg.bins[first]
        elif rel.startswith(("benches/", "examples/")):
            continue
        elif pkg.lib is not None:
            out[pkg.lib.qual] = pkg.lib
    if only is not None:
        for name in only:
            d = f"crates/{name}"
            pkg = read_package(tree, d) if (Path(tree) / d).is_dir() else None
            if pkg is not None and pkg.lib is not None:
                out.setdefault(pkg.lib.qual, pkg.lib)
    return out


def features_of(tree, target):
    pkg = package_dir(tree, target.root)
    return pkg.features if pkg else set()


# ------------------------------------------------------------------------------------------
# Source trees: module paths and named items
# ------------------------------------------------------------------------------------------


class SourceTree:
    def __init__(self, root):
        self.root = Path(root)
        self.named = {}  # qualified path tuple -> [(kind, token key)]
        self.modules = set()
        self.toplevel = {}  # qual -> set of root-level names
        self.file_mod = {}  # `.rs` file -> its module path
        self.missing = []
        self._text = {}

    def text(self, path):
        if path not in self._text:
            p = self.root / path
            self._text[path] = p.read_text() if p.is_file() else None
        return self._text[path]

    def add_target(self, t):
        self.toplevel[t.qual] = set()
        self._walk(t.qual, t.root, (t.qual,), True)

    def _walk(self, qual, path, modpath, modrs):
        src = self.text(path)
        if src is None:
            self.missing.append(f"{'::'.join(modpath)} ({path})")
            return
        try:
            pf = cm.ParsedFile(path, "?", src)
        except cm.LexError as e:
            raise UsageError(f"{path}: {e}") from e
        pf.compute_keys()
        self.modules.add(modpath)
        self.file_mod.setdefault(path, modpath)
        for u in pf.units:
            if u.impl is not None or not u.name or u.kind not in NAMED:
                continue
            p = modpath + u.inner + (u.name,)
            self.named.setdefault(p, []).append((u.kind, u.key[1]))
            if len(p) == 2:
                self.toplevel[qual].add(u.name)
        for d in pf.decls:
            mp = modpath + d.inner + (d.name,)
            self.named.setdefault(mp, []).append(("mod", None))
            self.modules.add(mp)
            if len(mp) == 2:
                self.toplevel[qual].add(d.name)
            if d.inline:
                continue
            child, child_modrs = self._child(path, modrs, d)
            self._walk(qual, child, mp, child_modrs)

    def _child(self, path, modrs, d):
        here = path.rsplit("/", 1)[0]
        base = here if modrs else path.removesuffix(".rs")
        if d.path_attr:
            if not d.inner:
                return cm._normpath(f"{here}/{d.path_attr}"), True
            return cm._normpath("/".join([base, *d.inner, d.path_attr])), True
        stem = "/".join([base, *d.inner, d.name])
        if self.text(stem + ".rs") is not None:
            return stem + ".rs", False
        return stem + "/mod.rs", True


def infer_map(old, new, seeds, renames=()):
    """The old -> new path map of named items, and its errors. A module whose file the
    commit renamed (`crates/rizzdb-core/src/query.rs` -> `crates/rizzdb-query/src/ast.rs`) maps
    to the renamed file's module, when the old one is gone and the new one is new."""
    pmap, used, errors = {}, set(), []
    for o, n in renames:
        om, nm = old.file_mod.get(o), new.file_mod.get(n)
        if om and nm and om != nm and om not in new.modules and nm not in old.modules:
            pmap[om] = nm
            used.add(nm)
    by_name = {}
    for q in new.named:
        by_name.setdefault(q[-1], []).append(q)
    for p in old.named:
        if p in new.named:
            used.add(p)

    def kinds(store, p):
        return {k for k, _ in store.named[p]}

    def free(q, ks):
        return q not in old.named and q not in used and ks & kinds(new, q)

    for p in sorted((p for p in old.named if p not in new.named), key=lambda p: (len(p), p)):
        if p in pmap:
            continue
        ks = kinds(old, p)
        cands = []
        q0 = apply_map(pmap, p[:-1]) + (p[-1],)
        if q0 != p and q0 in new.named and free(q0, ks):
            cands = [q0]
        for olds, news in seeds:
            if not cands and p[:len(olds)] == olds:
                q = news + p[len(olds):]
                if q in new.named and free(q, ks):
                    cands = [q]
                elif len(q) == 1 and "mod" in ks and q in new.modules and q not in used:
                    cands = [q]  # a module that became a crate's root (`rizzdb_model::seed`)
        if not cands:
            cands = [q for q in by_name.get(p[-1], []) if free(q, ks)]
        if len(cands) > 1:
            same = [q for q in cands if any(a == b and a is not None for _, a in old.named[p]
                                            for _, b in new.named[q])]
            cands = same or cands
        if len(cands) == 1:
            pmap[p] = cands[0]
            used.add(cands[0])
        elif not cands:
            errors.append(f"{'::'.join(p)} ({'/'.join(sorted(ks))}): no item of that name "
                          "and kind in the new tree")
        else:
            errors.append(f"{'::'.join(p)}: {len(cands)} candidates: "
                          + ", ".join("::".join(q) for q in cands[:4]))
    for q in sorted(new.named):
        if q not in old.named and q not in used and kinds(new, q) != {"mod"}:
            errors.append(f"{'::'.join(q)} ({'/'.join(sorted(kinds(new, q)))}): new item, "
                          "moved from nowhere")
    return pmap, errors


def apply_map(pmap, segs):
    for k in range(len(segs), 0, -1):
        hit = pmap.get(segs[:k])
        if hit is not None:
            return hit + segs[k:]
    return segs


# ------------------------------------------------------------------------------------------
# MIR text
# ------------------------------------------------------------------------------------------

ITEM_RE = re.compile(r"^(fn|const|static mut|static) ")
IMPL_AT_RE = re.compile(r"<impl at ([^<>:]+\.rs):(\d+):(\d+): (\d+):(\d+)>")
CLOSURE_RE = re.compile(r"\{(closure|coroutine|async block|async fn body|async closure|"
                        r"async gen block|gen block|static coroutine|coroutine witness)"
                        r"@[^{}<>@]+\.rs:\d+:\d+: \d+:\d+\}")
CLOSURE_PATH_RE = re.compile(r"\{(closure|coroutine|async block|async fn body|async closure|"
                             r"async gen block|gen block|static coroutine|coroutine witness)"
                             r"@((?:[A-Za-z_]\w*::)+\{(?:closure|coroutine)#\d+\}"
                             r"(?:::\{(?:closure|coroutine)#\d+\})*)\}")
SPAN_RE = re.compile(r"(?<![\w./-])[\w./-]+\.rs:\d+:\d+(?:: \d+:\d+)?")
PANIC_FMT_RE = re.compile(r"(?<![\w:])std::rt::panic_fmt(?![\w])")
TESTPATH_RE = re.compile(r"(?<![\w:'#])(?:[A-Za-z_]\w*::)*test::(?=(?:TestDescAndFn|TestDesc|"
                         r"StaticTestName|DynTestName|TestName|ShouldPanic|TestType|"
                         r"TestFn|StaticTestFn|StaticBenchFn|DynTestFn|DynBenchFn|"
                         r"assert_test_result|test_main_static|test_main_static_abort|Bencher|"
                         r"RunIgnored)\b)")
SRCFILE_RE = re.compile(r'source_file: const ("(?:[^"\\]|\\.)*")')
TESTNAME_RE = re.compile(r'StaticTestName\(const ("(?:[^"\\]|\\.)*")\)')
LINECOL_RE = re.compile(r"\b(start_line|start_col|end_line|end_col): const \d+_usize")
ALLOC_RE = re.compile(r"(?<![\w:])alloc(\d+)(?!\w)")
STR = r'"(?:[^"\\]|\\.)*"'
IMPLSEG = r'<impl "(?:[^"\\]|\\.)*">'
SEG_FIRST = rf"(?:{IMPLSEG}|[A-Za-z_]\w*)"
SEG_REST = rf"(?:{IMPLSEG}|[A-Za-z_]\w*|\{{\w+#\d+\}}|promoted\[\d+\])"
TOKEN_RE = re.compile(rf"{STR}|(?<![\w:'#]){SEG_FIRST}(?:::{SEG_REST})*")
SEG_SPLIT_RE = re.compile(rf"{IMPLSEG}|\{{\w+#\d+\}}|promoted\[\d+\]|[A-Za-z_]\w*")


@dataclass
class Item:
    kind: str
    lines: list
    qual: str = ""
    text: str = ""
    key: tuple = ()
    exp: tuple = ()


def split_items(text):
    items, cur, ctfe = [], None, False
    for line in text.split("\n"):
        if line.startswith("// MIR FOR CTFE"):
            ctfe = True
            continue
        if line.startswith("//") and cur is None:
            continue
        m = ITEM_RE.match(line)
        if m:
            cur = Item(("ctfe " if ctfe else "") + m.group(1), [line])
            items.append(cur)
            ctfe = False
        elif cur is not None:
            cur.lines.append(line)
    for it in items:
        while it.lines and not it.lines[-1].strip():
            it.lines.pop()
    return items


def header_path(line):
    """The item path of a MIR header line (`fn a::b::<impl "...">::c(` ...)."""
    i = line.index(" ") + 1
    if line.startswith("static mut "):
        i = len("static mut ")
    depth, j = 0, i
    while j < len(line):
        c = line[j]
        if c == '"':
            j += 1
            while line[j] != '"':
                j += 2 if line[j] == "\\" else 1
        elif c in "<[{":
            depth += 1
        elif c in ">]}":
            depth -= 1
        elif depth == 0 and (c in "( =" or (c == ":" and line[j + 1:j + 2] != ":"
                                            and line[j - 1:j] != ":")):
            break
        j += 1
    return line[i:j]


def split_segs(path):
    return tuple(SEG_SPLIT_RE.findall(path))


class Side:
    """One side's built targets, source tree and normalisation state."""

    def __init__(self, name, tree):
        self.name, self.tree = name, tree
        self.src = SourceTree(tree)
        self.counts = Counter()
        self._headers = {}
        self.files = frozenset(git(tree, "ls-files", "--", "*.rs").split())
        self.workspace = set()  # the library crate names of the tree's packages
        for m in git(tree, "ls-files", "--", "Cargo.toml", "*/Cargo.toml").split():
            try:
                t = tomllib.loads((Path(tree) / m).read_text())
            except (OSError, tomllib.TOMLDecodeError):
                continue
            if "package" in t:
                name = t.get("lib", {}).get("name") or t["package"].get("name", "")
                self.workspace.add(name.replace("-", "_"))

    def impl_header(self, m):
        path, l1, c1 = m.group(1), int(m.group(2)), int(m.group(3))
        k = (path, l1, c1, m.group(4), m.group(5))
        if k in self._headers:
            return self._headers[k]
        src = self.src.text(path)
        out = m.group(0)
        if src is not None:
            lines = src.split("\n")
            l2, c2 = int(m.group(4)), int(m.group(5))
            body = "\n".join(lines[l1 - 1:l2])
            start = c1 - 1
            end = len(body) - len(lines[l2 - 1]) + c2 - 1
            text = body[start:end]
            rest = "\n".join(lines[l2 - 1:])[c2 - 1:]
            if re.match(r"(unsafe\s+)?impl\b", text):
                brace = re.search(r"[{;]", rest)
                text += rest[:brace.start()] if brace else ""
                head = " ".join(text.split())
            else:
                nxt = re.search(r"\b(?:struct|enum|union)\s+(\w+)", rest)
                head = f"derive {' '.join(text.split())} for {nxt.group(1) if nxt else '?'}"
            out = '<impl "' + head.replace("\\", "\\\\").replace('"', '\\"') + '">'
            self.counts["impl headers"] += 1
        self._headers[k] = out
        return out

    def pre(self, item, config):
        """Steps that need no path map: spans, test descriptors, allocations."""
        text = "\n".join(item.lines)
        text = IMPL_AT_RE.sub(self.impl_header, text)
        text, n = CLOSURE_RE.subn(lambda m: "{" + m.group(1) + "}", text)
        self.counts["closure spans"] += n
        # A closure of another crate is printed by its path, not its span
        # (`{closure@rizzdb_core::schema::TableDef::live_columns::{closure#0}}`): the same
        # closure is local on one side of a move between crates. Only workspace crates.
        def closure(m):
            if m.group(2).split("::")[0] not in self.workspace:
                return m.group(0)
            self.counts["closure paths"] += 1
            return "{" + m.group(1) + "}"

        text = CLOSURE_PATH_RE.sub(closure, text)
        dropped = set()
        if "TestDesc {" in text:
            for m in SRCFILE_RE.finditer(text):
                dropped.add(_unquote(m.group(1)))
            for m in TESTNAME_RE.finditer(text):
                dropped.add(_unquote(m.group(1)))
            text = SRCFILE_RE.sub('source_file: const "<file>"', text)
            text, n = LINECOL_RE.subn(lambda m: f"{m.group(1)}: const _", text)
            self.counts["test descriptors"] += 1
        text, n = _inherent_calls(text)
        self.counts["inherent impl paths"] += n
        text, n = TESTPATH_RE.subn("::test::", text)
        self.counts["test crate paths"] += n
        text, n = PANIC_FMT_RE.subn("core::panicking::panic_fmt", text)
        self.counts["std::rt::panic_fmt paths"] += n
        text, n = SPAN_RE.subn("<span>", text)
        self.counts["other spans"] += n
        text = _allocs(text, dropped, self.counts)
        item.text = text


INHERENT_RE = re.compile(r"(?<![\w:'#])(?:[A-Za-z_]\w*::)*<impl (?!\")")


def _inherent_calls(text):
    """`module::<impl Type>::m` and `module::<impl Trait for Type>::m` (how rustc names an item
    of an `impl` block that is not in the module of its type) become `Type::m` and
    `<Type as Trait>::m` (how it names them when the block is there)."""
    out, pos, n = [], 0, 0
    for m in INHERENT_RE.finditer(text):
        if m.start() < pos:
            continue
        i, depth = m.end(), 1
        while i < len(text) and depth:
            depth += text[i] == "<"
            depth -= text[i] == ">" and text[i - 1] != "-"
            i += 1
        if depth or not text.startswith("::", i):
            continue
        inner, depth, k = text[m.end():i - 1], 0, 0
        split = None
        while k < len(inner):
            c = inner[k]
            depth += c in "<(["
            depth -= c in ">)]" and inner[k - 1:k] != "-"
            if depth == 0 and inner.startswith(" for ", k):
                split = k
                break
            k += 1
        if split is not None:
            inner = f"<{inner[split + 5:]} as {inner[:split]}>"
        else:
            # A generic type is named with a turbofish in a path (`W::<u8>::c`), as rustc
            # prints it when the block is in the type's module.
            g = re.match(r"(?:[A-Za-z_]\w*::)*[A-Za-z_]\w*<", inner)
            if g:
                inner = inner[:g.end() - 1] + "::" + inner[g.end() - 1:]
        out += [text[pos:m.start()], inner]
        pos, n = i, n + 1
    out.append(text[pos:])
    return "".join(out), n


def _unquote(s):
    try:
        return bytes(s[1:-1], "utf-8").decode("unicode_escape").encode("latin-1")
    except (UnicodeDecodeError, UnicodeEncodeError):
        return s[1:-1].encode()


def _allocs(text, dropped, counts):
    """Allocation ids renamed by first use; the item's dumps sorted by the new names; dumps of
    a dropped string removed."""
    lines = text.split("\n")
    main, dumps, cur = [], {}, None
    for line in lines:
        m = re.match(r"^alloc(\d+) \(", line)
        if m:
            cur = [line]
            dumps[m.group(1)] = cur
            if line.rstrip().endswith("{}"):
                cur = None
            continue
        if cur is not None:
            cur.append(line)
            if line == "}":
                cur = None
            continue
        main.append(line)
    if not dumps and "alloc" not in text:
        return text
    names, order = {}, []

    def name(m):
        k = m.group(1)
        if k not in names:
            names[k] = f"alloc{len(names)}"
            order.append(k)
        return names[k]

    body = ALLOC_RE.sub(name, "\n".join(main))
    out, k = [], 0
    while k < len(order):
        d = dumps.get(order[k])
        k += 1
        if d is None:
            continue
        if dropped and _dump_bytes(d) in dropped:
            counts["dropped string dumps"] += 1
            continue
        out.append(ALLOC_RE.sub(name, "\n".join(d)))
    rest = []
    for key, d in dumps.items():
        if key in names:
            continue
        if dropped and _dump_bytes(d) in dropped:
            counts["dropped string dumps"] += 1
            continue
        rest.append(re.sub(r"^alloc\d+ ", "", "\n".join(d)))
    for k, d in enumerate(sorted(rest)):  # strings printed inline: ordered by content
        out.append(f"alloc{len(names) + k} {d}")
    counts["allocations"] += len(names)
    return "\n".join([body, *out])


def _resort(text):
    """The allocation dumps that the body does not name (sorted by content in `_allocs`)
    sorted again, after the location rule changed their content."""
    m = re.search(r"^alloc\d+ \(", text, re.MULTILINE)
    if m is None:
        return text
    body, blocks = text[:m.start()], re.split(r"\n(?=alloc\d+ \()", text[m.start():])
    named = set(ALLOC_RE.findall(body))
    for b in blocks:  # a dump can name another (a pointer inside it)
        named |= set(ALLOC_RE.findall(b.split("\n", 1)[1] if "\n" in b else ""))
    rest = [k for k, b in enumerate(blocks) if ALLOC_RE.match(b).group(1) not in named]
    if len(rest) < 2:
        return text
    nums = sorted(ALLOC_RE.match(blocks[k]).group(1) for k in rest)
    contents = sorted(re.sub(r"^alloc\d+ ", "", blocks[k]) for k in rest)
    for k, num, c in zip(sorted(rest), sorted(nums, key=int), contents, strict=True):
        blocks[k] = f"alloc{num} {c}"
    return body + "\n".join(blocks)


def _dump_bytes(dump):
    data = bytearray()
    for line in dump[1:-1]:
        parts = line.split("│")
        hexpart = parts[1] if len(parts) == 3 else parts[0]
        for tok in hexpart.split():
            if not re.fullmatch(r"[0-9a-f]{2}", tok):
                return None
            data.append(int(tok, 16))
    return bytes(data)


class Canon:
    """A path printed through a re-export (rustc prints an item of another crate by its
    shortest visible path, `rizzdb_column::DeltaRoot`) becomes its definition path
    (`rizzdb_column::view::DeltaRoot`): its module segments are resolved in the side's source
    tree by `check-move.py`'s resolver (unconditional definitions and explicit imports
    before globs; a name a module-level macro invocation makes, `agg_builders!`'s `sum`, is
    defined there). It stops where a name has more than one binding (a `use` under a `cfg`
    beside another binding) or cannot be resolved (a macro invocation the resolver cannot
    read): the path is then compared as printed, and the place is listed in the output."""

    def __init__(self, db, crates):
        self.db, self.crates, self.cache = db, crates, {}
        self.stops = {}  # printed path -> why its resolution stopped

    def __call__(self, segs):
        if segs[0] not in self.crates:
            return segs
        hit = self.cache.get(segs)
        if hit is not None:
            return hit
        cur, i = (segs[0],), 1
        while i < len(segs) and segs[i][:1].isidentifier() and self.db.info(cur) is not None:
            res = self.db.resolve_def(cur, segs[i])
            defs = {p for p, how in res if how == "def"}
            unsure = sorted(p for p, how in res if how == "unresolved")
            if unsure or len(defs) > 1:
                why = self.db.unresolved.get(unsure[0]) if unsure else \
                    "it has more than one binding: " + ", ".join(sorted(defs))
                self.stops["::".join(segs)] = why
            if unsure or len(defs) != 1:
                break
            cur = tuple(next(iter(defs)).split("::"))
            i += 1
        out = cur + segs[i:]
        self.cache[segs] = out
        return out


RSFILE_RE = re.compile(rb"([\w./-]+\.rs)(?::\d+){0,2}")
STRCONST_RE = re.compile(r'const (b?)"((?:[^"\\]|\\.)*)"')
DUMP_RE = re.compile(r"^(alloc\d+) \(size: \d+, align: \d+\) \{\n((?:.*\n)*?)\}$", re.MULTILINE)


def _lit_bytes(body, is_bytes):
    """The bytes of a MIR string literal's body (`\\xNN`, `\\n`, `\\'`... escapes)."""
    out, i = bytearray(), 0
    simple = {"n": 10, "t": 9, "r": 13, "0": 0, "\\": 92, "'": 39, '"': 34}
    while i < len(body):
        c = body[i]
        if c == "\\" and i + 1 < len(body):
            e = body[i + 1]
            if e == "x":
                out.append(int(body[i + 2:i + 4], 16))
                i += 4
                continue
            if e == "u":
                j = body.index("}", i)
                out += chr(int(body[i + 3:j], 16)).encode()
                i = j + 1
                continue
            out.append(simple.get(e, ord(e)))
            i += 2
            continue
        out += c.encode() if not is_bytes else bytes([ord(c)])
        i += 1
    return bytes(out)


def _template_pieces(data):
    """A compiled format template (`b"\\x06gr\\xc3\\xbcn \\xc0\\x08 at t.rs\\x00"`) as
    [("text", piece), ("raw", bytes)]: a byte below 0x80 is the length of the literal piece
    after it, `\\xc0` a plain argument, `\\x00` the end; from any other header byte on the
    rest is one raw chunk (compared as it is). None if it is not such a template."""
    out, i = [], 0
    while i < len(data):
        b = data[i]
        if b == 0:
            out.append(("raw", data[i:]))
            return out
        if b < 0x80:
            if i + 1 + b > len(data):
                return None
            out.append(("text", data[i + 1:i + 1 + b]))
            i += 1 + b
        elif b == 0xC0:
            out.append(("raw", b"\xc0"))
            i += 1
        else:
            out.append(("raw", data[i:]))
            return out
    return out


def _escaped(out):
    text = out.decode("utf-8", "backslashreplace").replace("\\", "\\\\").replace('"', '\\"')
    return re.sub(r"[\x00-\x1f\x7f]", lambda m: f"\\x{ord(m.group(0)):02x}", text)


def _utf8(data):
    try:
        data.decode("utf-8")
    except UnicodeDecodeError:
        return False
    return True


class Mapper:
    """Qualifies local paths, resolves re-exports and maps the old side's paths to the new
    tree."""

    def __init__(self, toplevel, quals, pmap, canon, files=frozenset(), mods=frozenset(),
                 target=None):
        self.toplevel, self.quals, self.pmap, self.canon = toplevel, quals, pmap, canon
        self.files, self.mods = files, mods  # the side's `.rs` files; its module paths
        # The run's own target directory of this side (`env!("CARGO_BIN_EXE_x")` is a path in
        # it, `WORK/target/before-test-x/debug/x`): one per side and target, by design.
        self.target_re = re.compile(re.escape(str(target).encode()) + rb"/[\w.-]+") \
            if target is not None else None
        self.located = 0

    def _located(self, data, template=False):
        """`data` with every source file path of the side made `<file>` and a module path
        (`module_path!()`) mapped to the new tree, or None when it holds neither: the
        strings `file!()`, `module_path!()` and the assertion macros put in the code. A
        compiled format template (a byte string or allocation dump that is not UTF-8 text) is
        read piece by piece: each literal piece is normalised so, its length byte (which
        follows the path's length) becomes `<n>`, a plain argument header `\\xc0` stays; at a
        header byte it cannot read it stops, and the rest is compared as it is."""
        if template and not _utf8(data):
            pieces = _template_pieces(data)
            if pieces is not None:
                out, hit = [], False
                for kind, chunk in pieces:
                    if kind == "text":
                        loc = self._located_bytes(chunk)
                        hit = hit or loc is not None
                        out.append(b"<n>" + (loc if loc is not None else chunk))
                    else:
                        out.append(chunk)
                return _escaped(b"".join(out)) if hit else None
        out = self._located_bytes(data)
        return _escaped(out) if out is not None else None

    def _located_bytes(self, data):
        """`data` with the side's files and target directory made `<file>` and `<target>` and
        its module paths mapped, or None when it holds none of them."""
        hit = False

        def file(m):
            nonlocal hit
            if m.group(1).decode() in self.files:
                hit = True
                return b"<file>"  # with its `:LINE:COL`, if any
            return m.group(0)

        out = RSFILE_RE.sub(file, data)
        if self.target_re is not None:
            out, n = self.target_re.subn(b"<target>", out)
            hit = hit or n > 0

        def module(m):
            nonlocal hit
            segs = tuple(m.group(0).decode().split("::"))
            for k in range(len(segs), 0, -1):
                if segs[:k] in self.mods:
                    hit = True
                    return ("<module " + "::".join(apply_map(self.pmap, segs[:k]) + segs[k:])
                            + ">").encode()
            return m.group(0)

        if out.strip() and re.fullmatch(rb"[A-Za-z_]\w*", out):
            out = module(re.fullmatch(rb".*", out))  # `module_path!()` at a crate root
        else:
            out = re.sub(rb"(?<![\w:])[A-Za-z_]\w*(?:::[A-Za-z_]\w*)+", module, out)
        return out if hit else None

    def locations(self, text):
        """Location strings normalised: a string or byte-string constant, or an allocation
        dump, that holds a source file path or is a module path; for a compiled format
        template (`b"\\xc0\\' at FILE:LINE"`) its piece-length bytes and the array lengths
        `[u8; N]` and `::<N, ` of that template too, since they follow the path's length."""
        lengths = set()

        def const(m):
            data = _lit_bytes(m.group(2), bool(m.group(1)))
            loc = self._located(data, bool(m.group(1)))
            if loc is None:
                return m.group(0)
            self.located += 1
            if m.group(1):
                lengths.add(len(data))
            return f'const {m.group(1)}"<located {loc}>"'

        text = STRCONST_RE.sub(const, text)

        def dump(m):
            data = _dump_bytes(["", *m.group(2).rstrip("\n").split("\n"), ""])
            loc = self._located(data, True) if data is not None else None
            if loc is None:
                return m.group(0)
            self.located += 1
            lengths.add(len(data))
            return f'{m.group(1)} (located "{loc}")'

        text = DUMP_RE.sub(dump, text)
        text = _resort(text)
        for n in lengths:
            text = re.sub(rf"\[u8; {n}\]", "[u8; <located>]", text)
            text = re.sub(rf"::<{n}, ", "::<<located>, ", text)
        return text

    def segs(self, qual, path):
        return self.canon((qual,) + split_segs(path))

    def path(self, qual, segs, local):
        if local:
            segs = (qual,) + segs
        return apply_map(self.pmap, self.canon(segs))

    def text(self, qual, text):
        top = self.toplevel.get(qual, set())
        text = self.locations(text)

        def repl(m):
            s = m.group(0)
            if s[0] == '"':
                if text[max(0, m.start() - 21):m.start()] == "StaticTestName(const ":
                    return '"' + "::".join(self.path(qual, split_segs(s[1:-1]), True)) + '"'
                return s
            segs = split_segs(s)
            first = segs[0]
            if first.startswith("<impl"):
                local = True
            elif first in top:
                if len(segs) == 1:
                    after = text[m.end():m.end() + 2]
                    if (after.startswith(":") and after != "::") or \
                            text[max(0, m.start() - 6):m.start()] == "debug ":
                        return s
                local = True
            elif first in self.quals:
                local = False
            else:
                return s
            return "::".join(self.path(qual, segs, local))

        # An item at a crate's root is printed by its bare name in its own header (`const
        # SEED_VAR: &str`); it is qualified like every other path (a module that became the
        # root of a crate of its own is `rizzdb_model::seed::SEED_VAR` before it).
        hm = re.match(r"(const|static mut|static) ([A-Za-z_]\w*):", text)
        if hm and hm.group(2) in top:
            name = "::".join(self.path(qual, (hm.group(2),), True))
            text = f"{hm.group(1)} {name}{text[hm.end(2):]}"
        m = re.search(r"^alloc\d+ \(", text, re.MULTILINE)
        if m is None:
            return TOKEN_RE.sub(repl, text)
        # In allocation dumps only the header (`alloc0 (static: PATH, ...`) holds paths.
        out = [TOKEN_RE.sub(repl, text[:m.start()])]
        for line in text[m.start():].split("\n"):
            out.append(TOKEN_RE.sub(repl, line) if line.startswith("alloc") else line)
        return out[0] + "\n".join(out[1:])


# ------------------------------------------------------------------------------------------
# The check
# ------------------------------------------------------------------------------------------


class Run:
    def __init__(self, repo, rev, configs, only, work, keep, out=print, extra=()):
        self.repo, self.configs, self.only = repo, configs, only
        self.extra = list(extra)
        self.work, self.keep, self.out = Path(work), keep, out
        self.rev = git(repo, "rev-parse", "--verify", rev + "^{commit}").strip()
        parents = git(repo, "rev-list", "--parents", "-n", "1", self.rev).split()[1:]
        if len(parents) != 1:
            raise UsageError("a move is a commit with exactly one parent")
        self.parent = parents[0]
        self.subject = git(repo, "log", "-1", "--format=%s", self.rev).strip()
        self.builds = []
        self.failures = []
        self.disk_kb = 0
        self.located = 0

    # -- setup --

    def changed(self):
        old, new, renames = [], [], []
        out = git(self.repo, "show", "-M", "--name-status", "--format=", self.rev)
        for line in out.splitlines():
            parts = line.split("\t")
            if not line.strip():
                continue
            st = parts[0][0]
            if st in "RC":
                old.append(parts[1])
                new.append(parts[2])
                renames.append((parts[1], parts[2]))
            elif st == "D":
                old.append(parts[1])
            elif st == "A":
                new.append(parts[1])
            else:
                old.append(parts[1])
                new.append(parts[1])
        return old, new, renames

    def seeds(self):
        out = git(self.repo, "log", "-1", "--format=%(trailers:key=Move-Rewrites,valueonly)",
                  self.rev)
        seeds = []
        for raw in (x for x in re.split(r"[,\s]+", out) if x):
            m = re.match(r"^((?:\w+::)+)=((?:\w+::)+)(?:@\S+)?$", raw)
            if m and m.group(1).split("::")[0] not in ("crate", "self", "super"):
                seeds.append((tuple(m.group(1)[:-2].split("::")),
                              tuple(m.group(2)[:-2].split("::"))))
        return seeds

    def worktree(self, name, rev):
        path = self.work / name
        if path.exists():
            git(self.repo, "worktree", "remove", "--force", str(path))
        git(self.repo, "worktree", "add", "--detach", "-q", str(path), rev)
        return path

    def cleanup(self):
        tdir = self.work / "target"
        if tdir.exists():
            r = subprocess.run(["du", "-sk", str(tdir)], capture_output=True, text=True,
                               check=False)
            if r.returncode == 0 and r.stdout.split():
                self.disk_kb = int(r.stdout.split()[0])
            if not self.keep:
                shutil.rmtree(tdir, ignore_errors=True)
        if self.keep:
            return
        for name in ("before", "after"):
            path = self.work / name
            if path.exists():
                subprocess.run(["git", "worktree", "remove", "--force", str(path)],
                               cwd=self.repo, capture_output=True, check=False)
        subprocess.run(["git", "worktree", "prune"], cwd=self.repo, capture_output=True,
                       check=False)

    # -- builds --

    def build(self, side, tree, target, config):
        cmd = ["cargo", "rustc", "-q", "--locked", "-p", target.pkg]
        if target.kind == "lib":
            flags = CONFIGS[config]
            if config == "testing" and "testing" not in features_of(tree, target):
                flags = ()  # built as a dependency of a `testing` build is: without it
            cmd += ["--lib", *flags]
        else:
            cmd += [f"--{target.kind}", target.name]
            if target.features:
                cmd += ["--features", ",".join(target.features)]
        cmd += ["--", *FLAGS, *self.extra]
        # One target directory per side and crate: `RUSTC_BOOTSTRAP` stays constant in it (a
        # change dirties every build script that reads it), and a dependency the commit changes
        # is never taken from the other side's build.
        tdir = self.work / "target" / f"{side}-{target.qual.replace('#', '-')}"
        env = dict(os.environ, CARGO_TARGET_DIR=str(tdir), RUSTC_BOOTSTRAP=target.crate)
        out = self.work / "mir" / f"{config}-{side}-{target.qual.replace('#', '-')}.mir"
        out.parent.mkdir(parents=True, exist_ok=True)
        t0 = time.monotonic()
        with open(out, "w") as fh:
            r = subprocess.run(cmd, cwd=tree, stdout=fh, stderr=subprocess.PIPE, text=True,
                               env=env, check=False)
        dt = time.monotonic() - t0
        self.builds.append((config, side, target.label(), dt))
        if r.returncode != 0:
            tail = "\n".join(r.stderr.strip().splitlines()[-12:])
            return None, f"{' '.join(cmd)} (in {side}) failed:\n{tail}"
        return out.read_text(), None

    def wanted(self, tree, target, config):
        if target.kind == "test":
            return config == "test"
        if target.kind == "bin":
            return config == "dev"
        return True

    # -- main --

    def run(self):
        t0 = time.monotonic()
        self.out(f"check-mir: {self.rev[:12]} {self.subject}")
        self.out(f"parent: {self.parent[:12]}")
        old_paths, new_paths, renames = self.changed()
        self.work.mkdir(parents=True, exist_ok=True)
        try:
            before = self.worktree("before", self.parent)
            after = self.worktree("after", self.rev)
            sides = {"before": Side("before", before), "after": Side("after", after)}
            targets = {"before": touched_targets(before, old_paths, self.only),
                       "after": touched_targets(after, new_paths, self.only)}
            # A target touched on one side is built on the other too, where it exists.
            for a, b, tree in (("before", "after", after), ("after", "before", before)):
                for qual, t in list(targets[a].items()):
                    if qual not in targets[b]:
                        other = touched_targets(tree, [t.root], self.only)
                        targets[b].update(other)
            for s in ("before", "after"):
                labels = ", ".join(t.label() for t in targets[s].values()) or "-"
                self.out(f"targets {s}: {labels}")
            unions = sorted({(package_dir(before, o).name, package_dir(after, n).name)
                             for o, n in renames
                             if package_dir(before, o) and package_dir(after, n)
                             and package_dir(before, o).name != package_dir(after, n).name})
            for a, b in unions:
                self.out(f"union: {a} -> {b} (files renamed across packages)")
            if not targets["before"] and not targets["after"]:
                raise UsageError("the commit touches no Rust package")
            self.out("rustc: RUSTC_BOOTSTRAP=<crate> cargo rustc --locked -p <package> "
                     "<target> <config> -- " + " ".join(FLAGS + tuple(self.extra)))
            repo = cm.Repo(self.repo)
            for (s, side), rev in zip(sides.items(), (self.parent, self.rev), strict=True):
                db = cm.tree_db(repo, rev)
                libs = set()
                for t in targets[s].values():
                    side.src.add_target(t)
                    if t.kind == "lib":
                        db.module_of(t.root)
                        libs.add(t.crate)
                side.canon = Canon(db, libs)
            quals = set(targets["before"]) | set(targets["after"])
            pmap, errors = infer_map(sides["before"].src, sides["after"].src, self.seeds(),
                                     renames)
            for e in errors:
                self.failures.append(f"path map: {e}")
            self.print_map(pmap)
            for s, side in sides.items():
                for m in side.src.missing:
                    self.out(f"note: {s}: module file not found: {m}")
            result = self.compare(sides, targets, pmap, quals)
        finally:
            self.cleanup()
        return self.verdict(result, time.monotonic() - t0)

    def print_map(self, pmap):
        groups = {}
        for p, q in sorted(pmap.items()):
            groups.setdefault(("::".join(p[:-1]), "::".join(q[:-1])), []).append(p[-1])
        self.out(f"== path map ({len(pmap)} items whose path changed)")
        for (a, b), names in sorted(groups.items()):
            shown = ", ".join(names[:8]) + (", ..." if len(names) > 8 else "")
            self.out(f"  {a} -> {b}: {len(names)} ({shown})")

    def compare(self, sides, targets, pmap, quals):
        before, after = sides["before"], sides["after"]
        total_keys, crates = set(), set()
        diffs = 0
        impl_moves = {}
        for config in self.configs:
            items = {"before": [], "after": []}
            for s, side in sides.items():
                for t in targets[s].values():
                    if not self.wanted(side.tree, t, config):
                        continue
                    text, err = self.build(s, side.tree, t, config)
                    if err:
                        self.failures.append(f"[{config}] build: {err}")
                        continue
                    crates.add(t.label())
                    for it in split_items(text):
                        it.qual = t.qual
                        side.pre(it, config)
                        items[s].append(it)
            if any(f.startswith(f"[{config}] build:") for f in self.failures):
                continue
            # Each side qualifies the root-level names of its own tree: a module that leaves a
            # crate still built is local (`scan_stats::X`) only on the side that had it.
            mapper_old = Mapper(before.src.toplevel, quals, pmap, before.canon, before.files,
                                before.src.modules, self.work / "target")
            mapper_new = Mapper(after.src.toplevel, quals, {}, after.canon, after.files,
                                after.src.modules, self.work / "target")
            for s, mp, src in (("before", mapper_old, before.src), ("after", mapper_new,
                                                                    after.src)):
                kept = []
                for it in items[s]:
                    segs = mp.segs(it.qual, header_path(it.text.split("\n", 1)[0]))
                    if config == "test" and _harness(it, segs):
                        continue
                    it.key = segs
                    it.exp = apply_map(mp.pmap, segs)
                    kept.append(it)
                items[s] = kept
            self.mapper_new = mapper_new
            self.mappers = (mapper_old, mapper_new)
            kmap = self.key_map(items, before.src, after.src, mapper_old, impl_moves)
            full = dict(pmap)
            full.update(kmap)
            mapper_old.pmap = full
            old, new = {}, {}
            for s, mp, store in (("before", mapper_old, old), ("after", mapper_new, new)):
                for it in items[s]:
                    k = (it.kind, apply_map(mp.pmap, it.key))
                    store.setdefault(k, Counter())[mp.text(it.qual, it.text)] += 1
            self.located += mapper_old.located + mapper_new.located
            total_keys |= {(config,) + k for k in old} | {(config,) + k for k in new}
            for k in sorted(set(old) | set(new)):
                a, b = old.get(k), new.get(k)
                name = f"[{config}] {k[0]} {'::'.join(k[1])}"
                if a == b:
                    continue
                diffs += 1
                if a is None:
                    self.failures.append(f"{name}: only after the commit")
                elif b is None:
                    self.failures.append(f"{name}: only before the commit")
                else:
                    x = sorted((a - b).elements())
                    y = sorted((b - a).elements())
                    d = difflib.unified_diff((x[0] if x else "").split("\n"),
                                             (y[0] if y else "").split("\n"),
                                             "before", "after", n=1, lineterm="")
                    lines = list(d)[:30]
                    self.failures.append(f"{name}: body differs\n      "
                                         + "\n      ".join(lines))
        if impl_moves:
            groups = Counter(impl_moves.values())
            self.out(f"== impl blocks re-homed ({sum(groups.values())} bodies)")
            for (a, b), n in sorted(groups.items()):
                self.out(f"  {a} -> {b}: {n}")
        counts = before.counts + after.counts
        counts["location strings"] += self.located
        self.out("== normalised: " + ", ".join(f"{k} {v}" for k, v in sorted(counts.items())))
        stops = [(s, p, why) for s, side in (("before", before), ("after", after))
                 for p, why in sorted(side.canon.stops.items())]
        if stops:
            # Fail closed: such a path is compared as rustc printed it, so a re-export that is
            # not the same place on both sides is a difference.
            self.out(f"== paths whose re-exports were not followed ({len(stops)}; compared as "
                     "printed)")
            for s, p, why in stops[:20]:
                self.out(f"  {s}: {p}: {why}")
        return len(total_keys), len(crates), diffs

    def key_map(self, items, oldsrc, newsrc, mapper_old, impl_moves):
        """Paths of MIR items (impl methods, whose blocks have no name) mapped by their path
        below the module where the named-item map does not place them."""
        new_keys = {}
        for it in items["after"]:
            new_keys.setdefault((it.kind, it.exp), []).append(it)
        old_exps = {(it.kind, it.exp) for it in items["before"]}

        def tail(segs, mods):
            for k in range(len(segs) - 1, 0, -1):
                if segs[:k] in mods:
                    return segs[:k], segs[k:]
            return (), segs

        by_tail = {}
        for kind, segs in new_keys:
            if (kind, segs) in old_exps:
                continue
            mod, rest = tail(segs, newsrc.modules)
            by_tail.setdefault((kind, rest), []).append(segs)
        kmap = {}
        for it in items["before"]:
            if (it.kind, it.exp) in new_keys or it.key in kmap:
                continue
            mod, rest = tail(it.key, oldsrc.modules)
            cands = sorted(set(by_tail.get((it.kind, rest), [])))
            if len(cands) > 1:
                mine = mapper_old.text(it.qual, it.text)
                cands = [c for c in cands if any(
                    self.mapper_new.text(n.qual, n.text) == mine for n in new_keys[(it.kind, c)])]
            if len(cands) == 1:
                kmap[it.key] = cands[0]
                nmod, _ = tail(cands[0], newsrc.modules)
                impl_moves[(it.kind, it.key)] = ("::".join(mod), "::".join(nmod))
        return kmap

    def verdict(self, result, elapsed):
        n, m, _ = result
        build = sum(b[3] for b in self.builds)
        self.out(f"time: {elapsed:.0f} s ({len(self.builds)} builds, {build:.0f} s); target "
                 f"directories: {self.disk_kb / 1048576:.1f} GB"
                 + (" (kept)" if self.keep else " (removed)"))
        if self.failures:
            self.out(f"== differences ({len(self.failures)})")
            for f in self.failures:
                self.out(f"  {f}")
            self.out(f"check-mir: NOT EQUAL ({len(self.failures)} differences)")
            return 1
        self.out(f"check-mir: EQUAL ({n} items in {m} crates \u00d7 {len(self.configs)} "
                 "configurations)")
        return 0


def _harness(it, segs):
    """The test harness's `main` and its promoted list of tests."""
    if len(segs) == 2 and segs[1] == "main" and it.kind == "fn":
        return "test_main_static" in it.text
    return len(segs) == 3 and segs[1] == "main" and segs[2].startswith("promoted[")


# ------------------------------------------------------------------------------------------
# Self-test
# ------------------------------------------------------------------------------------------

CARGO = ('[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2024"\n\n'
         '[features]\ntesting = []\nfast = []\n')
WS = '[workspace]\nresolver = "3"\nmembers = ["crates/*"]\n'
SYNC = """//! Sync.

/// A stand-in for loom's ordering.
#[derive(Debug, Clone, Copy)]
pub enum Ordering {
    /// Relaxed.
    Relaxed,
}
"""
A = """//! A.

use crate::sync::Ordering;
use std::sync::atomic::*;

/// The limit.
pub const LIMIT: u32 = 7;

/// Which ordering.
pub fn which() -> String {
    format!("{:?}", Ordering::Relaxed)
}

/// Classifies.
pub fn classify(x: u32) -> u32 {
    match x {
        LIMIT => 20,
        _ => 30,
    }
}

/// A tuple.
pub fn tup() -> String {
    let t = (1,);
    format!("{t:?}")
}

/// Atomic.
pub fn n() -> u32 {
    AtomicU32::new(3).into_inner() + helper()
}

fn helper() -> u32 {
    1
}

/// A guard.
pub struct Guard(pub u32);

impl Guard {
    /// One.
    pub fn one(&self) -> u32 {
        self.0 + 1
    }

    /// Two.
    pub fn two(&self) -> u32 {
        self.0 * 2
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.0 = 9;
    }
}

/// Bounded.
pub struct W<T>(pub T);

impl<T: Copy> W<T> {
    /// Copy.
    pub fn c(&self) -> u32 {
        1
    }
}

impl<T: Clone> W<T> {
    /// Clone.
    pub fn d(&self) -> u32 {
        2
    }
}

impl Default for Guard {
    fn default() -> Self {
        Guard(5)
    }
}

/// Calls into the impl blocks.
pub fn calls() -> u32 {
    Guard::default().two() + Guard(1).one()
}

/// Drops two.
pub fn two_guards() -> u32 {
    let a = Guard(1);
    let b = Guard(2);
    drop(a);
    drop(b);
    3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adds() {
        assert_eq!(Guard(1).one(), 2);
        assert!(module_path!().ends_with("tests"), concat!("at ", file!(), ":", line!()));
    }
}
"""
B = """//! B.

fn helper() -> u32 {
    2
}

/// Uses b's helper.
pub fn hb() -> u32 {
    helper()
}
"""
S1 = "//! S1.\n\n/// V.\npub fn v() -> u32 {\n    1\n}\n"
S2 = "//! S2.\n\n/// V.\npub fn v() -> u32 {\n    2\n}\n"
LIB = ("//! Demo.\n\npub mod a;\npub mod b;\npub mod s1;\npub mod s2;\npub mod sync;\n\n"
       "/// Caller.\npub fn call() -> u32 {\n    s1::v() + s2::v()\n}\n")
BASE = {"Cargo.toml": WS, "crates/demo/Cargo.toml": CARGO, "crates/demo/src/lib.rs": LIB,
        "crates/demo/src/a.rs": A, "crates/demo/src/b.rs": B, "crates/demo/src/sync.rs": SYNC,
        "crates/demo/src/s1.rs": S1, "crates/demo/src/s2.rs": S2}
D = "crates/demo/src/"
GUARD_IMPL = ("impl Drop for Guard {\n    fn drop(&mut self) {\n        self.0 = 9;\n    }\n}\n"
              "\n")
FN_N = "/// Atomic.\npub fn n() -> u32 {\n    AtomicU32::new(3).into_inner() + helper()\n}\n\n"
MOVED = ("//! Moved.\n\nuse super::helper;\nuse std::sync::atomic::*;\n\n" + FN_N.rstrip("\n")
         + "\n")
SPLIT_A = A.replace("    /// Two.\n    pub fn two(&self) -> u32 {\n        self.0 * 2\n    }\n", "") \
    .replace("        self.0 + 1\n    }\n\n}", "        self.0 + 1\n    }\n}")
DEFAULT_IMPL = "impl Default for Guard {\n    fn default() -> Self {\n        Guard(5)\n    }\n}\n\n"
SPLIT_A = SPLIT_A.replace(DEFAULT_IMPL, "")
SPLIT_CHILD = ("//! Two.\n\nuse super::Guard;\n\nimpl Guard {\n    /// Two.\n    pub fn two(&self) -> "
               "u32 {\n        self.0 * 2\n    }\n}\n\n" + DEFAULT_IMPL.rstrip("\n") + "\n")
TESTS_PARENT = A[:A.index("#[cfg(test)]")] + "#[cfg(test)]\nmod tests;\n"
TESTS_FILE = ("use super::*;\n\n#[test]\nfn adds() {\n    assert_eq!(Guard(1).one(), 2);\n"
              "    assert!(module_path!().ends_with(\"tests\"), concat!(\"at \", file!(), \":\", line!()));\n"
              "}\n")
ZCARGO = '[package]\nname = "zeta"\nversion = "0.1.0"\nedition = "2024"\n'
ZLIB = "//! Zeta.\n\npub mod inner;\n\n/// Z.\npub fn z() -> u32 {\n    inner::k() + 1\n}\n"
ZINNER = ("//! Inner.\n\n/// K.\npub fn k() -> u32 {\n    4\n}\n\n/// Where.\npub fn here() -> String {\n"
          "    format!(concat!(\"{} at \", file!(), \":\", line!(), \" in \", module_path!()), 1)\n}\n")
FOLD_BASE = dict(BASE, **{
    "crates/zeta/Cargo.toml": ZCARGO, "crates/zeta/src/lib.rs": ZLIB,
    "crates/zeta/src/inner.rs": ZINNER,
    "crates/demo/Cargo.toml": CARGO.replace("[features]", '[dependencies]\nzeta = { path = '
                                            '"../zeta" }\n\n[features]'),
    "crates/demo/src/b.rs": B + "\n/// Uses zeta.\npub fn uz() -> u32 {\n    zeta::z()\n}\n"})
FOLD = {"crates/zeta/Cargo.toml": None, "crates/zeta/src/lib.rs": None,
        "crates/zeta/src/inner.rs": None,
        D + "zeta/mod.rs": ZLIB, D + "zeta/inner.rs": ZINNER,
        "crates/demo/Cargo.toml": CARGO,
        D + "lib.rs": LIB.replace("pub mod sync;\n", "pub mod sync;\npub mod zeta;\n"),
        D + "b.rs": B + "\n/// Uses zeta.\npub fn uz() -> u32 {\n    crate::zeta::z()\n}\n"}
FOLD_TRAILER = "Move-Rewrites: zeta::=demo::zeta::@crates/zeta/src/*\n"

# A method call resolves through the trait in scope, which `check-move.py` does not follow.
TRAIT = ("//! T{n}.\n\n/// Describes.\npub trait Describe {{\n    /// Describes.\n    fn describe(&self)"
         " -> u32;\n}}\n\nimpl Describe for u32 {{\n    fn describe(&self) -> u32 {{\n        {n}\n    }}\n}}\n")
FN_D = "/// D.\npub fn d() -> u32 {\n    5u32.describe()\n}\n"
TRAIT_A = "//! A.\n\nuse crate::t1::Describe;\n\n/// E.\npub fn e() -> u32 {\n    6u32.describe()\n}\n\n" \
    + FN_D
TRAIT_B = "//! B.\n\nuse crate::t2::Describe;\n\n/// F.\npub fn f() -> u32 {\n    7u32.describe()\n}\n"
TRAIT_BASE = dict(BASE, **{D + "lib.rs": "//! Demo.\n\npub mod a;\npub mod b;\npub mod t1;\npub mod t2;\n",
                           D + "a.rs": TRAIT_A, D + "b.rs": TRAIT_B, D + "t1.rs": TRAIT.format(n=1),
                           D + "t2.rs": TRAIT.format(n=2)})
for _f in ("s1.rs", "s2.rs", "sync.rs"):
    del TRAIT_BASE[D + _f]

# Finding 6b of the second code review: a generic inherent `impl` moved to a child file; the
# caller in the type's module is printed `W::<u8>::c` before and `<impl W<u8>>::c` after.
W_COPY = "impl<T: Copy> W<T> {\n    /// Copy.\n    pub fn c(&self) -> u32 {\n        1\n    }\n}\n\n"
W_CALLER = "\n/// Calls `c`.\npub fn cc() -> u32 {\n    W(1u8).c()\n}\n"
W_BASE = dict(BASE, **{D + "a.rs": A + W_CALLER})
W_CHILD = "//! Copy.\n\nuse super::W;\n\n" + W_COPY.rstrip("\n") + "\n"
# Finding 6a: a root-level module leaves a crate that is still built (`0bab2ae`: `scan_stats`
# from `rizzdb-txn` to `rizzdb-lsm`); its local paths (`stats::k`) are crate-qualified by the
# old side's own tree.
STATS = ("//! Stats.\n\n/// K.\npub fn k() -> u32 {\n    4\n}\n\n/// Kk.\npub fn kk() -> u32 {\n"
         "    k() + 1\n}\n\n/// Names.\npub const NAMES: [&str; 2] = [\"a\", \"b\"];\n\n"
         "/// Name.\npub fn name(i: usize) -> &'static str {\n    NAMES[i]\n}\n\n#[cfg(test)]\n"
         "mod tests {\n    #[test]\n    fn kk() {\n        assert_eq!(super::kk(), 5);\n    }\n}\n")
STATS_TESTS = "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn calls() {\n        assert_eq!(super::call(), 3);\n    }\n}\n"
STATS_BASE = dict(FOLD_BASE, **{D + "stats.rs": STATS,
                                D + "lib.rs": LIB + "\npub mod stats;\n" + STATS_TESTS})
STATS_MOVE = {D + "stats.rs": None, "crates/zeta/src/stats.rs": STATS,
              "crates/zeta/src/lib.rs": ZLIB.replace("pub mod inner;\n",
                                                     "pub mod inner;\npub mod stats;\n"),
              D + "lib.rs": LIB + "\npub use zeta::stats;\n" + STATS_TESTS}

# The coordinator's request after Q1 (`03c08b9`, `rizzdb_model::seed` -> crate `rizzdb_seed`): a
# module becomes the root of a new crate; the old crate keeps the path by `pub use`.
SEEDF = ("//! Seeds.\n\n/// The variable.\npub const SEED_VAR: &str = \"DEMO_SEED\";\n\n/// Reads it.\n"
         "pub fn env() -> Option<String> {\n    std::env::var(SEED_VAR).ok()\n}\n")
SEED_BASE = dict(BASE, **{D + "seed.rs": SEEDF, D + "lib.rs": LIB + "\npub mod seed;\n"})
SEED_MOVE = {D + "seed.rs": None,
             "crates/seedc/Cargo.toml": ZCARGO.replace('"zeta"', '"seedc"'),
             "crates/seedc/src/lib.rs": SEEDF,
             "crates/demo/Cargo.toml": CARGO.replace(
                 "[features]", '[dependencies]\nseedc = { path = "../seedc" }\n\n[features]'),
             D + "lib.rs": LIB + "\npub use seedc as seed;\n"}
SEED_TRAILER = "Move-Rewrites: demo::seed::=seedc::\n"

UTF8_B = B + "\n/// Where.\npub fn place() -> &'static str {\n    concat!(\"grün \", file!())\n}\n"
UTF8_FMT = ("\n/// Checks.\npub fn check(x: u32) -> u32 {\n    assert!(x < 9, \"grün {} at {}\", x, file!());\n"
            "    x\n}\n")
UTF8_BASE = dict(BASE, **{D + "b.rs": UTF8_B})
UTF8_MOVE_BASE = dict(BASE, **{D + "b.rs": UTF8_B + UTF8_FMT})

# The coordinator's request after Q4 (`e59ccf2`): four kinds of difference of location only.
# (1) A function a macro makes, printed through its module's re-export after the move.
ZMK = ("//! Made.\n\nmacro_rules! made {\n    ($n:ident, $v:expr) => {\n        /// Made.\n"
       "        pub fn $n() -> u32 {\n            $v\n        }\n    };\n}\n\nmade!(sum, 3);\n")
MK_BASE = dict(FOLD_BASE, **{"crates/zeta/src/mk.rs": ZMK,
                             "crates/zeta/src/lib.rs": ZLIB + "\npub mod mk;\n",
                             D + "b.rs": FOLD_BASE[D + "b.rs"]
                             + "\n/// Sums.\npub fn us() -> u32 {\n    zeta::mk::sum()\n}\n"})
MK_MOVE = {"crates/zeta/src/lib.rs": ZLIB + "\nmod mk;\n\npub use mk::*;\n",
           D + "b.rs": MK_BASE[D + "b.rs"].replace("zeta::mk::sum()", "zeta::sum()")}
# The same through a third crate's re-export (`rizzdb_model`'s `pub use rizzdb_query::{count}`),
# which rustc may print instead (`rizzdb_model::count`).
ACARGO = ZCARGO.replace('"zeta"', '"alpha"') + '\n[dependencies]\nzeta = { path = "../zeta" }\n'
MKR_BASE = dict(MK_BASE, **{
    "crates/alpha/Cargo.toml": ACARGO,
    "crates/alpha/src/lib.rs": "//! Alpha.\n\npub use zeta::mk::sum;\n",
    "crates/demo/Cargo.toml": CARGO.replace("[features]", '[dependencies]\nalpha = { path = '
                                            '"../alpha" }\n\n[features]')})
MKR_BASE[D + "b.rs"] = B + "\n/// Sums.\npub fn us() -> u32 {\n    alpha::sum()\n}\n"
MKR_MOVE = {"crates/zeta/src/lib.rs": MK_MOVE["crates/zeta/src/lib.rs"],
            "crates/alpha/src/lib.rs": "//! Alpha.\n\npub use zeta::sum;\n"}
# (2) A closure of another crate is printed by its path, a local one by its span.
EVENS = ("\n/// Evens.\npub fn evens() -> impl Iterator<Item = u32> {\n    (0..10u32).filter(|x| x % 2 == 0)"
         "\n}\n\n/// Odds.\npub fn odds() -> impl Iterator<Item = u32> {\n    (0..10u32).filter(|x| x % 2 == 1)"
         "\n}\n")
TOTAL = "\n/// Total.\npub fn total() -> u32 {{\n    {evens}().sum()\n}}\n"
# A closure inside a closure: its path ends `::{closure#0}::{closure#0}`.
PAIRS = ("\n/// Pairs.\npub fn pairs() -> impl Iterator<Item = u32> {\n"
         "    (0..3u32).flat_map(|a| (0..3u32).map(move |b| a + b))\n}\n\n"
         "/// Products.\npub fn products() -> impl Iterator<Item = u32> {\n"
         "    (0..3u32).flat_map(|a| (0..3u32).map(move |b| a * b))\n}\n")
NEST_BASE = dict(FOLD_BASE, **{"crates/zeta/src/lib.rs": ZLIB + PAIRS + TOTAL.format(evens="pairs")})
NEST_MOVE = {"crates/zeta/src/lib.rs": ZLIB + PAIRS,
             D + "b.rs": FOLD_BASE[D + "b.rs"] + TOTAL.format(evens="zeta::pairs")}
CL_BASE = dict(FOLD_BASE, **{"crates/zeta/src/lib.rs": ZLIB + EVENS + TOTAL.format(evens="evens")})
CL_MOVE = {"crates/zeta/src/lib.rs": ZLIB + EVENS,
           D + "b.rs": FOLD_BASE[D + "b.rs"] + TOTAL.format(evens="zeta::evens")}
# (3) `env!("CARGO_BIN_EXE_x")` names the side's own target directory.
EXE = 'env!("CARGO_BIN_EXE_tool")'
IT_EXE = ("//! It.\n\nfn exe() -> &'static str {{\n    {exe}\n}}\n\nfn other() -> u32 {{\n    1\n}}\n\n"
          "#[test]\nfn t() {{\n    assert!(!exe().is_empty());\n    assert_eq!(other(), 1);\n}}\n")
IT_SWAPPED = ("//! It.\n\nfn other() -> u32 {{\n    1\n}}\n\nfn exe() -> &'static str {{\n    {exe}\n}}\n\n"
              "#[test]\nfn t() {{\n    assert!(!exe().is_empty());\n    assert_eq!(other(), 1);\n}}\n")
EXE_BASE = dict(BASE, **{"crates/demo/src/bin/tool.rs": "//! Tool.\n\nfn main() {}\n",
                         "crates/demo/tests/it.rs": IT_EXE.format(exe=EXE)})
EXE_CAT = 'concat!(env!("CARGO_BIN_EXE_tool"), "{}")'
EXE_CAT_BASE = dict(EXE_BASE, **{"crates/demo/tests/it.rs": IT_EXE.format(exe=EXE_CAT.format("x"))})
# (4) A module renamed into another crate under another name; or onto a module that existed.
CTR_BASE = dict(FOLD_BASE, **{D + "stats.rs": STATS, D + "lib.rs": LIB + "\npub mod stats;\n"})
CTR_MOVE = {D + "stats.rs": None, "crates/zeta/src/counters.rs": STATS,
            "crates/zeta/src/lib.rs": ZLIB.replace("pub mod inner;\n",
                                                   "pub mod counters;\npub mod inner;\n"),
            D + "lib.rs": LIB + "\npub use zeta::counters as stats;\n"}
CTR_ONTO = {D + "stats.rs": None, "crates/zeta/src/inner.rs": STATS,
            D + "lib.rs": LIB + "\npub use zeta::inner as stats;\n"}

# Decision log row 119: a function that calls `panic_fmt` leaves a crate that names `core`
# (rustc prints `core::panicking::panic_fmt` there) for one that does not (`std::rt::panic_fmt`);
# its twin calls `panic_display`, which shows the same pair and is not mapped.
CORE_FN = ("\n/// Wraps (names `core`).\npub fn wrap() -> core::num::Wrapping<u32> {\n"
           "    core::num::Wrapping(1)\n}\n")
PANIC_FN = ("\n/// Checks.\npub fn pz(v: u32) -> u32 {{\n    if v > 3 {{\n        panic!({args})\n"
            "    }}\n    v\n}}\n")


def _panic_case(args):
    # No module `b` in `demo`: the local-path rule would read a byte-string template `b"…"`
    # as a path of that module on the old side.
    base = {"Cargo.toml": WS, "crates/demo/Cargo.toml": FOLD_BASE["crates/demo/Cargo.toml"],
            D + "lib.rs": "//! Demo.\n\npub mod p;\n",
            D + "p.rs": "//! P.\n" + CORE_FN + PANIC_FN.format(args=args),
            "crates/zeta/Cargo.toml": ZCARGO, "crates/zeta/src/lib.rs": ZLIB,
            "crates/zeta/src/inner.rs": ZINNER}
    move = {D + "p.rs": "//! P.\n" + CORE_FN,
            "crates/zeta/src/lib.rs": ZLIB + PANIC_FN.format(args=args)}
    return base, move


PANIC_FMT_BASE, PANIC_FMT_MOVE = _panic_case('"bad {v}"')
PANIC_DISPLAY_BASE, PANIC_DISPLAY_MOVE = _panic_case('"{}", v')

# (name, expected exit code, base (None: BASE), changed files, extra message lines)
SELF_CASES = [
    ("panic_fmt_printed_through_std_rt", 0, PANIC_FMT_BASE, PANIC_FMT_MOVE, ""),
    ("panic_display_printed_through_std_rt", 1, PANIC_DISPLAY_BASE, PANIC_DISPLAY_MOVE, ""),
    ("pure_move_with_glob", 0, None,
     {D + "a.rs": A.replace(FN_N, "").replace("use std::sync::atomic::*;\n",
                                              "\nmod moved;\npub use moved::*;\n"),
      D + "a/moved.rs": MOVED}, ""),
    ("split_impl", 0, None, {D + "a.rs": SPLIT_A.replace(
        "use std::sync::atomic::*;\n", "use std::sync::atomic::*;\n\nmod two;\n"),
        D + "a/two.rs": SPLIT_CHILD}, ""),
    ("inline_tests_to_file", 0, None, {D + "a.rs": TESTS_PARENT, D + "a/tests.rs": TESTS_FILE},
     ""),
    ("crate_folded_into_module", 0, FOLD_BASE, FOLD, FOLD_TRAILER),
    ("generic_impl_to_child", 0, W_BASE,
     {D + "a.rs": (A + W_CALLER).replace(W_COPY, "").replace(
         "use std::sync::atomic::*;\n", "use std::sync::atomic::*;\n\nmod copy;\n"),
      D + "a/copy.rs": W_CHILD}, ""),
    ("root_module_to_other_built_crate", 0, STATS_BASE, STATS_MOVE,
     "Move-Rewrites: demo::stats::=zeta::stats::\n"),
    ("module_becomes_crate_root", 0, SEED_BASE, SEED_MOVE, SEED_TRAILER),
    ("macro_made_fn_through_glob", 0, MK_BASE, MK_MOVE, ""),
    ("macro_made_fn_through_glob_body_changed", 1, MK_BASE,
     dict(MK_MOVE, **{"crates/zeta/src/mk.rs": ZMK.replace("(sum, 3)", "(sum, 4)")}), ""),
    ("macro_made_fn_through_reexport", 0, MKR_BASE, MKR_MOVE, ""),
    ("macro_made_fn_through_reexport_body_changed", 1, MKR_BASE,
     dict(MKR_MOVE, **{"crates/zeta/src/mk.rs": ZMK.replace("(sum, 3)", "(sum, 4)")}), ""),
    ("closure_of_other_crate", 0, CL_BASE, CL_MOVE, ""),
    ("closure_of_other_crate_changed", 1, CL_BASE,
     dict(CL_MOVE, **{D + "b.rs": FOLD_BASE[D + "b.rs"] + TOTAL.format(evens="zeta::odds")}), ""),
    ("nested_closure_of_other_crate", 0, NEST_BASE, NEST_MOVE, ""),
    ("nested_closure_of_other_crate_changed", 1, NEST_BASE,
     dict(NEST_MOVE, **{D + "b.rs": FOLD_BASE[D + "b.rs"] + TOTAL.format(evens="zeta::products")}),
     ""),
    ("bin_exe_path_in_test", 0, EXE_BASE,
     {"crates/demo/tests/it.rs": IT_SWAPPED.format(exe=EXE)}, ""),
    ("bin_exe_path_beside_changed_text", 1, EXE_CAT_BASE,
     {"crates/demo/tests/it.rs": IT_SWAPPED.format(exe=EXE_CAT.format("y"))}, ""),
    ("module_renamed_into_other_crate", 0, CTR_BASE, CTR_MOVE, ""),
    ("module_renamed_onto_existing_module", 1, CTR_BASE, CTR_ONTO, ""),
    ("module_becomes_crate_root_const_changed", 1, SEED_BASE,
     dict(SEED_MOVE, **{"crates/seedc/src/lib.rs": SEEDF.replace("DEMO_SEED", "DEMO_SEEDS")}),
     SEED_TRAILER),
    ("import_removed_glob_takes_over", 1,
     dict(BASE, **{D + "sync.rs": SYNC.replace("#[derive(Debug, Clone, Copy)]",
                                               "#[derive(Debug, Clone, Copy)]\n#[allow(dead_code)]")}),
     {D + "a.rs": A.replace("use crate::sync::Ordering;\n", "")}, ""),
    ("import_added_over_glob", 1,
     dict(BASE, **{D + "a.rs": A.replace("use crate::sync::Ordering;\nuse std::sync::atomic::*;",
                                         "use crate::sync::*;\nuse std::sync::atomic::AtomicU32;")}),
     {D + "a.rs": A.replace("use crate::sync::Ordering;\nuse std::sync::atomic::*;",
                            "use crate::sync::*;\nuse std::sync::atomic::{AtomicU32, Ordering};")},
     ""),
    ("moved_beside_other_private_fn", 1, None,
     {D + "a.rs": A.replace(FN_N, ""),
      D + "b.rs": "//! B.\n\nuse std::sync::atomic::*;\n" + B.split("//! B.\n", 1)[1] + "\n"
      + FN_N.rstrip("\n") + "\n"}, ""),
    ("moved_into_file_whose_use_differs", 1, None,
     {D + "a.rs": A.replace("/// Which ordering.\npub fn which() -> String {\n    format!(\"{:?}\", "
                            "Ordering::Relaxed)\n}\n\n", "").replace(
         "use crate::sync::Ordering;\n", "#[allow(unused_imports)]\nuse crate::sync::Ordering;\n"),
      D + "b.rs": B.replace("//! B.\n", "//! B.\n\nuse std::sync::atomic::Ordering;\n")
      + "\n/// Which ordering.\npub fn which() -> String {\n    format!(\"{:?}\", Ordering::Relaxed)"
      "\n}\n"}, ""),
    ("test_import_replaced_by_super_glob", 1,
     dict(BASE, **{D + "a.rs": A.replace("    use super::*;\n", "    use super::*;\n"
                                         "    use std::sync::atomic::Ordering;\n").replace(
         "        assert_eq!(Guard(1).one(), 2);\n",
         "        assert_eq!(Guard(1).one(), 2);\n        let _ = format!(\"{:?}\", "
         "Ordering::Relaxed);\n")}),
     {D + "a.rs": A.replace("        assert_eq!(Guard(1).one(), 2);\n",
                            "        assert_eq!(Guard(1).one(), 2);\n        let _ = format!("
                            "\"{:?}\", Ordering::Relaxed);\n")}, ""),
    ("orphan_destination", 1, None,
     {D + "a.rs": A.replace(GUARD_IMPL, ""),
      D + "a/orphan.rs": "//! Orphan.\n\nuse super::Guard;\n\n" + GUARD_IMPL.rstrip("\n") + "\n"},
     ""),
    ("destination_behind_cfg", 1, None,
     {D + "a.rs": A.replace(GUARD_IMPL, "").replace(
         "use std::sync::atomic::*;\n", "use std::sync::atomic::*;\n\n#[cfg(feature = \"fast\")]\n"
         "mod gated;\n"),
      D + "a/gated.rs": "//! Gated.\n\nuse super::Guard;\n\n" + GUARD_IMPL.rstrip("\n") + "\n"},
     ""),
    ("one_tuple_unwrapped", 1, None, {D + "a.rs": A.replace("(1,)", "(1)")}, ""),
    ("same_named_items_exchanged", 1, None,
     {D + "s1.rs": S1.replace("    1\n", "    2\n"), D + "s2.rs": S2.replace("    2\n", "    1\n")},
     ""),
    ("changed_literal", 1, None, {D + "a.rs": A.replace("self.0 * 2", "self.0 * 3")}, ""),
    ("changed_operator", 1, None, {D + "a.rs": A.replace("self.0 + 1", "self.0 - 1")}, ""),
    ("changed_drop_order", 1, None,
     {D + "a.rs": A.replace("    drop(a);\n    drop(b);\n", "    drop(b);\n    drop(a);\n")}, ""),
    ("method_moved_to_other_bounds", 1, None,
     {D + "a.rs": A.replace("    /// Copy.\n    pub fn c(&self) -> u32 {\n        1\n    }\n", "")
      .replace("impl<T: Copy> W<T> {\n}\n\n", "").replace(
          "impl<T: Clone> W<T> {\n", "impl<T: Clone> W<T> {\n    /// Copy.\n    pub fn c(&self) -> "
          "u32 {\n        1\n    }\n\n")}, ""),
    ("constant_pattern_becomes_binding", 1, None,
     {D + "a.rs": A.replace("/// Classifies.\npub fn classify(x: u32) -> u32 {\n    match x {\n"
                            "        LIMIT => 20,\n        _ => 30,\n    }\n}\n\n", ""),
      D + "b.rs": B + "\n/// Classifies.\n#[allow(non_snake_case, unreachable_patterns, unused)]\n"
      "pub fn classify(x: u32) -> u32 {\n    match x {\n        LIMIT => 20,\n        _ => 30,\n"
      "    }\n}\n"}, ""),
    ("text_beside_a_location_changed", 1, None,
     {D + "a.rs": A.replace('concat!("at ", file!()', 'concat!("in ", file!()')}, ""),
    # Finding 2 of the second code review: non-ASCII text beside a location in a `&str`.
    ("utf8_text_beside_a_location_changed", 1, UTF8_BASE,
     {D + "b.rs": UTF8_B.replace("grün", "grän")}, ""),
    # The third code review's finding 6: changed text inside a format template with a path.
    ("template_text_beside_a_location_changed", 1, dict(BASE, **{D + "b.rs": B + UTF8_FMT}),
     {D + "b.rs": B + UTF8_FMT.replace("grün", "grän")}, ""),
    ("utf8_text_beside_a_location_moved", 0, UTF8_MOVE_BASE,
     {D + "b.rs": B, D + "s1.rs": S1 + UTF8_B[len(B):] + UTF8_FMT}, ""),
    ("method_resolves_through_other_trait", 1, TRAIT_BASE,
     {D + "a.rs": TRAIT_A.replace(FN_D, ""), D + "b.rs": TRAIT_B + "\n" + FN_D}, ""),
    ("include_file_changed", 1,
     dict(BASE, **{D + "b.rs": B.replace("    2\n", "    include!(\"two.in\")\n"),
                   D + "two.in": "2\n"}),
     {D + "two.in": "3\n"}, ""),
]


def _write(root, files):
    for path, text in files.items():
        p = Path(root) / path
        if text is None:
            if p.exists():
                p.unlink()
            continue
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)


def _git(cwd, *args):
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
               GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, env=env)


def _self_case(tmp, case):
    name, code, base, files, extra = case
    repo = Path(tmp) / name
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _write(repo, BASE if base is None else base)
    toolchain = HERE.parent / "rust-toolchain.toml"
    if toolchain.exists():
        shutil.copy(toolchain, repo / "rust-toolchain.toml")
    lock = subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=repo,
                          capture_output=True, text=True, check=False)
    if lock.returncode != 0:
        return name, code, -1, lock.stderr
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "-m", "base")
    _write(repo, files)
    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=repo, capture_output=True,
                   check=False)
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "-m", f"refactor: {name}\n\n{extra}")
    lines = []
    try:
        run = Run(str(repo), "HEAD", list(CONFIGS), None, Path(tmp) / f"{name}.work", False,
                  out=lines.append)
        rc = run.run()
    except UsageError as e:
        lines.append(f"usage error: {e}")
        rc = 2
    return name, code, rc, "\n".join(lines)


def _cli_checks(tmp):
    """Finding 10 of the second code review: `--configs ,` is no configuration (exit 2, not
    EQUAL); `--work .` inside the checkout is refused and the caller's `target/` stays; a
    relative `--work` from a subdirectory works and leaves no worktree registered."""
    repo = Path(tmp) / "cli"
    repo.mkdir()
    _git(repo, "init", "-q", "-b", "main")
    _write(repo, BASE)
    toolchain = HERE.parent / "rust-toolchain.toml"
    if toolchain.exists():
        shutil.copy(toolchain, repo / "rust-toolchain.toml")
    (repo / ".gitignore").write_text("target\n")
    subprocess.run(["cargo", "generate-lockfile", "--offline"], cwd=repo, capture_output=True,
                   check=False)
    _git(repo, "add", "-A")
    _git(repo, "commit", "-q", "-m", "base")
    _write(repo, {D + "a.rs": A.replace("self.0 * 2", "self.0 * 3")})
    _git(repo, "commit", "-q", "-am", "change")
    keep = repo / "target" / "keep.txt"
    keep.parent.mkdir()
    keep.write_text("x")

    def cli(*args, cwd=repo):
        r = subprocess.run([sys.executable, str(Path(__file__).resolve()), "HEAD", *args],
                           cwd=cwd, capture_output=True, text=True, check=False)
        return r.returncode, r.stdout + r.stderr

    out = []
    rc, text = cli("--configs", ",")
    out.append(("cli_empty_configs", 2, rc, text))
    rc, text = cli("--work", ".", "--configs", "dev")
    rc = rc if keep.exists() else 99
    out.append(("cli_work_inside_checkout", 2, rc, text + f"\nkeep.txt exists: {keep.exists()}"))
    rc, text = cli("--work", "../../cli.work", "--configs", "dev", cwd=repo / "crates")
    wts = subprocess.run(["git", "worktree", "list"], cwd=repo, capture_output=True, text=True,
                         check=False).stdout.strip().splitlines()
    rc = rc if len(wts) == 1 else 98
    out.append(("cli_relative_work_from_subdir", 1, rc, text + "\n" + "\n".join(wts)))
    return out


def _third_crate_cases():
    """The third code review's finding 1, as `check-move.py`'s fixtures build it (a third
    crate re-exports the moved AST; its import of `three` under a `cfg` beside a macro that
    makes another `three`): the control is EQUAL, both variants are not."""
    spec = importlib.util.spec_from_file_location("check_move_test",
                                                  HERE / "tests" / "check_move_test.py")
    t = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(t)
    out = []
    for name in ("q4t_honest_reexport", "q4t_dead_cfg_import_beside_macro",
                 "q4t_loom_import_beside_loom_macro"):
        code, (base, commit) = t.Q4_THIRD_CRATE[name]
        out.append((name, code, base, commit, t.Q4T_TRAILER + "\n"))
    return out


def _closure_rule_checks():
    """Review of Phase 29c item 6, F3: the nested-closure rule decided on literal MIR lines (no
    fixture can print a closure of a crate outside the workspace offline, or a closure path
    with a segment after a `{closure#N}` that is not a closure). Each case runs `Side.pre` on
    two lines and compares: a workspace crate's nested closure path is erased (equal; three
    levels on one side), another crate's stays as printed (two such paths that differ stay
    different), even when a later segment is a workspace crate's name, and so does a path with
    a non-closure segment after `{closure#0}`."""
    side = Side.__new__(Side)
    side.counts, side._headers, side.workspace = Counter(), {}, {"demo", "zeta"}

    def norm(ty):
        item = Item("fn", ["fn demo::f() -> () {", f"    let _1: {ty};", "}"])
        side.pre(item, "dev")
        return item.text

    cases = [
        ("closure_rule_workspace_nested_erased", True,
         "{closure@zeta::pairs::{closure#0}::{closure#0}::{closure#2}}",
         "{closure@demo::b::pairs::{closure#0}::{closure#1}}"),
        ("closure_rule_outside_workspace_kept", False,
         "{closure@regex::Regex::new::{closure#0}::{closure#0}}",
         "{closure@regex::Regex::new::{closure#0}::{closure#1}}"),
        ("closure_rule_non_closure_segment_kept", False,
         "{closure@zeta::f::{closure#0}::g::{closure#0}}",
         "{closure@zeta::f::{closure#0}::h::{closure#0}}"),
        ("closure_rule_workspace_name_not_first_kept", False,
         "{closure@regex::zeta::f::{closure#0}::{closure#0}}",
         "{closure@regex::zeta::f::{closure#0}::{closure#1}}"),
    ]
    out = []
    for name, equal, a, b in cases:
        got = norm(a) == norm(b)
        kept = equal or (a in norm(a) and b in norm(b))
        ok = got == equal and kept
        shown = (f"{a} -> {norm(a).splitlines()[1].strip()}; {b} -> "
                 f"{norm(b).splitlines()[1].strip()}")
        out.append((name, 0, 0 if ok else 1, shown))
    return out


def self_test(verbose=False):
    t0 = time.monotonic()
    tmp = tempfile.mkdtemp(prefix="check-mir-self-")
    failed = 0
    try:
        with ThreadPoolExecutor(max_workers=min(8, os.cpu_count() or 2)) as pool:
            results = list(pool.map(lambda c: _self_case(tmp, c),
                                    SELF_CASES + _third_crate_cases()))
        results += _cli_checks(tmp)
        results += _closure_rule_checks()
        for name, code, rc, out in results:
            ok = rc == code
            if not ok:
                failed += 1
            if not ok or verbose:
                print(f"{'ok  ' if ok else 'FAIL'} {name}: exit {rc}, expected {code}")
                print("    " + out.replace("\n", "\n    "))
    finally:
        shutil.rmtree(tmp, ignore_errors=True)
    dt = time.monotonic() - t0
    if failed:
        print(f"check-mir: self-test FAILED ({failed} of {len(results)} cases, {dt:.0f} s)")
        return 1
    print(f"check-mir: self-test ok ({len(results)} cases, {dt:.0f} s)")
    return 0


# ------------------------------------------------------------------------------------------
# Main
# ------------------------------------------------------------------------------------------


def _inlined_release_report(root, rev, only, work, keep):
    """A move between crates changes what the MIR inliner may inline in `release` (decision log
    row 100), so the verdict is taken with `--no-mir-inline`; this second run builds `release`
    with inlining and lists each difference for the log to explain. It never changes the exit
    status."""
    print("== release with MIR inlining: differences to be explained (not part of the verdict)")
    lines = []
    try:
        run = Run(root, rev, ["release"], only, work, keep, out=lines.append)
        run.run()
    except UsageError as e:
        print(f"  to be explained: the run did not complete: {e}")
        return
    for line in lines:
        if line.startswith(("time:", "== normalised", "== paths whose")):
            print(f"  [inlined release] {line}")
    for f in run.failures:
        print("  to be explained: " + f.replace("\n", "\n  "))
    print(f"check-mir: release with MIR inlining: {len(run.failures)} differences to be explained "
          "(the verdict above stands)")


def main(argv=None):
    ap = argparse.ArgumentParser(description="MIR equality before and after a commit "
                                 "(Phase 29b spec, 'Move discipline').")
    ap.add_argument("rev", nargs="?")
    ap.add_argument("--configs", default=",".join(CONFIGS))
    ap.add_argument("--crates", default=None, help="package names, comma-separated")
    ap.add_argument("--work", default=None, help="scratch directory (default: mktemp -d)")
    ap.add_argument("--keep", action="store_true", help="keep the worktrees and MIR files")
    ap.add_argument("--no-mir-inline", action="store_true",
                    help="add -Zinline-mir=no (a move between crates changes what the MIR "
                    "inliner may inline in release)")
    ap.add_argument("--inlined-release-report", action="store_true",
                    help="with --no-mir-inline: then build release again with MIR inlining and "
                    "print its differences as 'to be explained' (not part of the verdict)")
    ap.add_argument("--self-test", action="store_true")
    ap.add_argument("-v", "--verbose", action="store_true")
    args = ap.parse_args(argv)
    if args.self_test:
        return self_test(args.verbose)
    if not args.rev:
        ap.error("REV is required")
    if args.inlined_release_report and not args.no_mir_inline:
        ap.error("--inlined-release-report goes with --no-mir-inline")
    configs = [c for c in args.configs.split(",") if c]
    bad = [c for c in configs if c not in CONFIGS]
    if bad or not configs:
        print(f"check-mir: {'unknown configuration ' + ', '.join(bad) if bad else 'no configuration'}"
              f" (known: {', '.join(CONFIGS)})", file=sys.stderr)
        return 2
    only = set(args.crates.split(",")) if args.crates else None
    try:
        root = git(os.getcwd(), "rev-parse", "--show-toplevel").strip()
    except UsageError as e:
        print(f"check-mir: {e}", file=sys.stderr)
        return 2
    work = args.work
    temp = work is None
    if not temp:
        # Resolved against the caller's directory (the worktrees are added from the root), and
        # never inside the checkout: the end of the run removes `WORK/target`.
        work = str(Path(work).resolve())
        rp = Path(root).resolve()
        if Path(work) == rp or rp in Path(work).parents:
            print(f"check-mir: --work {args.work} is inside the checkout {root}; give a "
                  "directory outside it", file=sys.stderr)
            return 2
    else:
        work = tempfile.mkdtemp(prefix="check-mir-")
    try:
        run = Run(root, args.rev, configs, only, work, args.keep,
                  extra=["-Zinline-mir=no"] if args.no_mir_inline else [])
        sys.stdout.flush()
        rc = run.run()
        if args.inlined_release_report:
            _inlined_release_report(root, args.rev, only, Path(work) / "inlined", args.keep)
        return rc
    except UsageError as e:
        print(f"check-mir: {e}", file=sys.stderr)
        return 2
    finally:
        if temp and not args.keep:
            shutil.rmtree(work, ignore_errors=True)
        sys.stdout.flush()


if __name__ == "__main__":
    sys.exit(main())
