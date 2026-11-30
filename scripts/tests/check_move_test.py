#!/usr/bin/env python3
"""Fixture self-test of `scripts/check-move.py` (Phase 29b spec, "Move discipline").

Each case builds a scratch git repository in a temporary directory: a base commit, then the
commit under test, and runs the script on it. The spec's thirteen cases come first, then the
cases added while implementing the script. Run by `scripts/check-scripts.py`; alone:
`python3 scripts/tests/check_move_test.py [-v] [-k NAME]`.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "check-move.py"

CARGO = '[package]\nname = "demo"\nversion = "0.1.0"\nedition = "2024"\n'
LIB = "//! Demo.\n\nmod a;\nmod b;\nmod c;\nmod store;\nmod sync;\n"
SYNC = "pub use std::sync::Arc;\n"

A = """//! A.

use crate::sync::Arc;

pub(crate) fn f() -> Arc<u32> {
    Arc::new(1)
}

// Adds one.
pub(crate) fn g(x: u32) -> u32 {
    x + 1
}

pub(crate) fn k(x: u32) -> u32 {
    match x {
        0 => 1,
        _ => 2,
    }
}

pub(crate) fn s1() -> u32 {
    let a = 1;
    let b = 2;
    a + b
}

pub(crate) fn s2() -> u32 {
    let c = 3;
    c
}

pub(crate) struct P {
    a: u32,
    b: u32,
}

