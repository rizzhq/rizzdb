#!/usr/bin/env python3
"""Fixture self-test of `scripts/check-move.py` (Phase 29b spec, "Move discipline").

Each case builds a scratch git repository in a temporary directory: a base commit, then the
commit under test, and runs the script on it. The spec's thirteen cases come first, then the
cases added while implementing the script. Run by `scripts/check-scripts.sh`; alone:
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
     move(["fn r("], lambda t: t.replace("crate::old::", "crate::new::")),
     "rewrite (trailer): crate::old::=crate::new::", "crate::old::=crate::new::", ()),
    ("rewrite_not_in_trailer", 1,
     move(["fn r("], lambda t: t.replace("crate::old::", "crate::new::")),
     "is not recorded in the Move-Rewrites: trailer", None,
     ("--rewrite", "crate::old::=crate::new::")),
    ("malformed_rewrite", 2, move(["fn g("]), "is not 'OLD::=NEW::[@GLOB]'",
     "crate::old=crate::new", ()),
    ("rewrite_on_an_unrelated_path_fails", 1,
     move(["fn r("], lambda t: t.replace("crate::old::", "crate::new::")),
     "removed fn r", "crate::older::=crate::new::", ()),
    ("allow_pub", 0, move(["fn g("], lambda t: t.replace("pub(crate) fn g", "pub fn g")),
     "g: `pub(crate)` -> `pub`", None, ("--allow-pub", "g")),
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
    ("reexport_kept_in_fold", 0, fold(), "`pub use child::Item`  (not a split path)", FOLD, ()),
    ("reexport_widened_in_fold", 1, fold(),
     "`pub use child::Item` re-exports beyond the ceiling", FOLD, ()),
    ("reexport_added_in_fold", 1,
     fold(ZETA_LIB.replace("pub use child::Item;", "pub use child::{Item, Other};")),
     "imports `Other`", FOLD, ()),
    ("integration_test_import_reordered", 0,
     {"crates/alpha/tests/t.rs": user("T", NEW_USES)}, "check-move: MOVE", TEST_RW, ()),
    ("integration_test_import_changed", 1,
     {"crates/alpha/tests/t.rs": user("T", ("use std::fmt::Debug;", "use std::sync::Arc;"))},
     ("imports `Arc` from `std::sync::Arc`; the scope its items came from had "
      "`alpha::parent::Arc`"), TEST_RW, ()),
    ("bin_import_reordered", 0,
     {"crates/alpha/src/bin/tool.rs": user("Tool", NEW_USES, attr="", name="main")},
     "check-move: MOVE", BIN_RW, ()),
    ("glob_star_does_not_cross_slash", 1,
     {"src/c/inner.rs": INNER.replace("crate::old::", "crate::new::")},
     "src/c/inner.rs", "crate::old::=crate::new::@src/*", ()),
    ("glob_double_star_crosses_slash", 0,
     {"src/c/inner.rs": INNER.replace("crate::old::", "crate::new::")},
     "check-move: MOVE", "crate::old::=crate::new::@src/**", ()),
    ("edited_in_place", 1, {"src/b.rs": B.replace("fn h() {}", "fn h() {\n    g(1);\n}")},
     "added fn h at src/b.rs:3-5: not moved from anywhere", None, ()),
]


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
    if name.startswith(("reexport_", "integration_test_", "bin_import_")):
        base = dict(WS_BASE)
        if name == "reexport_widened_in_fold":
            base["crates/zeta/src/lib.rs"] = ZETA_LIB.replace("pub use", "pub(crate) use")
        return base, files
    if name.startswith("glob_"):
        base = dict(BASE, **{"src/c.rs": "mod inner;\n\n" + C, "src/c/inner.rs": INNER})
        return base, files
    return BASE, files


def git(cwd, *args):
    env = dict(os.environ, GIT_AUTHOR_NAME="t", GIT_AUTHOR_EMAIL="t@example.invalid",
               GIT_COMMITTER_NAME="t", GIT_COMMITTER_EMAIL="t@example.invalid")
    subprocess.run(["git", *args], cwd=cwd, check=True, capture_output=True, env=env)


def write(repo, files):
    for path, text in files.items():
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
    write(repo, new)
    git(repo, "add", "-A")
    msg = f"refactor: {name}\n\nWork-Item: test/1\n"
    if trailer:
        msg += f"Move-Rewrites: {trailer}\n"
    git(repo, "commit", "-q", "-m", msg)
    r = subprocess.run([sys.executable, str(SCRIPT), "HEAD", *args], cwd=repo,
                       capture_output=True, text=True, check=False)
    return r.returncode, r.stdout + r.stderr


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