pub(crate) fn lits<'a>(x: &'a str) -> (&'a str, char, &'static str) {
    let _ = b"}";
    (x, '{', r#"{ "a": "}" }"#)
}

pub(crate) fn r() -> u32 {
    crate::old::value()
}
"""

B = """//! B.

pub(crate) fn h() {}
"""

STORE = """//! Store.

use std::collections::BTreeMap;

pub struct Store {
    map: BTreeMap<u32, u32>,
}

impl Store {
    pub fn new() -> Self {
        Store {
            map: BTreeMap::new(),
        }
    }

    pub fn get(&self, k: u32) -> Option<u32> {
        self.map.get(&k).copied()
    }

    fn put(&mut self, k: u32, v: u32) {
        self.map.insert(k, v);
    }
}

#[cfg(test)]
impl Store {
    fn peek(&self) -> usize {
        self.map.len()
    }

    fn first(&self) -> Option<u32> {
        self.map.keys().next().copied()
    }
}

fn helper(x: u32) -> u32 {
    x * 2
}
"""

STORE_PARENT = """//! Store.

use std::collections::BTreeMap;

mod write;
pub use write::*;

pub struct Store {
    map: BTreeMap<u32, u32>,
}

impl Store {
    pub fn new() -> Self {
        Store {
            map: BTreeMap::new(),
        }
    }

    pub fn get(&self, k: u32) -> Option<u32> {
        self.map.get(&k).copied()
    }
}

#[cfg(test)]
impl Store {
    fn peek(&self) -> usize {
        self.map.len()
    }
}
"""

STORE_CHILD = """//! Writes.

use super::Store;

impl Store {
    pub(super) fn put(&mut self, k: u32, v: u32) {
        self.map.insert(k, v);
    }
}

#[cfg(test)]
impl Store {
    fn first(&self) -> Option<u32> {
        self.map.keys().next().copied()
    }
}

pub(super) fn helper(x: u32) -> u32 {
    x * 2
}
"""

LONG_CALL = ("record_the_values_of_three_arguments_x"
             "(first_argument_name, second_argument_name, third_yyy);")
LONG_ARM = "compute_something_longer_name(v, another_argument, yet_another_one, more_xxxx)"

C = f"""//! C.

pub fn add(a: u32, b: u32) -> u32 {{
    a + b
}}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {{
    use super::*;
    use std::sync::Arc;

    #[test]
    fn adds() {{
        let s = Arc::new(add(1, 2));
        assert_eq!(*s, 3);
    }}

    #[test]
    fn reflowed() {{
        record_the_values_of_three_arguments_x(
            first_argument_name,
            second_argument_name,
            third_yyy,
        );
    }}

    fn pick(x: Option<u32>) -> u32 {{
        match x {{
            Some(v) => {{
                {LONG_ARM}
            }}
            None => 0,
        }}
    }}

    const CONTINUED: &str = "one \\
                             two";
}}
"""

C_PARENT = """//! C.

pub fn add(a: u32, b: u32) -> u32 {
    a + b
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests;
"""

C_TESTS = f"""use super::*;
use std::sync::Arc;

#[test]
fn adds() {{
    let s = Arc::new(add(1, 2));
    assert_eq!(*s, 3);
}}

#[test]
fn reflowed() {{
    {LONG_CALL}
}}

fn pick(x: Option<u32>) -> u32 {{
    match x {{
        Some(v) => {LONG_ARM},
        None => 0,
    }}
}}

const CONTINUED: &str = "one \\
                         two";
"""

# A two-crate workspace (Phase 29b item 2): `zeta`'s root re-exports a child's items, and
# `alpha` has an integration test and a binary that import from `zeta`.
WS = '[workspace]\nresolver = "3"\nmembers = ["crates/*"]\n'
ZETA_LIB = "//! Zeta.\n\nmod child;\n\npub use child::Item;\n"
ZETA_CHILD = "//! Child.\n\npub struct Item;\n\npub struct Other;\n\npub struct Arc;\n"
ALPHA_LIB = "//! Alpha.\n\npub fn n() {}\n"
USER = """//! {doc}.

{uses}

{attr}fn {name}() {{
    let _: Option<&dyn Debug> = None;
    let _ = Arc;
}}
"""


def user(doc, uses, attr="#[test]\n", name="t"):
    return USER.format(doc=doc, uses="\n".join(uses), attr=attr, name=name)


OLD_USES = ("use std::fmt::Debug;", "use zeta::Arc;")
NEW_USES = ("use alpha::parent::Arc;", "use std::fmt::Debug;")
WS_BASE = {
    "Cargo.toml": WS,
    "crates/zeta/Cargo.toml": CARGO.replace('"demo"', '"zeta"'),
    "crates/zeta/src/lib.rs": ZETA_LIB,
    "crates/zeta/src/child.rs": ZETA_CHILD,
    "crates/alpha/Cargo.toml": CARGO.replace('"demo"', '"alpha"'),
    "crates/alpha/src/lib.rs": ALPHA_LIB,
    "crates/alpha/tests/t.rs": user("T", OLD_USES),
    "crates/alpha/src/bin/tool.rs": user("Tool", OLD_USES, attr="", name="main"),
}


def fold(lib=ZETA_LIB):
    """`zeta` folded into `alpha` as `alpha::parent` (its root becomes `parent/mod.rs`)."""
    return {"crates/zeta/Cargo.toml": None, "crates/zeta/src/lib.rs": None,
            "crates/zeta/src/child.rs": None, "crates/alpha/src/parent/mod.rs": lib,
            "crates/alpha/src/parent/child.rs": ZETA_CHILD,
            "crates/alpha/src/lib.rs": ALPHA_LIB.replace("\n\npub fn", "\n\npub mod parent;\n\npub fn")}


FOLD = "zeta::=alpha::parent::@crates/zeta/src/*"
TEST_RW = "zeta::=alpha::parent::@crates/alpha/tests/*"
BIN_RW = "zeta::=alpha::parent::@crates/alpha/src/bin/*"
INNER = "//! Inner.\n\npub(crate) fn r() -> u32 {\n    crate::old::value()\n}\n"

BASE = {"Cargo.toml": CARGO, "src/lib.rs": LIB, "src/sync.rs": SYNC, "src/a.rs": A,
        "src/b.rs": B, "src/c.rs": C, "src/store.rs": STORE}


def cut(text, item):
    """`text` without `item` (and the blank line after it)."""
    assert "\n" + item in text, item
    return text.replace("\n" + item, "", 1)


def item(name):
    """The top-level item of `A` (a blank-line separated chunk) whose text has `name`."""
    for chunk in A.split("\n\n"):
        if name in chunk:
            return chunk.rstrip("\n") + "\n"
    raise KeyError(name)


def move(names, edit=None, b_extra_use=""):
    """`A` without the items `names`, appended to `B` (after `edit` on the moved text)."""
    a, moved = A, ""
    for n in names:
        it = item(n)
        a = cut(a, it)
        moved += "\n" + it
    if edit:
        moved = edit(moved)
    b = B.replace("//! B.\n", "//! B.\n" + b_extra_use, 1) + moved
    return {"src/a.rs": a, "src/b.rs": b}


OLD_MOD = "//! Old.\n\n/// A value.\npub(crate) fn value() -> u32 {\n    5\n}\n"
NEW_MOD = {"src/lib.rs": LIB + "mod new;\n", "src/old.rs": None, "src/new.rs": OLD_MOD}

# (name, expected exit code, files changed (None deletes), substring of the output,
#  Move-Rewrites trailer, extra arguments)
CASES = [
    # --- the spec's thirteen cases ---
    ("pure_move", 0, move(["fn g("]), "src/a.rs:9-12 -> src/b.rs:", None, ()),
    ("split_divided_impl", 0,
     {"src/store.rs": STORE_PARENT, "src/store/write.rs": STORE_CHILD},
     "src/store/write.rs:11 `#[cfg(test)] impl Store` repeated (from src/store.rs:25)",
     None, ()),
    ("inline_tests_to_file", 0, {"src/c.rs": C_PARENT, "src/c/tests.rs": C_TESTS},
     "`mod tests` (file) replaces src/c.rs:9 (inline)", None, ()),
    ("rustfmt_reflowed_line", 0, {"src/c.rs": C_PARENT, "src/c/tests.rs": C_TESTS},
     "!fn reflowed (from", None, ()),
    ("match_arm_flattened", 0, {"src/c.rs": C_PARENT, "src/c/tests.rs": C_TESTS},
     "src/c/tests.rs:15 fn pick (from src/c.rs:28)", None, ()),
    ("changed_literal", 1, move(["fn g("], lambda t: t.replace("x + 1", "x + 2")),
     "removed fn g at src/a.rs:9-12", None, ()),
    ("swapped_match_arms", 1,
     move(["fn k("], lambda t: t.replace("0 => 1,\n        _ => 2,", "_ => 2,\n        0 => 1,")),
     "removed fn k", None, ()),
    ("attribute_moved_to_neighbour", 1,
     {"src/a.rs": A.replace("pub(crate) fn s1", "#[inline]\npub(crate) fn s1"),
      "src/b.rs": B},
     "", None, ()),
    ("widened_pub", 1, move(["fn g("], lambda t: t.replace("pub(crate) fn g", "pub fn g")),
     "visibility of g at src/b.rs:", None, ()),
    ("swapped_use", 1, move(["fn f("], b_extra_use="\nuse std::sync::Arc;\n"),
     ("imports `Arc` from `std::sync::Arc`; the scope its items came from had "
      "`demo::sync::Arc`"), None, ()),
    ("cfg_dropped_from_mod_line", 1,
     {"src/c.rs": C_PARENT.replace("#[cfg(test)]\n", ""), "src/c/tests.rs": C_TESTS},
     "`mod tests` has ['# [ allow ( clippy :: unwrap_used ) ]'] attributes", None, ()),
    ("statement_moved_between_bodies", 1,
     move(["fn s1(", "fn s2("],
          lambda t: t.replace("    let b = 2;\n", "", 1).replace("let c = 3;",
                                                                 "let b = 2;\n    let c = 3;")),
     "removed fn s1", None, ()),
    ("method_moved_between_cfg_impls", 1,
     {"src/store.rs": STORE.replace(
         "        self.map.insert(k, v);\n    }\n}\n",
         "        self.map.insert(k, v);\n    }\n\n    fn peek(&self) -> usize {\n"
         "        self.map.len()\n    }\n}\n", 1).replace(
         "    fn peek(&self) -> usize {\n        self.map.len()\n    }\n\n    fn first", "    fn first")},
     "(a different `impl` block)", None, ()),
    # --- added while implementing ---
    ("reordered_struct_field", 1,
     move(["struct P"], lambda t: t.replace("a: u32,\n    b: u32,", "b: u32,\n    a: u32,")),
     "removed struct P", None, ()),
    ("changed_comment", 1, move(["fn g("], lambda t: t.replace("// Adds one.", "// Adds 1.")),
     "removed fn g", None, ()),
    ("raw_string_char_and_lifetime", 0, move(["fn lits"]), "src/b.rs:", None, ()),
    ("order_in_destination", 1,
     {"src/a.rs": cut(cut(A, item("fn g(")), item("fn k(")),
      "src/b.rs": B + "\n" + item("fn k(") + "\n" + item("fn g(")},
     "order: fn g at src/b.rs", None, ()),
    ("order_within_one_file", 1,
     {"src/a.rs": cut(A, item("fn s2(")).replace("pub(crate) fn s1", item("fn s2(") + "\n"
                                                 "pub(crate) fn s1")},
     "order:", None, ()),
    ("declared_rewrite", 0,
     dict(move(["fn r("], lambda t: t.replace("crate::old::", "crate::new::")), **NEW_MOD),
     "rewrite (trailer): crate::old::=crate::new::", "crate::old::=crate::new::", ()),
    ("rewrite_not_in_trailer", 1,
     dict(move(["fn r("], lambda t: t.replace("crate::old::", "crate::new::")), **NEW_MOD),
     "is not recorded in the Move-Rewrites: trailer", None,
     ("--rewrite", "crate::old::=crate::new::")),
    ("malformed_rewrite", 2, move(["fn g("]), "is not 'OLD::=NEW::[@GLOB]'",
     "crate::old=crate::new", ()),
    ("rewrite_on_an_unrelated_path_fails", 1,
     dict(move(["fn r("], lambda t: t.replace("crate::old::", "crate::new::")), **NEW_MOD),
     "removed fn r", "crate::older::=crate::new::", ()),
    ("allow_pub", 0, move(["fn g("], lambda t: t.replace("pub(crate) fn g", "pub fn g")),
     "g: `pub(crate)` -> `pub`", "Move-Allow-Pub: g", ()),
    ("super_path_moved_deeper", 1,
     {"src/b.rs": B + "\npub(crate) fn up() -> u32 {\n    super::a::g(1)\n}\n"},
     "path `super::a::g`", None, ()),
    ("macro_rules_in_split_source", 1, None, "`macro_rules!`", None, ()),
    ("path_attribute_on_new_mod_line", 1,
     {"src/c.rs": C_PARENT.replace("mod tests;", '#[path = "c_tests.rs"]\nmod tests;'),
      "src/c_tests.rs": C_TESTS},
     "attributes; the module it replaces", None, ()),
    ("mod_line_removed_file_stays", 1, {"src/lib.rs": LIB.replace("mod b;\n", "")},
     "`mod b` removed but src/b.rs stays", None, ()),
    ("file_renamed", 0,
     {"src/lib.rs": LIB.replace("mod b;", "mod e;"), "src/b.rs": None, "src/e.rs": B},
     "src/b.rs:1-3 -> src/e.rs:1-3", None, ()),
    ("cfg_dropped_from_use", 1,
     {"src/a.rs": A.replace("use crate::sync::Arc;\n",
                            "use crate::sync::Arc;\n#[cfg(test)]\nuse std::cell::Cell;\n")},
     "drops a `cfg`", None, ()),
    ("intra_split_use_reaches_other_item", 1,
     {"src/a.rs": A.replace("use crate::sync::Arc;\n", "use crate::sync::Arc;\n\nmod deep;\n"
                            "pub use deep::*;\n\npub(crate) use std::sync::Arc as StdArc;\n")
      .replace(item("fn f("), ""),
      "src/a/deep.rs": "use super::StdArc as Arc;\n\n" + item("fn f(")},
     "`use super::StdArc as Arc` imports `Arc` from `std::sync::Arc`", None, ()),
    ("string_continuation_deindented", 0, {"src/c.rs": C_PARENT, "src/c/tests.rs": C_TESTS},
     "src/c.rs:13-38 -> src/c/tests.rs:4-23 (4 items)", None, ()),
    ("string_continuation_changed", 1,
     {"src/c.rs": C_PARENT, "src/c/tests.rs": C_TESTS.replace('"one \\', '"one, \\')},
     "removed const CONTINUED", None, ()),
    ("equal_items_in_two_modules", 0, None, "== visibility (0)", None, ()),
    # --- added in Phase 29b item 2 (the fold of a crate into a module of another) ---
    ("reexport_kept_in_fold", 0, fold(), "`pub use child::Item`  (not a split path)",
     f"Move-Rewrites: {FOLD}\nMove-Allow-Pub: parent", ()),
    ("reexport_widened_in_fold", 1, fold(),
     "`pub use child::Item` re-exports beyond the ceiling", FOLD, ()),
    ("reexport_added_in_fold", 1,
     fold(ZETA_LIB.replace("pub use child::Item;", "pub use child::{Item, Other};")),
     "imports `Other`", FOLD, ()),
    ("integration_test_import_reordered", 0,
     dict(fold(), **{"crates/alpha/tests/t.rs": user("T", NEW_USES)}), "check-move: MOVE",
     f"Move-Rewrites: {FOLD}, {TEST_RW}\nMove-Allow-Pub: parent", ()),
    ("integration_test_import_changed", 1,
     {"crates/alpha/tests/t.rs": user("T", ("use std::fmt::Debug;", "use std::sync::Arc;"))},
     ("imports `Arc` from `std::sync::Arc`; the scope its items came from had "
      "`alpha::parent::Arc`"), TEST_RW, ()),
    ("bin_import_reordered", 0,
     dict(fold(), **{"crates/alpha/src/bin/tool.rs": user("Tool", NEW_USES, attr="",
                                                          name="main")}),
     "check-move: MOVE", f"Move-Rewrites: {FOLD}, {BIN_RW}\nMove-Allow-Pub: parent", ()),
    # Finding 4 of the second code review: with `zeta` kept beside its folded copy, a rewrite of
    # the import site redirects it to another item (`zeta::Arc` did not move).
    ("integration_test_rewrite_to_unmoved_copy", 1,
     {"crates/alpha/tests/t.rs": user("T", NEW_USES)},
     "`Arc` in fn t resolved to `zeta::Arc` and now to `alpha::parent::Arc`", TEST_RW, ()),
    ("glob_star_does_not_cross_slash", 1,
     {"src/c/inner.rs": INNER.replace("crate::old::", "crate::new::"),
      "src/lib.rs": LIB + "mod new;\n", "src/old.rs": None, "src/new.rs": "pub(crate) fn value() {}\n"},
     "src/c/inner.rs", "crate::old::=crate::new::@src/*", ()),
    ("glob_double_star_crosses_slash", 0,
     {"src/c/inner.rs": INNER.replace("crate::old::", "crate::new::"),
      "src/lib.rs": LIB + "mod new;\n", "src/old.rs": None, "src/new.rs": "pub(crate) fn value() {}\n"},
     "check-move: MOVE", "crate::old::=crate::new::@src/**", ()),
    ("edited_in_place", 1, {"src/b.rs": B.replace("fn h() {}", "fn h() {\n    g(1);\n}")},
     "added fn h at src/b.rs:3-5: not moved from anywhere", None, ()),
]

# --- added in Phase 29b item 1 after the `ultra` review of items 1-3: each case the review's
# adversarial commits got through as MOVE, and one per rule mutant that survived. The bases
# are in `EXTRA_BASES` (a case named there starts from that tree instead of `BASE`).
SYNC2 = """//! Sync.

/// A stand-in for loom's ordering.
pub enum Ordering {
    /// Relaxed.
    Relaxed,
}
"""
W = """//! W.

use crate::sync::Ordering;
use std::sync::atomic::*;

/// Which ordering.
pub fn which() -> Ordering {
    Ordering::Relaxed
}

/// Uses the glob.
pub fn n() -> u32 {
    AtomicU32::new(3).into_inner()
}
"""
V = """//! V.

use std::sync::atomic::Ordering;

/// Std's.
pub fn std_one() -> Ordering {
    Ordering::Relaxed
}
"""
WHICH = "/// Which ordering.\npub fn which() -> Ordering {\n    Ordering::Relaxed\n}\n"
WI = """//! W.

use crate::sync::Ordering;

/// Top.
pub fn top() -> Ordering {
    Ordering::Relaxed
}

/// Inner.
pub mod inner {
    use super::*;
    use std::sync::atomic::Ordering;

    /// Which ordering.
    pub fn which() -> Ordering {
        let _ = top();
        Ordering::Relaxed
    }
}
"""
BW = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod sync;\npub mod v;\npub mod w;\n",
      "src/sync.rs": SYNC2, "src/w.rs": W, "src/v.rs": V}
H1 = ("//! H1.\n\nfn helper() -> u32 {\n    1\n}\n\n/// Keeps helper used.\npub fn keep() -> u32 {\n"
      "    helper()\n}\n\n/// Fa.\npub fn fa() -> u32 {\n    helper()\n}\n")
H2 = "//! H2.\n\nfn helper() -> u32 {\n    2\n}\n\n/// Fc.\npub fn fc() -> u32 {\n    helper()\n}\n"
FA = "\n/// Fa.\npub fn fa() -> u32 {\n    helper()\n}\n"
BH = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod h1;\npub mod h2;\n",
      "src/h1.rs": H1, "src/h2.rs": H2}
S1 = "//! S1.\n\n/// V.\npub fn v() -> u32 {\n    1\n}\n\n/// Only here.\npub fn only1() {}\n"
S2 = "//! S2.\n\n/// V.\npub fn v() -> u32 {\n    2\n}\n\n/// Only there.\npub fn only2() {}\n"
BS = {"Cargo.toml": CARGO, "src/s1.rs": S1, "src/s2.rs": S2,
      "src/lib.rs": "//! Demo.\n\npub mod s1;\npub mod s2;\n\n/// Caller.\npub fn call() -> u32 {\n"
      "    s1::v()\n}\n"}
DROP = "impl Drop for Guard {\n    fn drop(&mut self) {\n        self.0 = 9;\n    }\n}\n"
O = ("//! O.\n\n/// A guard.\npub struct Guard(pub u32);\n\n" + DROP + "\n#[cfg(test)]\nmod tests {\n"
     "    #[test]\n    fn u() {}\n\n    #[test]\n    fn t() {\n        assert_eq!(1, 1);\n    }\n}\n")
BO = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod o;\n", "src/o.rs": O}
GF = ("//! G.\n\nuse std::cell::Cell;\n\n/// A guard.\npub struct Guard(pub u32);\n\n" + DROP
      + "\n#[cfg(feature = \"fast\")]\nmod gated;\n")
GATED = "use super::*;\n\n/// Something.\npub fn x() -> Cell<u32> {\n    Cell::new(1)\n}\n"
BG = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod g;\n", "src/g.rs": GF,
      "src/g/gated.rs": GATED}
TOP = ("//! G.\n\n/// A guard.\npub struct Guard(pub u32);\n\n/// Api.\npub fn api() {}\n\n"
       + DROP.replace("for Guard", "for crate::g::Guard")
       + "\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {}\n}\n")
TOP_MOVED = ("//! G.\n\n/// A guard.\npub struct Guard(pub u32);\n\n/// Api.\npub fn api() {}\n\n"
             "#[cfg(test)]\nmod tests {\n" + "".join(
                 "    " + x + "\n" if x else "\n"
                 for x in DROP.replace("for Guard", "for crate::g::Guard").split("\n")[:-1])
             + "\n    #[test]\n    fn t() {}\n}\n")
EXTRA = "//! Extra.\n\n#[test]\nfn t() {\n    assert_eq!(1, 1);\n}\n"
BT = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod b;\nmod extra;\n", "src/b.rs": B,
      "src/extra.rs": EXTRA}
R = ("//! R.\n\nmod inner {\n    /// Secret.\n    pub fn secret() -> u32 {\n        1\n    }\n}\n\n"
     "use inner::secret;\n\n/// Uses it.\npub fn user() -> u32 {\n    secret()\n}\n")
BR = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod r;\n", "src/r.rs": R}
TUP = "/// A tuple.\npub fn tup() -> (u32,) {\n    let t = (1,);\n    t\n}\n"
BTUP = dict(BASE, **{"src/b.rs": B + "\n" + TUP})
LIMIT_A = ("//! A.\n\n/// The limit.\npub const LIMIT: u32 = 7;\n\n/// Classifies.\npub fn classify(x: u32)"
           " -> u32 {\n    match x {\n        LIMIT => 20,\n        _ => 30,\n    }\n}\n")
BLIM = dict(BASE, **{"src/a.rs": LIMIT_A})
PR_LIB = "//! Demo.\n\nmod hidden;\nmod x;\n\n/// Api.\npub fn api() -> u32 {\n    hidden::f()\n}\n"
PR_HIDDEN = ("//! Hidden.\n\npub use crate::x::Secret;\n\n/// F.\npub fn f() -> u32 {\n    1\n}\n\n"
             "/// G.\npub fn g() -> u32 {\n    2\n}\n")
PG = "\n/// G.\npub fn g() -> u32 {\n    2\n}\n"
BPR = {"Cargo.toml": CARGO, "src/lib.rs": PR_LIB, "src/hidden.rs": PR_HIDDEN,
       "src/x.rs": "//! X.\n\n/// Internal.\npub struct Secret;\n"}
SP = "//! Sp.\n\n/// Pub.\npub fn api() -> u32 {\n    inner()\n}\n\nfn inner() -> u32 {\n    3\n}\n"
BSP = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod sp;\n", "src/sp.rs": SP}


def split_sp(vis):
    return {"src/sp.rs": "//! Sp.\n\nmod child;\n\nuse child::*;\n\n/// Pub.\npub fn api() -> u32 {\n"
            "    inner()\n}\n",
            "src/sp/child.rs": f"//! Child.\n\n{vis}fn inner() -> u32 {{\n    3\n}}\n"}


SHADOW = ("//! Sh.\n\n/// Local.\npub(crate) struct Ordering;\n\nmod inner {\n"
          "    use std::cmp::Ordering;\n\n    pub(super) fn f() -> Ordering {\n"
          "        Ordering::Less\n    }\n}\n")
BSH = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\nmod sh;\n", "src/sh.rs": SHADOW}
B_OLD = dict(BASE, **{"src/lib.rs": LIB + "mod old;\n", "src/old.rs": OLD_MOD})
FN_R = item("fn r(")
REWRITTEN_R = FN_R.replace("crate::old::", "crate::new::")
FEATURES = CARGO + "\n[features]\nfast = []\n"
INC = A.replace("pub(crate) fn g(x: u32) -> u32 {\n    x + 1\n}",
                "pub(crate) fn g(x: u32) -> u32 {\n    x + include!(\"one.in\")\n}")
FN_ID = "pub(crate) fn gid(x: u32) -> u32 {\n    std::convert::identity(x) + 1\n}\n"
A_ID = A + "\n" + FN_ID
FN_HM = "pub(crate) fn hm() -> usize {\n    HashMap::<u32, u32>::new().len()\n}\n"
A_GLOB = A.replace("use crate::sync::Arc;\n", "use crate::sync::Arc;\nuse std::collections::*;\n") \
    + "\n" + FN_HM
FN_ESC = "pub(crate) fn esc() -> char {\n    '\\n'\n}\n"
KEEP = "\nfn keep() -> u32 {\n    4\n}\n"
CYC_BASE = {"Cargo.toml": CARGO, "src/lib.rs": "//! Demo.\n\npub mod sp;\n",
            "src/sp.rs": "//! Sp.\n\n/// Thing.\npub struct Thing;\n\n/// Use.\npub fn usethis() -> "
            "Thing {\n    Thing\n}\n\n/// Other.\npub fn other() -> Thing {\n    Thing\n}\n"}
CYC = {"src/sp.rs": "//! Sp.\n\nmod a;\nmod b;\n\npub use a::*;\npub use b::*;\n\n/// Use.\n"
       "pub fn usethis() -> Thing {\n    Thing\n}\n",
       "src/sp/a.rs": "/// Thing.\npub struct Thing;\n",
       "src/sp/b.rs": "use super::Thing;\n\n/// Other.\npub fn other() -> Thing {\n    Thing\n}\n"}
EXTRA_BASES = {
    "rebind_import_removed_glob_supplies": BW,
    "rebind_inner_import_removed_super_glob": dict(BW, **{"src/w.rs": WI}),
    "rebind_import_added_over_glob": dict(BW, **{"src/w.rs": W.replace(
        "use crate::sync::Ordering;\nuse std::sync::atomic::*;",
        "use crate::sync::*;\nuse std::sync::atomic::AtomicU32;")}),
    "rebind_moved_into_file_whose_use_differs": BW,
    "rebind_moved_beside_private_fn": BH,
    "orphan_destination": BO, "orphan_test_file": BO, "tests_file_renamed_to_non_rs": BT,
    "destination_behind_cfg_mod_line": BG,
    "mod_line_moved_over_item": dict(BG, **{"src/g.rs": TOP}),
    "mod_line_dropped_file_changed": BT,
    "use_made_pub_in_place": BR,
    "same_named_items_exchanged": BS, "two_files_swap_contents": BH,
    "one_tuple_comma_in_moved_fn": BTUP, "one_tuple_comma_in_place": BTUP,
    "rewrite_names_no_module": dict(BASE, **{"src/b.rs": B + "\npub(crate) fn fits(x: u64) -> bool "
                                             "{\n    x <= u32::MAX as u64\n}\n"}),
    "rewrite_to_unrelated_place": BW,
    "rewrite_applied_zero_times": B_OLD,
    "rewrite_in_comment": dict(B_OLD, **{"src/a.rs": A.replace(
        FN_R, "// Calls crate::old::value.\n" + FN_R)}),
    "non_rs_files_listed": dict(BASE, **{"Cargo.toml": FEATURES}),
    "include_file_changed": dict(BASE, **{"src/a.rs": INC, "src/one.in": "1\n"}),
    "cargo_config_changed": BASE, "toolchain_changed": BASE, "rustfmt_toml_changed": BASE,
    "constant_pattern_loses_import": BLIM,
    "kept_reexport_of_private_module": BPR,
    "split_ceiling": BSP,
    "retained_item_widened_in_split_root": dict(BSP, **{"src/sp.rs": SP + KEEP}),
    "sibling_import_through_parent_globs": CYC_BASE,
    "one_argument_call_comma": dict(BASE, **{"src/a.rs": A_ID}),
    "old_glob_name_now_other_item": dict(BASE, **{"src/a.rs": A_GLOB}),
    "char_escape_changed": dict(BASE, **{"src/a.rs": A + "\n" + FN_ESC}),
    "cargo_toml_change_listed": dict(BASE, **{"Cargo.toml": FEATURES}),
    "names_split_item_where_source_had_other": BSH,
    "doc_comment_changed": dict(BASE, **{"src/a.rs": A.replace("// Adds one.", "/// Adds one.")}),
    "declared_rewrite": B_OLD, "rewrite_not_in_trailer": B_OLD,
    "rewrite_on_an_unrelated_path_fails": B_OLD,
}
for _n in ("new_pub_mod_replaces_nothing", "new_pub_mod_allowed_on_command_line_only",
           "new_pub_mod_trailer"):
    EXTRA_BASES[_n] = BASE
NEW_PUB = {"src/lib.rs": LIB + "pub mod extra;\n", "src/a.rs": cut(A, item("fn g(")),
           "src/extra.rs": "//! Extra.\n\n" + item("fn g(")}
REVIEW_CASES = [
    # 1. Rebinding
    ("rebind_import_removed_glob_supplies", 1,
     {"src/w.rs": W.replace("use crate::sync::Ordering;\n", "")},
     "`Ordering` in fn which resolved to `demo::sync::Ordering` and now only through the glob",
     None, ()),
    ("rebind_inner_import_removed_super_glob", 1,
     {"src/w.rs": WI.replace("    use std::sync::atomic::Ordering;\n", "")},
     "resolved to `std::sync::atomic::Ordering` and now to `demo::sync::Ordering`", None, ()),
    ("rebind_import_added_over_glob", 1,
     {"src/w.rs": W.replace("use crate::sync::Ordering;\nuse std::sync::atomic::*;",
                            "use crate::sync::*;\nuse std::sync::atomic::{AtomicU32, Ordering};")},
     "resolved to `demo::sync::Ordering` and now to `std::sync::atomic::Ordering`", None, ()),
    ("rebind_moved_into_file_whose_use_differs", 1,
     {"src/w.rs": W.replace("use crate::sync::Ordering;\n", "").replace(WHICH + "\n", ""),
      "src/v.rs": V + "\n" + WHICH},
     "resolved to `demo::sync::Ordering` and now to `std::sync::atomic::Ordering`", None, ()),
    ("rebind_moved_beside_private_fn", 1,
     {"src/h1.rs": H1.replace(FA, ""), "src/h2.rs": H2 + FA},
     "`helper` in fn fa resolved to `demo::h1::helper` and now to `demo::h2::helper`", None, ()),
    # 2. Code leaving the build
    ("orphan_destination", 1,
     {"src/o.rs": O.replace(DROP + "\n", ""),
      "src/o/orphan.rs": "//! Orphan.\n\nuse super::Guard;\n\n" + DROP},
     "src/o/orphan.rs is not reachable from a crate root", None, ()),
    ("orphan_test_file", 1,
     {"src/o.rs": O.replace("\n    #[test]\n    fn t() {\n        assert_eq!(1, 1);\n    }\n", ""),
      "src/o/more_tests.rs": "#[test]\nfn t() {\n    assert_eq!(1, 1);\n}\n"},
     "src/o/more_tests.rs is not reachable from a crate root", None, ()),
    ("tests_file_renamed_to_non_rs", 1,
     {"src/lib.rs": "//! Demo.\n\npub mod b;\n", "src/extra.rs": None, "src/extra.rs.off": EXTRA},
     "`mod extra` removed", None, ()),
    ("destination_behind_cfg_mod_line", 1,
     {"src/g.rs": GF.replace(DROP + "\n", ""), "src/g/gated.rs": GATED + "\n" + DROP},
     "cfg [] -> ['feature=\"fast\"']", None, ()),
    ("mod_line_moved_over_item", 1, {"src/g.rs": TOP_MOVED}, "changes module", None, ()),
    ("mod_line_dropped_file_changed", 1,
     {"src/lib.rs": "//! Demo.\n\npub mod b;\n", "src/extra.rs": EXTRA + "\n"},
     "`mod extra` removed", None, ()),
    # 3. A `use` whose visibility changes in place
    ("use_made_pub_in_place", 1, {"src/r.rs": R.replace("use inner::secret;", "pub use inner::secret;")},
     "src/r.rs:10 `pub use inner::secret`", None, ()),
    # 4. Two same-named items exchange places
    ("same_named_items_exchanged", 1,
     {"src/s1.rs": S1.replace("    1\n", "    2\n"), "src/s2.rs": S2.replace("    2\n", "    1\n")},
     "the old path `demo::s1::v` of fn v (now `demo::s2::v`) names a different item", None,
     ()),
    ("two_files_swap_contents", 1,
     {"src/h1.rs": H2.replace("H2", "H1"), "src/h2.rs": H1.replace("H1", "H2")},
     "names a different item", None, ()),
    # 5. The comma of a one-element tuple
    ("one_tuple_comma_in_moved_fn", 1,
     {"src/b.rs": B, "src/a.rs": A + "\n" + TUP.replace("(1,)", "(1)")}, "removed fn tup", None,
     ()),
    ("one_tuple_comma_in_place", 1, {"src/b.rs": B + "\n" + TUP.replace("(u32,)", "(u32)")},
     "added fn tup", None, ()),
    ("one_argument_call_comma", 0,
     {"src/a.rs": cut(A_ID, FN_ID), "src/b.rs": B + "\n" + FN_ID.replace(
         "identity(x)", "identity(\n        x,\n    )")},
     "== rustfmt fallback (0)", None, ()),
    # 6. Rewrites
    ("rewrite_names_no_module", 1,
     {"src/b.rs": B, "src/a.rs": A + "\npub(crate) fn fits(x: u64) -> bool {\n    x <= u64::MAX as "
      "u64\n}\n"}, "`u32::` names no module or crate of the old tree", "u32::=u64::", ()),
    ("rewrite_to_unrelated_place", 1,
     {"src/w.rs": W.replace("use crate::sync::Ordering;", "use std::sync::atomic::Ordering;")},
     "`std::sync::atomic::` is not where the items of `demo::sync` went",
     "crate::sync::=std::sync::atomic::", ()),
    ("rewrite_applied_zero_times", 1, NEW_MOD, "applied 0 times", "crate::old::=crate::new::", ()),
    ("rewrite_in_comment", 0,
     dict(NEW_MOD, **{"src/a.rs": A.replace(FN_R, "// Calls crate::new::value.\n" + REWRITTEN_R)}),
     "rewrite (trailer): crate::old::=crate::new::: 2 in the text", "crate::old::=crate::new::",
     ()),
    # 7. Files that are not Rust source
    ("non_rs_files_listed", 0,
     dict(move(["fn g("]), **{"Cargo.toml": FEATURES.replace("fast = []", "default = [\"fast\"]\n"
                                                              "fast = []"),
                              "README.md": "More.\n"}),
     "check-move: MOVE (.rs only); 2 other files to read", None, ()),
    ("include_file_changed", 1, {"src/one.in": "2\n"},
     "src/one.in is named by `include!` (src/a.rs)", None, ()),
    ("cargo_config_changed", 1, {".cargo/config.toml": "[build]\nrustflags = [\"--cfg\", \"x\"]\n"},
     ".cargo/config.toml: cargo or toolchain configuration", None, ()),
    ("toolchain_changed", 1, None, "rust-toolchain.toml: cargo or toolchain configuration", None,
     ()),
    ("rustfmt_toml_changed", 1, {"rustfmt.toml": "max_width = 100\n"},
     "rustfmt.toml: cargo or toolchain configuration", None, ()),
    # 8. A constant used as a pattern
    ("constant_pattern_loses_import", 1,
     {"src/a.rs": LIMIT_A.split("/// Classifies.")[0].rstrip("\n") + "\n",
      "src/b.rs": B + "\n/// Classifies." + LIMIT_A.split("/// Classifies.")[1]},
     "`LIMIT` in fn classify resolved to `demo::a::LIMIT` and now not at all", None, ()),
    # 9. A kept re-export
    ("kept_reexport_of_private_module", 1,
     {"src/lib.rs": PR_LIB.replace("mod x;\n", "mod x;\n\npub use crate::x::Secret;\n") + PG,
      "src/hidden.rs": PR_HIDDEN.replace(PG, "")},
     "`pub use crate::x::Secret` re-exports beyond the ceiling", None, ()),
    # 10. One per rule mutant that survived the self-test
    ("split_ceiling", 1, split_sp("pub(crate) "), "WIDER than `demo::sp`", None, ()),
    ("glob_no_scope_had", 1,
     move(["fn g("], b_extra_use="\nuse std::collections::*;\n"),
     "`use std::collections::*` is a glob no scope of its items had", None, ()),
    ("names_split_item_where_source_had_other", 1,
     {"src/sh.rs": SHADOW.split("mod inner {")[0] + "mod inner;\n",
      "src/sh/inner.rs": "use super::Ordering;\n\npub(super) fn f() -> Ordering {\n"
      "    Ordering::Less\n}\n"},
     "names `demo::sh::Ordering` in the split, where its items had `std::cmp::Ordering`", None,
     ()),
    ("mod_line_with_attribute_replaces_nothing", 1,
     {"src/lib.rs": LIB + "#[allow(dead_code)]\nmod extra;\n", "src/a.rs": cut(A, item("fn g(")),
      "src/extra.rs": "//! Extra.\n\n" + item("fn g(")},
     "`mod extra` replaces no module but carries", None, ()),
    ("mod_widened", 1, {"src/lib.rs": LIB.replace("mod b;", "pub mod b;")},
     "`mod b` widened to `pub`", None, ()),
    ("doc_comment_changed", 1,
     {"src/a.rs": cut(A, item("fn g(")).replace("// Adds one.", "/// Adds one."),
      "src/b.rs": B + "\n" + item("fn g(").replace("// Adds one.", "/// Adds 1.")},
     "removed fn g", None, ()),
    ("char_literal_changed", 1, move(["fn lits"], lambda t: t.replace("'{'", "'['")),
     "removed fn lits", None, ()),
    ("char_escape_changed", 1, {"src/a.rs": A, "src/b.rs": B + "\n" + FN_ESC.replace("'\\n'", "'\\t'")},
     "removed fn esc", None, ()),
    ("field_visibility_widened", 1,
     move(["struct P"], lambda t: t.replace("    b: u32,", "    pub b: u32,")),
     "visibility of b at src/b.rs:", None, ()),
    ("inner_attribute_added", 1,
     {"src/a.rs": cut(A, item("fn g(")), "src/b.rs": B.replace("//! B.\n", "//! B.\n\n#![allow(unused)]\n")
      + "\n" + item("fn g(")},
     "added inner_attr at src/b.rs:3", None, ()),
    ("merge_commit", 2, move(["fn g("]), "exactly one parent", None, ()),
    ("missing_rustfmt", 1, {"src/c.rs": C_PARENT, "src/c/tests.rs": C_TESTS},
     "rustfmt is not installed", None, ()),
    ("cargo_toml_change_listed", 0,
     dict(move(["fn g("]), **{"Cargo.toml": FEATURES.replace("fast = []", "default = [\"fast\"]\n"
                                                              "fast = []")}),
     "Cargo.toml: [features] default: (none) -> ['fast']", None, ()),
    ("retained_item_widened_in_split_root", 1,
     dict(split_sp("pub(super) "), **{"src/sp.rs": split_sp("")["src/sp.rs"] + KEEP.replace(
         "fn keep", "pub(crate) fn keep")}),
     "WIDER than `demo::sp`", None, ()),
    ("sibling_import_through_parent_globs", 0, CYC, "check-move: MOVE", None, ()),
    ("old_glob_name_now_other_item", 1,
     {"src/a.rs": cut(A_GLOB, FN_HM),
      "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse std::collections::BTreeMap as HashMap;\n")
      + "\n" + FN_HM},
     ("resolved through the glob `use std::collections::*` and now to "
      "`std::collections::BTreeMap`"), None, ()),
    ("non_rs_diff_printed", 0, dict(move(["fn g("]), **{"README.md": "More.\n"}), "+More.", None,
     ()),
    # 11. A new `pub mod` that replaces nothing
    ("new_pub_mod_replaces_nothing", 1, NEW_PUB, "src/lib.rs:8 new `pub mod extra`  WIDER", None,
     ()),
    ("new_pub_mod_allowed_on_command_line_only", 1, NEW_PUB,
     "allow-pub 'extra' is not recorded in the Move-Allow-Pub: trailer", None,
     ("--allow-pub", "extra")),
    ("new_pub_mod_trailer", 0, NEW_PUB, "allow-pub (trailer): extra", "Move-Allow-Pub: extra", ()),
]
CASES += REVIEW_CASES

# Phase 29b item 7 (M4, step Q1): a module becomes a crate of its own (`rizzdb_model::seed` →
# `rizzdb-seed`), its file the new crate's root, and the old crate keeps the public path with an
# aliased re-export.
KAPPA_BASE = {
    "Cargo.toml": WS,
    "crates/zeta/Cargo.toml": CARGO.replace('"demo"', '"zeta"'),
    "crates/zeta/src/lib.rs": "//! Zeta.\n\npub mod child;\n",
    "crates/zeta/src/child.rs": ZETA_CHILD,
}
KAPPA = {
    "crates/zeta/Cargo.toml": CARGO.replace('"demo"', '"zeta"')
    + '\n[dependencies]\nkappa = { path = "../kappa" }\n',
    "crates/zeta/src/lib.rs": "//! Zeta.\n\npub use kappa as child;\n",
    "crates/zeta/src/child.rs": None,
    "crates/kappa/Cargo.toml": CARGO.replace('"demo"', '"kappa"'),
    "crates/kappa/src/lib.rs": ZETA_CHILD,
}
KAPPA_TRAILER = "Move-Rewrites: zeta::child::=kappa::\nMove-Allow-Pub: child"
KAPPA_CASES = [
    ("module_becomes_crate", 0, KAPPA, "check-move: MOVE", KAPPA_TRAILER, ()),
    ("module_becomes_crate_alias_not_allowed", 1, KAPPA,
     "`pub use kappa as child` re-exports beyond the ceiling",
     "Move-Rewrites: zeta::child::=kappa::", ()),
    ("module_becomes_crate_file_not_its_root", 1,
     dict(KAPPA, **{"crates/kappa/src/lib.rs": "//! Kappa.\n\nmod inner;\n\npub use inner::*;\n",
                    "crates/kappa/src/inner.rs": ZETA_CHILD}),
     "its file is not the root of `kappa`", KAPPA_TRAILER, ()),
]
for _n, *_ in KAPPA_CASES:
    EXTRA_BASES[_n] = KAPPA_BASE
CASES += KAPPA_CASES

# Phase 29b item 7 (Q4) and the coordinator's request after finding 6 of the second code review:
# a module moves whole to another crate (`zeta::query` -> `kappa::ast`), re-exported by a root
# glob (`pub use ast::*`); the import sites are rewritten to the crate (`zeta::query::=kappa::`,
# inside it `zeta::query::=crate::`), the moved tests keep `use super::*`; `three` is made by a
# macro of the moved file.
AST_QUERY = ("//! Query.\n\npub struct Query(pub u32);\n\npub fn make() -> Query {\n    Query(1)\n}\n"
             "\nmacro_rules! mk {\n    ($n:ident) => {\n        pub fn $n() -> u32 {\n            3\n"
             "        }\n    };\n}\n\nmk!(three);\n"
             "\n#[cfg(test)]\nmod tests {\n    use super::*;\n\n    #[test]\n    fn makes() {\n"
             "        assert_eq!(make().0, 1);\n    }\n}\n")
AST_PLAN = "//! Plan.\n\nuse zeta::query::Query;\n\npub fn run(q: &Query) -> u32 {\n    q.0\n}\n"
AST_ALPHA = ("//! Alpha.\n\nuse zeta::query::{Query, make, three};\n\npub fn a() -> Query {\n"
             "    make()\n}\n\npub fn b() -> u32 {\n    zeta::query::make().0 + three()\n}\n")
AST_KAPPA = "//! Kappa.\n\nmod plan;\n\npub use plan::run;\n"
AST_OTHER = "//! Other.\n\npub struct Query(pub u64);\n\npub fn make() -> Query {\n    Query(2)\n}\n"
AST_BASE = {
    "Cargo.toml": WS,
    "crates/zeta/Cargo.toml": CARGO.replace('"demo"', '"zeta"'),
    "crates/zeta/src/lib.rs": "//! Zeta.\n\npub mod query;\n",
    "crates/zeta/src/query.rs": AST_QUERY,
    "crates/kappa/Cargo.toml": CARGO.replace('"demo"', '"kappa"')
    + '\n[dependencies]\nzeta = { path = "../zeta" }\n',
    "crates/kappa/src/lib.rs": AST_KAPPA,
    "crates/kappa/src/plan.rs": AST_PLAN,
    "crates/alpha/Cargo.toml": CARGO.replace('"demo"', '"alpha"')
    + '\n[dependencies]\nkappa = { path = "../kappa" }\nzeta = { path = "../zeta" }\n',
    "crates/alpha/src/lib.rs": AST_ALPHA,
}
AST_MOVE = {
    "crates/zeta/src/lib.rs": "//! Zeta.\n",
    "crates/zeta/src/query.rs": None,
    "crates/kappa/src/ast.rs": AST_QUERY,
    "crates/kappa/src/lib.rs": AST_KAPPA.replace("mod plan;\n", "mod ast;\nmod plan;\n").replace(
        "pub use plan::run;\n", "pub use ast::*;\npub use plan::run;\n"),
    "crates/kappa/src/plan.rs": AST_PLAN.replace("zeta::query::", "crate::"),
    "crates/alpha/src/lib.rs": AST_ALPHA.replace("zeta::query::", "kappa::"),
}
AST_TRAILER = "Move-Rewrites: zeta::query::=crate::@crates/kappa/src/*, zeta::query::=kappa::"
AST_CASES = [
    ("ast_module_to_crate_root_glob", 0, AST_MOVE, "check-move: MOVE", AST_TRAILER, ()),
    # `pub use other::Query` beside the glob: `kappa::Query` is now another item.
    ("ast_reexport_shadowed_by_other_item", 1,
     dict(AST_MOVE, **{"crates/kappa/src/other.rs": AST_OTHER,
                       "crates/kappa/src/lib.rs": AST_MOVE["crates/kappa/src/lib.rs"].replace(
                           "mod plan;\n", "mod other;\nmod plan;\n").replace(
                           "pub use plan::run;\n", "pub use other::Query;\npub use plan::run;\n")}),
     "`Query`", AST_TRAILER, ()),
    # A root glob for a module that did not move (`kappa::plan` stays where it was).
    ("ast_root_glob_of_unmoved_module", 1,
     dict(AST_MOVE, **{"crates/kappa/src/lib.rs": AST_MOVE["crates/kappa/src/lib.rs"]
                       + "pub use plan::*;\n"}),
     "`use plan::*` is a glob no scope", AST_TRAILER, ()),
    # The moved tests gain a glob their source scope did not have.
    ("ast_moved_file_new_glob", 1,
     dict(AST_MOVE, **{"crates/kappa/src/ast.rs": AST_QUERY.replace(
         "    use super::*;\n", "    use super::*;\n    use crate::plan::*;\n")}),
     "use crate::plan::*", AST_TRAILER, ()),
    # The old module was `pub(crate)` in `zeta` (its items reached no further than the crate):
    # the root glob makes them public, which needs `Move-Allow-Pub`.
    ("ast_root_glob_widens", 1,
     {k: v for k, v in AST_MOVE.items() if "plan" not in k and "alpha" not in k},
     "re-exports beyond the ceiling", None, ()),
]
for _n, *_ in AST_CASES:
    EXTRA_BASES[_n] = AST_BASE
EXTRA_BASES["ast_root_glob_widens"] = dict(AST_BASE, **{
    "crates/zeta/src/lib.rs": "//! Zeta.\n\npub(crate) mod query;\n",
    "crates/kappa/src/plan.rs": "//! Plan.\n\npub fn run(q: &u32) -> u32 {\n    *q\n}\n",
    "crates/alpha/src/lib.rs": "//! Alpha.\n"})
CASES += AST_CASES

# The third code review's finding 1 (and 2): a third crate re-exports the AST, as the model does;
# the caller is rewritten to it. Its import of `three` may be under a `cfg`, and its own macro
# may make another `three`. The resolver enumerates every binding a name may have in some
# configuration and fails closed where it cannot read a macro. `check_mir.py`'s self-test
# builds the same trees (Q4_THIRD_CRATE).
Q4T_TRAILER = ("Move-Rewrites: zeta::query::=crate::@crates/kappa/src/*, "
               "zeta::query::=kappa::@crates/beta/**, zeta::query::=beta::@crates/alpha/**")
Q4T_MINE = ("\nmacro_rules! mine {\n    ($n:ident) => {\n        /// Mine.\n        pub fn $n() -> u32 {"
            "\n            99\n        }\n    };\n}\n\nmine!(three);\n")
Q4T_ALPHA = ("//! Alpha.\n\nuse zeta::query::{Query, make};\n\npub fn a() -> Query {\n    make()\n}\n\n"
             "pub fn b() -> u32 {\n    zeta::query::make().0 + zeta::query::three()\n}\n")


def q4_third_crate(bind_old, bind_new, extra=""):
    """(base, commit) of the AST move with a crate `beta` that re-exports it (binding `three`
    by `bind_*`, plus `extra`) and a crate `alpha` that calls `three` through `beta` after."""
    def beta(prefix, bind):
        return ("//! Beta.\n\n" + bind + f"pub use {prefix}{{Query, make}};\n" + extra)
    bcargo = CARGO.replace('"demo"', '"beta"') + ('\n[dependencies]\nkappa = { path = "../kappa" }'
                                                  '\nzeta = { path = "../zeta" }\n')
    acargo = CARGO.replace('"demo"', '"alpha"') + ('\n[dependencies]\nbeta = { path = "../beta" }\n'
                                                   'kappa = { path = "../kappa" }\n'
                                                   'zeta = { path = "../zeta" }\n')
    base = dict(AST_BASE, **{"crates/beta/Cargo.toml": bcargo,
                             "crates/beta/src/lib.rs": beta("zeta::query::", bind_old),
                             "crates/alpha/Cargo.toml": acargo, "crates/alpha/src/lib.rs": Q4T_ALPHA})
    commit = dict(AST_MOVE, **{"crates/beta/src/lib.rs": beta("kappa::", bind_new),
                               "crates/alpha/src/lib.rs": Q4T_ALPHA.replace("zeta::query::", "beta::")})
    return base, commit


Q4_THIRD_CRATE = {
    # control: `beta` re-exports `three` unconditionally (the real Q4 and model shape)
    "q4t_honest_reexport": (0, q4_third_crate("pub use zeta::query::three;\n",
                                              "pub use kappa::three;\n")),
    # variant A: the import is dead (`cfg(any())`); `beta`'s own macro makes another `three`
    "q4t_dead_cfg_import_beside_macro": (1, q4_third_crate(
        "#[cfg(any())]\npub use zeta::query::three;\n", "#[cfg(any())]\npub use kappa::three;\n",
        Q4T_MINE)),
    # variant B: the import holds outside loom; under `cfg(loom)` the macro makes another one
    "q4t_loom_import_beside_loom_macro": (1, q4_third_crate(
        "#[cfg(not(loom))]\npub use zeta::query::three;\n",
        "#[cfg(not(loom))]\npub use kappa::three;\n",
        Q4T_MINE.replace("mine!(three);", "#[cfg(loom)]\nmine!(three);"))),
    # finding 2: `beta` globs the AST and its own macro makes `three`, shadowing the glob
    "q4t_glob_shadowed_by_macro": (1, q4_third_crate("pub use zeta::query::*;\n",
                                                     "pub use kappa::*;\n", Q4T_MINE)),
    # the same with the macro only under `cfg(loom)`
    "q4t_glob_beside_loom_macro": (1, q4_third_crate(
        "pub use zeta::query::*;\n", "pub use kappa::*;\n",
        Q4T_MINE.replace("mine!(three);", "#[cfg(loom)]\nmine!(three);"))),
    # an invocation of a macro the script cannot read beside the glob: unresolved
    "q4t_glob_beside_unknown_macro": (1, q4_third_crate(
        "pub use zeta::query::*;\n", "pub use kappa::*;\n",
        "\nzeta_macros::make!(three);\n")),
}
Q4T_NEEDLES = {"q4t_honest_reexport": "check-move: MOVE",
               "q4t_dead_cfg_import_beside_macro": "`beta::three` names `beta::three` (and 1 more)",
               "q4t_loom_import_beside_loom_macro": "`beta::three` names `beta::three` (and 1 more)",
               "q4t_glob_shadowed_by_macro": "`beta::three` names `beta::three`;",
               "q4t_glob_beside_loom_macro": "`beta::three` names `beta::three` (and 1 more)",
               "q4t_glob_beside_unknown_macro": "whose items the script cannot see"}
for _n, (_code, (_base, _commit)) in Q4_THIRD_CRATE.items():
    EXTRA_BASES[_n] = _base
    CASES.append((_n, _code, _commit, Q4T_NEEDLES[_n], Q4T_TRAILER, ()))

# The third code review's finding 4 (a-e) and 5, after the reviewer's reproducers.
GD = "crates/demo/src/"


def gaps_base(lib, **files):
    out = {"Cargo.toml": WS, "crates/demo/Cargo.toml": CARGO, GD + "lib.rs": "//! Demo.\n\n" + lib}
    out.update({GD + k + ".rs": v for k, v in files.items()})
    return out


# (a) a body path whose head also starts the `impl` header's path
G_M1 = "//! M1.\n\npub trait Tr {\n    fn t(&self) -> u32;\n}\n\npub fn helper() -> u32 {\n    1\n}\n"
G_M2 = "//! M2.\n\npub use crate::m1::Tr;\n\npub fn helper() -> u32 {\n    2\n}\n"
G_IMPL = "impl m::Tr for Guard {\n    fn t(&self) -> u32 {\n        m::helper()\n    }\n}\n"
G_A2 = "//! A.\n\nuse crate::m1 as m;\n\npub struct Guard;\n\n" + G_IMPL
G_B2 = "//! B.\n\nuse crate::a::Guard;\nuse crate::m2 as m;\n\npub fn keep() -> u32 {\n    m::helper()\n}\n"
# (b) a brace-group `use` in a function body, rewritten
G_S1 = "//! S1.\n\npub fn other() -> u32 {\n    10\n}\n\npub fn v() -> u32 {\n    1\n}\n"
G_S2 = "//! S2.\n\npub fn other() -> u32 {\n    20\n}\n"
G_A4 = "//! A.\n\npub fn use_both() -> u32 {\n    use crate::s1::{other, v};\n    v() + other()\n}\n"
G_V = "\npub fn v() -> u32 {\n    1\n}\n"
# (c) `&'a mut Guard`
G_BUMP = ("pub fn bump<'a>(g: &'a mut Guard) -> u64 {\n    g.0 += 1;\n"
          "    u64::from(g.0) + (size_of_val(&g.0) as u64)\n}\n")
G_A5 = "//! A.\n\npub struct Guard(pub u32);\n\n" + G_BUMP
G_B5 = "//! B.\n\npub struct Guard(pub u32, pub u64);\n"
# (d) a method between two `impl super::Guard` blocks of different types
G_ONE = "        pub fn one(&self) -> u32 {\n            self.0 as u32 + 1\n        }\n"
G_A6 = ("//! A.\n\npub struct Guard(pub u32);\n\nmod inner {\n    impl super::Guard {\n" + G_ONE
        + "        pub fn two(&self) -> u32 {\n            2\n        }\n    }\n}\n")
G_B6 = ("//! B.\n\npub struct Guard(pub u64);\n\nmod inner {\n    impl super::Guard {\n"
        "        pub fn three(&self) -> u32 {\n            3\n        }\n    }\n}\n")
# (e) a trailing comma in a `macro_rules!` matcher, changed in place
G_PICK = ("macro_rules! pick {\n    ($a:expr, $b:expr,) => {\n        $a\n    };\n"
          "    ($($x:expr),* $(,)?) => {\n        0\n    };\n}\n")
G_B7 = "//! B.\n\n" + G_PICK + "\npub fn p() -> u32 {\n    pick!(1, 2)\n}\n"
# (5) the AST move plus an item moved between two files of another crate
G_ALPHA1 = AST_ALPHA + "\nmod m1;\nmod m2;\n"
G_M1F = "//! M1.\n\npub fn helper() -> u32 {\n    1\n}\n\npub fn user() -> u32 {\n    helper()\n}\n"
GAPS = {
    "gap_impl_body_path_with_header_head": (
        1, gaps_base("pub mod a;\npub mod b;\npub mod m1;\npub mod m2;\n", a=G_A2, b=G_B2, m1=G_M1,
                     m2=G_M2),
        {GD + "a.rs": G_A2.replace("\n" + G_IMPL, ""), GD + "b.rs": G_B2 + "\n" + G_IMPL},
        "`m::helper` in fn t in `impl m::Tr for Guard` resolved to `demo::m1::helper`", None),
    "gap_block_use_group_rewritten": (
        1, gaps_base("pub mod a;\npub mod s1;\npub mod s2;\n", a=G_A4, s1=G_S1, s2=G_S2),
        {GD + "s1.rs": G_S1.replace(G_V, ""), GD + "s2.rs": G_S2 + G_V,
         GD + "a.rs": G_A4.replace("crate::s1::", "crate::s2::")},
        "`crate::s2::other` names `demo::s2::other`", "crate::s1::=crate::s2::"),
    "gap_block_use_group_moved_only": (
        0, gaps_base("pub mod a;\npub mod s1;\npub mod s2;\n",
                     a=G_A4.replace("{other, v}", "{v}").replace(" + other()", ""), s1=G_S1, s2=G_S2),
        {GD + "s1.rs": G_S1.replace(G_V, ""), GD + "s2.rs": G_S2 + G_V,
         GD + "a.rs": G_A4.replace("{other, v}", "{v}").replace(" + other()", "")
         .replace("crate::s1::", "crate::s2::")},
        "check-move: MOVE", "crate::s1::=crate::s2::"),
    "gap_lifetime_mut_type": (
        1, gaps_base("pub mod a;\npub mod b;\n", a=G_A5, b=G_B5),
        {GD + "a.rs": G_A5.replace("\n" + G_BUMP, ""), GD + "b.rs": G_B5 + "\n" + G_BUMP},
        "`Guard` in fn bump resolved to `demo::a::Guard` and now to `demo::b::Guard`", None),
    "gap_impl_super_guard_other_type": (
        1, gaps_base("pub mod a;\npub mod b;\n", a=G_A6, b=G_B6),
        {GD + "a.rs": G_A6.replace(G_ONE, ""),
         GD + "b.rs": G_B6.replace("    impl super::Guard {\n", "    impl super::Guard {\n" + G_ONE)},
        "`super::Guard` in the header `impl super::Guard` of fn one", None),
    "gap_macro_rules_matcher_comma": (
        1, gaps_base("pub mod b;\n", b=G_B7),
        {GD + "b.rs": G_B7.replace("($a:expr, $b:expr,)", "($a:expr, $b:expr)")},
        "removed macro_rules pick", None),
    "rewrite_plus_item_move_in_other_crate": (
        0, dict(AST_BASE, **{"crates/alpha/src/lib.rs": G_ALPHA1, "crates/alpha/src/m1.rs": G_M1F,
                             "crates/alpha/src/m2.rs": "//! M2.\n"}),
        dict(AST_MOVE, **{"crates/alpha/src/lib.rs": G_ALPHA1.replace("zeta::query::", "kappa::"),
                          "crates/alpha/src/m1.rs": "//! M1.\n",
                          "crates/alpha/src/m2.rs": G_M1F.replace("//! M1.", "//! M2.")}),
        "check-move: MOVE", AST_TRAILER),
}
for _n, (_code, _base, _commit, _needle, _trailer) in GAPS.items():
    EXTRA_BASES[_n] = _base
    CASES.append((_n, _code, _commit, _needle, _trailer, ()))

# Finding 4 of the second code review: a prefix rewrite is accepted per item. `v` moves from
# `s1` to `s2`; `other` exists in both and does not move.
S1_RW = "pub(crate) fn v() -> u32 {\n    1\n}\n\npub(crate) fn other() -> u32 {\n    10\n}\n"
S2_RW = "pub(crate) fn other() -> u32 {\n    20\n}\n"
USE_V = "\npub(crate) fn use_v() -> u32 {\n    crate::s1::v()\n}\n"
USE_OTHER = "\npub(crate) fn use_other() -> u32 {\n    crate::s1::other()\n}\n"
RW_BASE = dict(BASE, **{"src/lib.rs": LIB + "mod s1;\nmod s2;\n", "src/s1.rs": S1_RW,
                        "src/s2.rs": S2_RW})
RW_AFTER = {"src/s1.rs": "pub(crate) fn other() -> u32 {\n    10\n}\n",
            "src/s2.rs": S2_RW + "\npub(crate) fn v() -> u32 {\n    1\n}\n"}
RW_CASES = [
    ("rewrite_per_item_moved", 0, dict(RW_AFTER, **{"src/b.rs": B + USE_V.replace("s1", "s2")}),
     "check-move: MOVE", "crate::s1::=crate::s2::@src/*", ()),
    ("rewrite_redirects_unmoved_item", 1,
     dict(RW_AFTER, **{"src/b.rs": B + (USE_V + USE_OTHER).replace("s1", "s2")}),
     "`crate::s2::other` names `demo::s2::other`; `crate::s1::other` named `demo::s1::other`",
     "crate::s1::=crate::s2::@src/*", ()),
]
for _n, *_ in RW_CASES:
    EXTRA_BASES[_n] = RW_BASE
EXTRA_BASES["rewrite_per_item_moved"] = dict(RW_BASE, **{"src/b.rs": B + USE_V})
EXTRA_BASES["rewrite_redirects_unmoved_item"] = dict(RW_BASE, **{"src/b.rs": B + USE_V + USE_OTHER})
CASES += RW_CASES

# Findings 1 and 3 of the second code review: names in type position after `&mut`, `*const`,
# `as`, in a `let` path pattern, after `for` in an `impl` header, and the type and trait of the
# `impl` header of a moved member are resolved in the old and the new scope. `b.rs` has a
# `Guard` of its own.
G32 = "\npub(crate) struct Guard(pub(crate) u32);\n"
G64 = "\npub(crate) struct Guard(pub(crate) u64);\n"
BUMP = "\npub(crate) fn bump(g: &mut Guard) {\n    g.0 += 1;\n}\n"
RAW = "\npub(crate) fn raw(g: *const Guard) -> bool {\n    g.is_null()\n}\n"
CAST = "\npub(crate) fn wide(x: u8) -> usize {\n    (x as Wide) as usize\n}\n"
LETP = "\npub(crate) fn inner(g: Option<u32>) -> u32 {\n    let Some(x) = g else { return 0 };\n" \
       "    let Wrap(y) = Wrap(x);\n    y\n}\n"
MARK = "\npub(crate) trait Marker {}\n"
MIMPL = "\nimpl Marker for Guard {}\n"
GIMPL = "\nimpl Guard {\n    pub(crate) fn one(&self) -> u32 {\n        1\n    }\n}\n"
DESC = "\npub(crate) trait Describe {\n    fn d(&self) -> u32;\n}\n"
DIMPL = "\nimpl Describe for Guard {\n    fn d(&self) -> u32 {\n        1\n    }\n}\n"
HEADS_BASES = {
    "heads_mut_param_other_type": ({"src/a.rs": A + G32 + BUMP, "src/b.rs": B + G64},
                                   {"src/a.rs": A + G32, "src/b.rs": B + G64 + BUMP}),
    "heads_mut_param_same_type": ({"src/a.rs": A + G32 + BUMP},
                                  {"src/a.rs": A + G32, "src/b.rs": B.replace(
                                      "//! B.\n", "//! B.\n\nuse crate::a::Guard;\n") + BUMP}),
    "heads_const_ptr_other_type": ({"src/a.rs": A + G32 + RAW, "src/b.rs": B + G64},
                                   {"src/a.rs": A + G32, "src/b.rs": B + G64 + RAW}),
    "heads_as_other_type": ({"src/a.rs": A + "\ntype Wide = u32;\n" + CAST,
                             "src/b.rs": B + "\ntype Wide = u64;\n"},
                            {"src/a.rs": A + "\ntype Wide = u32;\n",
                             "src/b.rs": B + "\ntype Wide = u64;\n" + CAST}),
    "heads_let_pattern_other_type": (
        {"src/a.rs": A + "\npub(crate) struct Wrap(pub(crate) u32);\n" + LETP,
         "src/b.rs": B + "\npub(crate) struct Wrap(pub(crate) u32);\n"},
        {"src/a.rs": A + "\npub(crate) struct Wrap(pub(crate) u32);\n",
         "src/b.rs": B + "\npub(crate) struct Wrap(pub(crate) u32);\n" + LETP}),
    "heads_impl_for_other_type": (
        {"src/a.rs": A + G32 + MARK + MIMPL,
         "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse crate::a::Marker;\n") + G64},
        {"src/a.rs": A + G32 + MARK,
         "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse crate::a::Marker;\n") + G64 + MIMPL}),
    "impl_member_to_other_types_block": (
        {"src/a.rs": A + G32 + GIMPL, "src/b.rs": B + G64 + GIMPL.replace(
            "    pub(crate) fn one(&self) -> u32 {\n        1\n    }\n",
            "    pub(crate) fn two(&self) -> u32 {\n        2\n    }\n")},
        {"src/a.rs": A + G32, "src/b.rs": B + G64 + GIMPL.replace(
            "    pub(crate) fn one(&self) -> u32 {\n        1\n    }\n",
            "    pub(crate) fn two(&self) -> u32 {\n        2\n    }\n")[:-3]
         + "\n\n    pub(crate) fn one(&self) -> u32 {\n        1\n    }\n}\n"}),
    "impl_trait_block_to_other_type": (
        {"src/a.rs": A + G32 + DESC + DIMPL,
         "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse crate::a::Describe;\n") + G64},
        {"src/a.rs": A + G32 + DESC,
         "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse crate::a::Describe;\n") + G64 + DIMPL}),
    "impl_trait_block_to_same_type": (
        {"src/a.rs": A + G32 + DESC + DIMPL},
        {"src/a.rs": A + G32 + DESC,
         "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse crate::a::{Describe, Guard};\n")
         + DIMPL}),
}
HEADS_CASES = [
    ("heads_mut_param_other_type", 1, "`Guard` in fn bump resolved to `demo::a::Guard`"),
    ("heads_mut_param_same_type", 0, "check-move: MOVE"),
    ("heads_const_ptr_other_type", 1, "`Guard` in fn raw resolved to `demo::a::Guard`"),
    ("heads_as_other_type", 1, "`Wide` in fn wide resolved to `demo::a::Wide`"),
    ("heads_let_pattern_other_type", 1, "`Wrap` in fn inner resolved to `demo::a::Wrap`"),
    ("heads_impl_for_other_type", 1, "`Guard` in impl resolved to `demo::a::Guard`"),
    ("impl_member_to_other_types_block", 1,
     "`Guard` in the header `impl Guard` of fn one in `impl Guard` resolved to `demo::a::Guard`"),
    ("impl_trait_block_to_other_type", 1, "in the header `impl Describe for Guard`"),
    ("impl_trait_block_to_same_type", 0, "check-move: MOVE"),
]
for _n, _code, _needle in HEADS_CASES:
    EXTRA_BASES[_n] = dict(BASE, **HEADS_BASES[_n][0])
CASES += [(n, c, HEADS_BASES[n][1], needle, None, ()) for n, c, needle in HEADS_CASES]

# Finding 5: a comma inside a macro invocation is the macro's input (`stringify!(a,)` is "a,").
SFY = "\npub(crate) fn sfy() -> &'static str {\n    stringify!(a,)\n}\n"
MAC_CASES = [
    ("macro_comma_dropped", 1, {"src/a.rs": A, "src/b.rs": B + SFY.replace("(a,)", "(a)")},
     "removed fn sfy", None, ()),
    ("macro_comma_kept", 0, {"src/a.rs": A, "src/b.rs": B + SFY}, "check-move: MOVE", None, ()),
]
for _n, *_ in MAC_CASES:
    EXTRA_BASES[_n] = dict(BASE, **{"src/a.rs": A + SFY})
CASES += MAC_CASES

# Finding 7: a pure move out of a file with a glob of a module outside the workspace; the
# prelude, primitive and extern-crate names it uses resolved "through the glob" before.
A_EXT = A.replace("use crate::sync::Arc;\n", "use crate::sync::Arc;\nuse std::sync::atomic::*;\n") \
    + "\npub(crate) fn n() -> u32 {\n    AtomicU32::new(3).into_inner()\n}\n"
MAXF = ("\npub(crate) fn max() -> u64 {\n    let s = String::new();\n"
        "    u64::from(u32::MAX) + s.len() as u64 + std::mem::size_of::<u8>() as u64\n}\n")
A_IO = A.replace("use crate::sync::Arc;\n", "use crate::sync::Arc;\nuse std::io::*;\n") \
    + "\npub(crate) fn sink() -> Sink {\n    empty_sink()\n}\n"
IOF = "\npub(crate) fn ok() -> Result<()> {\n    Ok(())\n}\n"
EXT_CASES = [
    ("extern_glob_pure_move", 0, {"src/a.rs": A_EXT, "src/b.rs": B + MAXF}, "check-move: MOVE",
     None, ()),
    # `Result` came from `std::io::*`; without the glob it is the prelude's.
    ("extern_glob_result_becomes_prelude", 1, {"src/a.rs": A_IO, "src/b.rs": B + IOF},
     "`Result` in fn ok resolved through the glob `use std::io::*` and now not at all", None, ()),
]
EXTRA_BASES["extern_glob_pure_move"] = dict(BASE, **{"src/a.rs": A_EXT + MAXF})
EXTRA_BASES["extern_glob_result_becomes_prelude"] = dict(BASE, **{"src/a.rs": A_IO + IOF})
CASES += EXT_CASES

# Finding 9: `Cargo.toml` keys that change how the code compiles fail a move.
CODEGEN_CASES = [
    ("cargo_edition_changed", 1, {"Cargo.toml": CARGO.replace("2024", "2021")},
     "package.edition: 2024 -> 2021 changes how code compiles"),
    ("cargo_rust_version_added", 1, {"Cargo.toml": CARGO + 'rust-version = "1.85"\n'},
     "package.rust-version: (none) -> 1.85"),
    ("cargo_build_script_named", 1, {"Cargo.toml": CARGO + 'build = "build.rs"\n'},
     "package.build: (none) -> build.rs"),
    ("cargo_profile_added", 1, {"Cargo.toml": CARGO + "\n[profile.dev]\noverflow-checks = false\n"},
     "profile: (none) -> {'dev': {'overflow-checks': False}}"),
    ("cargo_lints_added", 1, {"Cargo.toml": CARGO + '\n[lints.rust]\nunsafe_code = "allow"\n'},
     "lints: (none) ->"),
    ("cargo_workspace_lints_added", 1,
     {"Cargo.toml": CARGO + '\n[workspace]\n\n[workspace.lints.rust]\nunsafe_code = "allow"\n'},
     "workspace.lints: (none) ->"),
]
CASES += [(n, c, dict(move(["fn g("]), **f), needle, None, ()) for n, c, f, needle in CODEGEN_CASES]


def _prepare(name, files):
    """Variants whose files are built from more than a dictionary."""
    if name == "attribute_moved_to_neighbour":
        a = A.replace("pub(crate) fn s1", "#[inline]\npub(crate) fn s1")
        base = dict(BASE, **{"src/a.rs": a})
        moved = item("fn s1(") + "\n#[inline]\n" + item("fn s2(")
        new = {"src/a.rs": cut(cut(A, item("fn s1(")), item("fn s2(")),
               "src/b.rs": B + "\n" + moved}
        return base, new
    if name == "cfg_dropped_from_use":
        a = A.replace("use crate::sync::Arc;\n", "use crate::sync::Arc;\n#[cfg(test)]\n"
                      "use std::cell::Cell;\n").replace(
            "pub(crate) fn s2", "#[cfg(test)]\npub(crate) fn cell() -> Cell<u8> {\n"
            "    Cell::new(0)\n}\n\npub(crate) fn s2")
        base = dict(BASE, **{"src/a.rs": a})
        fn = "#[cfg(test)]\npub(crate) fn cell() -> Cell<u8> {\n    Cell::new(0)\n}\n"
        new = {"src/a.rs": a.replace("#[cfg(test)]\nuse std::cell::Cell;\n", "")
               .replace(fn + "\n", ""),
               "src/b.rs": B.replace("//! B.\n", "//! B.\n\nuse std::cell::Cell;\n") + "\n" + fn}
        return base, new
    if name == "macro_rules_in_split_source":
        a = A + "\nmacro_rules! m {\n    () => {};\n}\n"
        base = dict(BASE, **{"src/a.rs": a})
        return base, move(["fn g("]) | {"src/a.rs": cut(a, item("fn g("))}
    if name == "super_path_moved_deeper":
        base = dict(BASE, **{"src/b.rs": B + "\npub(crate) fn up() -> u32 {\n"
                                          "    super::a::g(1)\n}\n"})
        new = {"src/b.rs": B.replace("//! B.\n", "//! B.\n\nmod deep;\npub use deep::*;\n"),
               "src/b/deep.rs": "pub(crate) fn up() -> u32 {\n    super::a::g(1)\n}\n"}
        return base, new
    if name == "equal_items_in_two_modules":
        two = ("#[cfg(test)]\nmod tests {\n    const T: u32 = 0;\n}\n\n"
               "#[cfg(loom)]\nmod loom_tests {\n    pub(crate) const T: u32 = 0;\n}\n")
        base = dict(BASE, **{"src/b.rs": B + "\n" + two})
        new = {"src/b.rs": B + "\n#[cfg(test)]\nmod tests;\n\n#[cfg(loom)]\nmod loom_tests;\n",
               "src/b/tests.rs": "const T: u32 = 0;\n",
               "src/b/loom_tests.rs": "pub(crate) const T: u32 = 0;\n"}
        return base, new
    if name in ("integration_test_import_reordered", "bin_import_reordered"):
        return dict(WS_BASE), files  # the fold and its import sites in one commit
    if name.startswith(("integration_test_", "bin_import_")):
        # The fold is in the base already (zeta stays): the commit changes only the import site.
        base = dict(WS_BASE, **{k: v for k, v in fold().items() if v is not None})
        return base, files
    if name.startswith("reexport_"):
        base = dict(WS_BASE)
        if name == "reexport_widened_in_fold":
            base["crates/zeta/src/lib.rs"] = ZETA_LIB.replace("pub use", "pub(crate) use")
        return base, files
    if name.startswith("glob_"):
        base = dict(BASE, **{"src/c.rs": "mod inner;\n\n" + C, "src/c/inner.rs": INNER,
                             "src/lib.rs": LIB + "mod old;\n",
                             "src/old.rs": "pub(crate) fn value() {}\n"})
        return base, files
    if name in EXTRA_BASES:
        return EXTRA_BASES[name], files
    return BASE, files


def git(cwd, *args):
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
               GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, env=env)


def write(repo, files):
    for path, text in (files or {}).items():
        p = Path(repo) / path
        if text is None:
            if p.exists():
                p.unlink()
            continue
        p.parent.mkdir(parents=True, exist_ok=True)
        p.write_text(text)


def run_case(tmp, name, files, trailer, args):
    repo = Path(tmp) / name
    repo.mkdir()
    base, new = _prepare(name, files)
    git(repo, "init", "-q", "-b", "main")
    write(repo, base)
    toolchain = ROOT / "rust-toolchain.toml"
    if toolchain.exists():
        shutil.copy(toolchain, repo / "rust-toolchain.toml")
    git(repo, "add", "-A")
    git(repo, "commit", "-q", "-m", "base")
    if name == "merge_commit":
        git(repo, "checkout", "-q", "-b", "side")
        write(repo, {"src/sync.rs": SYNC + "\npub use std::rc::Rc;\n"})
        git(repo, "commit", "-q", "-am", "side")
        git(repo, "checkout", "-q", "main")
    write(repo, new)
    if name == "toolchain_changed":
        tc = repo / "rust-toolchain.toml"
        tc.write_text(tc.read_text() + 'profile = "minimal"\n')
    git(repo, "add", "-A")
    msg = f"refactor: {name}\n\nWork-Item: test/1\n"
    if trailer and trailer.startswith("Move-"):
        msg += trailer + "\n"
    elif trailer:
        msg += f"Move-Rewrites: {trailer}\n"
    git(repo, "commit", "-q", "-m", msg)
    if name == "merge_commit":
        git(repo, "merge", "-q", "--no-edit", "side")
    env = None
    if name == "missing_rustfmt":
        env = dict(os.environ, PATH=os.pathsep.join(
            d for d in ("/usr/bin", "/bin") if not Path(d, "rustfmt").exists()))
    r = subprocess.run([sys.executable, str(SCRIPT), "HEAD", *args], cwd=repo,
                       capture_output=True, text=True, check=False, env=env)
    return r.returncode, r.stdout + r.stderr


# `CHECK_MOVE_ONLY=a,b` runs only the cases whose names start with one of those prefixes.
_ONLY = tuple(x for x in os.environ.get("CHECK_MOVE_ONLY", "").split(",") if x)
if _ONLY:
    CASES = [c for c in CASES if c[0].startswith(_ONLY)]


class CheckMoveFixtures(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp(prefix="check-move-")
        with ThreadPoolExecutor(max_workers=8) as pool:
            futures = {c[0]: pool.submit(run_case, cls.tmp, c[0], c[2], c[4], c[5])
                       for c in CASES}
            cls.results = {name: f.result() for name, f in futures.items()}

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.tmp, ignore_errors=True)


def _make(name, code, needle):
    def test(self):
        rc, out = self.results[name]
        self.assertEqual(rc, code, f"{name}: exit {rc}, expected {code}\n{out}")
        if needle.startswith("!"):
            self.assertNotIn(needle[1:], out, f"{name}: output has {needle[1:]!r}\n{out}")
        else:
            self.assertIn(needle, out, f"{name}: output lacks {needle!r}\n{out}")
    return test


for _case in CASES:
    setattr(CheckMoveFixtures, f"test_{_case[0]}", _make(_case[0], _case[1], _case[3]))


if __name__ == "__main__":
    unittest.main()
