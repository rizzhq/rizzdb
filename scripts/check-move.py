#!/usr/bin/env python3
"""check-move.py: decides whether a commit is a move (Phase 29b spec, "Move discipline").

Usage:
    scripts/check-move.py REV [--rewrite 'OLD::=NEW::[@GLOB]']... [--allow-pub NAME]...

Exit status: 0 when REV is a move, 1 when it is not, 2 on a usage error (a malformed or
unrecorded rewrite, a merge or root commit, a source the lexer cannot read).

What it does. `git show --name-status -M REV` names the changed files. Every changed `.rs`
file is lexed (strings, byte, C and raw strings, char literals against lifetimes, nested block
comments, line and doc comments are single tokens) and split into items by brace matching
(`use`, `const`, `static`, `type`, `extern crate` end at a depth-0 `;`; other items at their
depth-0 `;` or matching `}`; outer attributes and doc comments attach to the item that follows,
plain comments too unless a blank line separates them). `impl` blocks and inline `mod` blocks
are split again into their members, so a method can leave the middle of an `impl` block and an
inline module can become a file. Each item is compared as a token stream with visibility
keywords taken out (they are compared on their own) and a `,` before `)`, `]` or `}` removed
(not inside a macro invocation, whose input is its tokens).

The rules (the spec's table):
- Same file before and after (or a rename): items are aligned; what is not aligned is removed
  (a source) or added (a destination).
- Every added item equals a removed item, keyed by the header of the `impl` block it sits in,
  attributes included. If the token streams differ, the removed item is de-indented, rewritten,
  formatted with the pinned `rustfmt` at the destination's nesting, and compared again (the
  output says so). Allowed unmatched additions: `use` lines (the import rule), `mod` lines (the
  module rule), `//!` module docs (printed). Allowed unmatched removals: `use` lines, `mod`
  lines whose module moved or whose file went with them, `//!` docs (printed).
- Order: in each destination file, the items from one source file keep their source order
  (retained items included). The block map is printed.
- Visibility: every changed keyword is printed. A new visibility passes if it is no wider than
  the old one, or no wider than the ceiling (the split's root module, for an item of a file
  whose moved items all go to modules below it; the crate otherwise), or names `--allow-pub`.
  A visible `use` (a re-export) is printed too and passes the ceiling, or is the same re-export
  its source scope had (the same item after the rewrites) at the same or a narrower reach
  (printed "as in the source"): a crate root's `pub use` moved into a module's `mod.rs` keeps
  its API without widening anything. A new or widened re-export fails unless `--allow-pub`.
- Imports, by name and scope: each name a changed `use` line imports in a destination scope
  must resolve, after the rewrites, to the path it had in the scopes its items came from, and
  its `cfg` (with the enclosing modules' `cfg`) may only narrow. Names resolved through the
  split itself (`super::X`, `self::child::*`, `pub use child::*`) are allowed and printed;
  they are followed through the split's own imports, so `use super::Ordering` that reaches a
  different `Ordering` fails.
- Paths in moved code that start with `self::` or `super::` (or `crate::` across crates) and
  were not rewritten must name the same thing at the new place.
- Module attributes: the attributes of each new `mod` line equal those of the module it
  replaces; an attribute on a `mod` line that replaces nothing fails. A `mod` line removed
  while its file stays fails.
- Rewrites: only path prefixes ending in `::`, optionally scoped to a path glob matched against
  the whole old or new path of the file (`*` and `?` stay within one path component, `**`
  crosses `/`, everything else is literal: `crates/x/src/*` names the files directly in `src/`,
  `crates/x/src/**` every file below it). They must be recorded in
  the commit's `Move-Rewrites:` trailer (one or more, separated by commas or spaces); a
  `--rewrite` that is not recorded makes the run fail. A rewrite applies to paths in the old
  text, to comments, and, when its old prefix starts with a crate name, to resolved absolute
  paths.
- `macro_rules!` or `#[macro_use]` in a file whose items are split fails hard.
- The full diff of non-`.rs` files is printed for reading.

Rules added after the `ultra` review of items 1-3 (Phase 29b log, its review table):
- Rebinding: every path head a matched (moved or retained) item uses (`a::b` paths, bare upper-
  case names, bare names called as functions; not names the item binds itself: `let`, closure
  and fn parameters, struct fields, enum variants, a block's own `use`) is resolved in its old
  and its new scope: local definitions and explicit imports before globs, globs followed
  through workspace modules (cycles of `use super::*` and `pub use child::*` included). It fails
  if the name resolves to a different path (after the rewrites and the moves of the commit), or
  resolved to a definite path before and now only through a glob of an outside module, or not at
  all (a name that resolved only through such a glob may now resolve to nothing the script
  reads when it is a prelude name, a primitive or an extern crate's path head: a pure move out
  of a file with `use std::sync::atomic::*`). A bare upper-case name that resolved before and does not now is reported as a constant
  pattern that would become a binding.
- Code leaving the build: every destination `.rs` file must be reachable from its crate root
  through `mod` lines of the new tree; each matched item's effective `cfg` (the `cfg` of the
  `mod` lines and inline modules on its module path) must be equal on both sides; a retained
  item whose inline module changes (a `mod x {` line moved over it) fails; a dropped `mod` line
  fails whether or not its file changed, unless its file was renamed to a module still declared
  or to the root (`src/lib.rs`) of the crate its rewrite names (a module that becomes a crate).
- A `use` whose visibility changes in place is printed and checked like a new re-export.
- Exchange: the old absolute path of a moved item must not name a different item in the new
  tree (two same-named items that swap places).
- The comma of a one-element tuple (expression, pattern or type: a `(` not after an identifier,
  `>`, `)`, `]` or `!`, holding one element) is kept: `(x,)` is not `(x)`.
- Rewrites: an absolute OLD must name a crate of the old tree, a relative one (`crate::`,
  `self::`, `super::`) a module of the old tree in the files its glob selects; NEW must be a
  module of the new tree that holds at least one of the old module's names. The number of
  applications is printed; a rewrite applied zero times fails.
- Files that are not Rust source: the verdict becomes `MOVE (.rs only); N other files to read`;
  `Cargo.toml` changes to `[features]`, dependencies, `[lib]`, `[[bin]]`, `[[test]]` and
  `[workspace]` are listed under their own heading; a change to `package.edition`,
  `package.rust-version`, `package.build`, `[profile.*]`, `[lints]` (or `[workspace.package]`'s
  `edition` and `rust-version`, `[workspace.lints]`) fails, inherited values compared by what
  they inherit; a file moved into another package needs the same effective `edition` there (and
  into a package the commit creates, the same `rust-version`, `build` and `[lints]`); a change
  to `.cargo/config*`, `rust-toolchain*` or `rustfmt.toml`, or to a file an `include!`,
  `include_str!`, `include_bytes!` or a non-`.rs` `#[path]` names, fails too.
- Re-exports "as in the source" and the ceiling compare effective reach: the visibility of
  every enclosing module's declaration narrows an item's own.
- A new visible `mod` line that replaces nothing is listed under visibility and held to the
  ceiling. An allowance is recorded in the commit: a `Move-Allow-Pub: NAME` trailer; a
  `--allow-pub NAME` that the trailer does not hold makes the run fail (a dry run), as an
  unrecorded `--rewrite` does.

Rules added after the second code review (batch 2) and for item 7's query AST move:
- A rewrite never moves an item: an old definition is expected where the commit moved it (a
  moved item, or the module of a renamed file), else at its old path; the new side's names are
  followed through imports and re-exports (globs included) to definitions. So `kappa::Query`,
  re-exported by `pub use ast::*` at the root of `kappa`, is the moved `kappa::ast::Query`;
  a `pub use other::Query` beside the glob makes it another item.
- Each application of a rewrite to a path in code (`OLD::X` -> `NEW::X`) is accepted per item:
  `NEW::X` must name the item `OLD::X` named, where the commit moved it, and `OLD::X`, if it
  still resolves in the new tree, must name that item too: a prefix rewrite that redirects an
  item that did not move (`crate::s1::other` -> `crate::s2::other`) fails. A rewrite's NEW may
  hold the moved items through a re-export.
- A glob of a module that moved whole (`pub use ast::*` for `zeta::query` -> `kappa::ast`),
  written in the module that declares it now, passes; it re-exports no further than a `pub`
  item of the old module reached (wider fails unless `Move-Allow-Pub`). An old glob (`use
  super::*`) is followed by the commit's moves; any other new glob fails.
- A `mod` line removed from a crate whose file went to a declared module of another crate
  passes when the old parent keeps no name for it (otherwise the module "became a crate" and
  its file must be that crate's root).

Rules added after the third code review (batch 3), shared with `check_mir.py`'s re-export
resolution:
- Names are resolved for every configuration, failing closed. A name a module defines or imports
  unconditionally and explicitly is that binding. Otherwise it has every binding it may have in
  some configuration: a definition or explicit `use` under a `cfg`, an item a module-level macro
  invocation makes there, and (unless such an invocation makes it unconditionally) what the
  module's globs supply, `cfg`-gated globs included. The items an invocation makes are read
  from a `macro_rules!` of the same file (every identifier of the input and the item names its
  body writes), `thread_local!` (its statics) and `proptest!` (its functions); any other
  module-level invocation (`include!`, a path-qualified or foreign macro) makes the name
  unresolved there. Old and new bindings must be the same set, after the commit's moves (an
  unresolved place too: only a module that moved whole, or did not change, passes); a rewrite
  must name exactly the moved item. So a `#[cfg(any())] pub use kappa::three` beside a macro that
  makes another `three`, or a `cfg(loom)` macro beside the import, fails. The items a moved
  invocation makes move with it (`thread_local!`'s statics).
- A path in a moved `impl` member is compared even when its head also starts a path of the
  block's header (`m::helper()` in `impl m::Tr`); a header path from `self`, `super` or `crate`
  (`impl super::Guard`) must name the same type at the new place; `&'a mut T` is a type, not
  a binding; a brace group after a rewritten prefix in code (`use crate::s1::{other, v};` in a
  body) is checked item by item; the commas of a `macro_rules!` definition are kept (a matcher's
  trailing comma is part of its pattern); the rewrites are checked after the items are matched.

Limits (what the script cannot see; the reviewer reads these by eye):
- Editions are compared only where a file is renamed into another package (and for a package
  the commit creates); an item moved by editing two files of packages with different editions
  in place is not compared (`check-mir` does not see it either when the item's MIR is the same).
- It is not a compiler, and a move or split commit is accepted only if `scripts/check-mir.sh
  REV` (MIR equality) passes too. Name resolution is approximate: globs are followed through
  modules of the workspace only (a glob of another crate is a name "through the glob of
  `x::y`", compared by that module, not by item), the 2018 rule "a local item shadows an extern
  crate" is checked only for items defined in the same module, macro-generated items are
  invisible, names are resolved at module scope (a block-level item or `use` that shadows a
  module name is taken as the unit's own binding), lower-case names that are not called (a
  `const` written in lower case, a unit struct used as a value) and method calls (`x.f()`,
  which resolve through types and traits) are not resolved, and a trait brought into scope by a
  `use` is checked as an import, not by the calls it enables. MIR equality covers each of
  these. A name collision through a glob or a missing import is left to the compiler.
- Names reached through a glob (`use super::*` in a new child file) are checked through the
  rebinding rule for the heads the item uses, and the glob itself is printed.
- Equality is token equality, then token equality after rustfmt; anything rustfmt does not
  normalise (a reordered `use` group, a hand-wrapped comment, a changed literal) is a
  difference. Strings are compared verbatim except for the whitespace after a line-continuing
  `\\`, which Rust skips. A `use` line is compared by what it imports, not by its text.
- Comments between items attach to the following item; a comment moved to a neighbouring item
  is a difference, not a move.
- A rewrite's glob is matched against the path a file had before the commit and, for a rename
  git detects, its new path; not against the destination of an item that leaves a file that
  stays. Scope rewrites by the source path in a split.
- Visibility ceilings are computed from module paths; whether a widened item is reachable from
  further away through a re-export is left to the compiler (a glob never widens). The name a
  change is reported under (and `--allow-pub` matches) is the identifier after the keyword: the
  item or field name, the type for a tuple-struct field, the alias of a `use x as y`.
- Module paths come from the file layout (`src/a/b.rs`, `src/a/b/mod.rs`, `tests/`, `src/bin/`)
  and the `[lib]` or `[package]` name in `Cargo.toml`; unusual layouts resolve approximately.
  A file of its own under `tests/`, `benches/`, `examples/` or `src/bin/` (or its `<name>/main.rs`)
  and `src/main.rs` are crate roots of their own; a shared helper such as `tests/common/mod.rs`
  is taken for a crate of its own too, so names it defines resolve only inside it.
- The reviewer still reads: the visibility list, the intra-split import list, the module
  declarations, the module docs, the non-`.rs` diff, and every cut (non-move commits).
"""

from __future__ import annotations

import argparse
import bisect
import difflib
import re
import subprocess
import sys
import time
from dataclasses import dataclass

import tomllib

# ------------------------------------------------------------------------------------------
# Lexer
# ------------------------------------------------------------------------------------------

PUNCTS = ("<<=", ">>=", "...", "..=", "::", "->", "=>", "==", "!=", "<=", ">=", "&&", "||",
          "+=", "-=", "*=", "/=", "%=", "^=", "&=", "|=", "<<", ">>", "..")
IDENT_RE = re.compile(r"(?:r#)?[^\W\d]\w*")
DIGITS_RE = re.compile(r"\d\w*")
WORD_RE = re.compile(r"\w*")
RAW_STR_RE = re.compile(r'(?:b|c)?r(#*)"')
STR_START_RE = re.compile(r'(?:b|c)?"')
COMMENT_KINDS = ("comment", "doc_outer", "doc_inner")


class LexError(Exception):
    pass


class Tok:
    __slots__ = ("eline", "end", "kind", "line", "start", "text")

    def __init__(self, kind, text, start, end, line, eline):
        self.kind, self.text, self.start, self.end = kind, text, start, end
        self.line, self.eline = line, eline

    def __repr__(self):
        return f"Tok({self.kind},{self.text!r},{self.line})"


def _scan_quoted(src, i, quote):
    """Index after the closing `quote` of a literal whose body starts at `i`."""
    n = len(src)
    while i < n:
        c = src[i]
        if c == "\\":
            i += 2
            continue
        if c == quote:
            return i + 1
        i += 1
    raise LexError("unterminated literal")


def lex(src):
    """Tokens of a Rust source. Whitespace is dropped; literals and comments are one token."""
    toks = []
    starts = [0] + [m.end() for m in re.finditer("\n", src)]

    def line_of(pos):
        return bisect.bisect_right(starts, pos)

    i, n = 0, len(src)
    while i < n:
        c = src[i]
        if c in " \t\r\n\f\v":
            i += 1
            continue
        s = i
        kind = None
        if src.startswith("//", i):
            j = src.find("\n", i)
            j = n if j < 0 else j
            text = src[i:j].rstrip()
            if text.startswith("//!"):
                kind = "doc_inner"
            elif text.startswith("///") and not text.startswith("////"):
                kind = "doc_outer"
            else:
                kind = "comment"
            i = j
        elif src.startswith("/*", i):
            depth, j = 0, i
            while j < n:
                if src.startswith("/*", j):
                    depth, j = depth + 1, j + 2
                elif src.startswith("*/", j):
                    depth, j = depth - 1, j + 2
                    if depth == 0:
                        break
                else:
                    j += 1
            if depth:
                raise LexError(f"unterminated block comment at line {line_of(i)}")
            text = src[i:j]
            if text.startswith("/*!"):
                kind = "doc_inner"
            elif text.startswith("/**") and not text.startswith("/***") and text != "/**/":
                kind = "doc_outer"
            else:
                kind = "comment"
            i = j
        else:
            m = RAW_STR_RE.match(src, i)
            if m:
                close = '"' + m.group(1)
                j = src.find(close, m.end())
                if j < 0:
                    raise LexError(f"unterminated raw string at line {line_of(i)}")
                i = j + len(close)
                kind = "str"
            elif STR_START_RE.match(src, i):
                i = _scan_quoted(src, src.index('"', i) + 1, '"')
                kind = "str"
            elif src.startswith("b'", i):
                i = _scan_quoted(src, i + 2, "'")
                kind = "char"
            elif c == "'":
                if i + 1 < n and src[i + 1] == "\\":
                    i = _scan_quoted(src, i + 1, "'")
                    kind = "char"
                elif i + 2 < n and src[i + 2] == "'":
                    i += 3
                    kind = "char"
                else:
                    m = IDENT_RE.match(src, i + 1)
                    if not m:
                        raise LexError(f"stray quote at line {line_of(i)}")
                    i = m.end()
                    kind = "lifetime"
            elif c.isdigit():
                j = DIGITS_RE.match(src, i).end()
                if (j + 1 < n and src[j] == "." and src[j + 1] != "."
                        and not (src[j + 1].isalpha() or src[j + 1] == "_")):
                    j = WORD_RE.match(src, j + 1).end()
                text = src[i:j]
                if (text[-1] in "eE" and not text.lower().startswith(("0x", "0b", "0o"))
                        and j + 1 < n and src[j] in "+-" and src[j + 1].isdigit()):
                    j = WORD_RE.match(src, j + 1).end()
                i = j
                kind = "number"
            else:
                m = IDENT_RE.match(src, i)
                if m:
                    i = m.end()
                    kind = "ident"
                else:
                    for p in PUNCTS:
                        if src.startswith(p, i):
                            i += len(p)
                            break
                    else:
                        i += 1
                    kind = "punct"
            text = src[s:i]
        toks.append(Tok(kind, text, s, s + len(text) if kind in COMMENT_KINDS else i,
                        line_of(s), line_of(max(s, i - 1))))
    return toks


def norm_tok(t):
    """The comparison text of a token: comments without trailing or per-line leading space;
    a string without the whitespace that follows a line-continuing `\\` (Rust skips it, and a
    de-indented string continuation differs only there)."""
    if t.kind in COMMENT_KINDS:
        if "\n" in t.text:
            return "\n".join(x.strip() for x in t.text.split("\n"))
        return t.text.rstrip()
    if t.kind == "str" and "\\\n" in t.text and not RAW_STR_RE.match(t.text):
        out, i, text = [], 0, t.text
        while i < len(text):
            if text[i] == "\\":
                if text[i + 1] == "\n":
                    out.append("\\\n")
                    i += 2
                    while i < len(text) and text[i] in " \t\n\r":
                        i += 1
                    continue
                out.append(text[i:i + 2])
                i += 2
                continue
            out.append(text[i])
            i += 1
        return "".join(out)
    return t.text


def match_brackets(toks):
    pairs = {"(": ")", "[": "]", "{": "}"}
    match, stack = {}, []
    for i, t in enumerate(toks):
        if t.kind != "punct":
            continue
        if t.text in pairs:
            stack.append(i)
        elif t.text in (")", "]", "}"):
            if not stack or pairs[toks[stack[-1]].text] != t.text:
                raise LexError(f"unbalanced '{t.text}' at line {t.line}")
            match[stack.pop()] = i
    if stack:
        raise LexError(f"unclosed '{toks[stack[-1]].text}' at line {toks[stack[-1]].line}")
    return match


# ------------------------------------------------------------------------------------------
# Item splitter
# ------------------------------------------------------------------------------------------

SEMI_KINDS = {"use", "static", "type", "const", "extern crate"}
DEF_KINDS = {"fn", "struct", "enum", "union", "trait", "mod", "static", "const", "type",
             "macro_rules"}
VIS_SCOPES = {"crate", "super", "self", "in"}


@dataclass(eq=False)
class Frame:
    kind: str  # "impl" or "mod"
    s: int  # first token of the header (attributes included)
    b: int  # the `{`
    name: str | None
    line: int
    key: tuple = ()


@dataclass(eq=False)
class Unit:
    pf: ParsedFile
    idx: int
    kind: str
    name: str | None
    s: int
    e: int
    frames: tuple
    inner: tuple
    body: int  # first token after attributes and docs
    strs: tuple = ()
    vis: tuple = ()
    key: tuple = ()
    partner: Unit | None = None
    how: str = ""  # "retained", "moved", "rustfmt"

    @property
    def impl(self):
        for f in reversed(self.frames):
            if f.kind == "impl":
                return f
        return None

    @property
    def line(self):
        return self.pf.toks[self.s].line

    @property
    def eline(self):
        return self.pf.toks[self.e - 1].eline

    @property
    def module(self):
        return self.pf.module + self.inner

    def where(self):
        return f"{self.pf.path}:{self.line}"

    def label(self):
        what = self.kind if not self.name else f"{self.kind} {self.name}"
        if self.impl is not None:
            what += f" in `{self.pf.header_text(self.impl)}`"
        return what


@dataclass(eq=False)
class ModDecl:
    pf: ParsedFile
    inner: tuple  # module containing the declaration, relative to the file
    name: str
    attrs: tuple  # normalised non-doc outer attributes
    vis: str
    inline: bool
    line: int
    path_attr: str | None

    @property
    def module(self):
        return self.pf.module + self.inner + (self.name,)


class ParsedFile:
    def __init__(self, path, side, src):
        self.path, self.side, self.src = path, side, src
        self.toks = lex(src)
        self.match = match_brackets(self.toks)
        self.units, self.frames, self.decls = [], [], []
        self.module = ()
        self.has_macros = False
        self.edits = {}
        self.touched = [False] * len(self.toks)
        self.applied = []  # (token index, rewrite): each application of a rewrite to a path
        self.tstrs = [[norm_tok(t)] for t in self.toks]
        for k, t in enumerate(self.toks):
            if t.text == "macro_rules" and k + 1 < len(self.toks) and self.toks[k + 1].text == "!":
                self.has_macros = True
            if t.text == "macro_use" and k > 0 and self.toks[k - 1].text == "[":
                self.has_macros = True
        self._split(0, len(self.toks), (), ())

    def header_text(self, frame):
        """The header as one line: attributes and the `impl` line, without comments."""
        out = []
        for x in self.toks[frame.s:frame.b]:
            if x.kind not in COMMENT_KINDS:
                out.append(x.text)
        text = " ".join(out)
        for a, b in (("# [ ", "#["), (" ]", "]"), (" ( ", "("), (" )", ")"), (" :: ", "::"),
                     (" , ", ", "), ("< ", "<"), (" >", ">"), ("] ", "] ")):
            text = text.replace(a, b)
        return text

    def _attr_end(self, i, hi):
        """First token after the outer attributes and doc comments starting at `i`."""
        t = self.toks
        while i < hi:
            if t[i].kind in ("comment", "doc_outer"):
                i += 1
            elif t[i].text == "#" and i + 1 < hi and t[i + 1].text == "[":
                i = self.match[i + 1] + 1
            else:
                break
        return i

    def _kind(self, k, hi):
        t = self.toks
        if t[k].text == "pub":
            k += 1
            if k < hi and t[k].text == "(" and k + 1 < hi and t[k + 1].text in VIS_SCOPES:
                k = self.match[k] + 1
        while k < hi:
            x = t[k].text
            nxt = t[k + 1].text if k + 1 < hi else ""
            if x in ("fn", "struct", "enum", "trait", "impl", "mod", "use", "static", "type"):
                return x, k
            if x == "union" and t[k + 1].kind == "ident":
                return x, k
            if x == "macro_rules" and nxt == "!":
                return "macro_rules", k
            if x == "const":
                if nxt in ("fn", "unsafe", "async", "extern"):
                    k += 1
                    continue
                return "const", k
            if x == "extern":
                if nxt == "crate":
                    return "extern crate", k
                if nxt == "{" or (t[k + 1].kind == "str" and k + 2 < hi and t[k + 2].text == "{"):
                    return "extern", k
                k += 2 if t[k + 1].kind == "str" else 1
                continue
            if x in ("unsafe", "async", "default", "safe", "auto"):
                k += 1
                continue
            if t[k].kind == "ident" and nxt == "!":
                return "macro", k
            # A path-qualified invocation (`crate_macros::make!(x)`): named by its last segment.
            j = k
            while j + 2 < hi and t[j].kind == "ident" and t[j + 1].text == "::" and \
                    t[j + 2].kind == "ident":
                j += 2
            if j > k and j + 1 < hi and t[j + 1].text == "!":
                return "macro", j
            return "other", k
        return "other", k

    def _name(self, kind, k, hi):
        t = self.toks
        if kind in DEF_KINDS or kind == "union":
            j = k + 1
            if kind == "macro_rules":
                j = k + 2
            if j < hi and t[j].kind == "ident":
                return t[j].text
        if kind == "macro":
            return t[k].text + "!"
        if kind == "impl":
            return None
        return None

    def _end(self, kind, k, hi):
        t, i = self.toks, k
        while i < hi:
            x = t[i].text
            if t[i].kind == "punct":
                if x == ";":
                    return i + 1, None
                if x in ("(", "["):
                    i = self.match[i] + 1
                    continue
                if x == "{":
                    if kind in SEMI_KINDS:
                        i = self.match[i] + 1
                        continue
                    return self.match[i] + 1, i
            i += 1
        raise LexError(f"item at line {t[k].line} has no end")

    def _split(self, lo, hi, frames, inner):
        t = self.toks
        i = lo
        while i < hi:
            j = i
            # Plain comments followed by a blank line stand alone.
            while j < hi and t[j].kind == "comment":
                if j + 1 >= hi or t[j + 1].line > t[j].eline + 1:
                    self._unit("comment", None, i, j + 1, frames, inner, j + 1)
                    i = j + 1
                j += 1
            body = self._attr_end(i, hi)
            if body >= hi:
                if i < hi:
                    self._unit("comment", None, i, hi, frames, inner, hi)
                return
            if t[body].kind == "doc_inner" or (
                    t[body].text == "#" and body + 1 < hi and t[body + 1].text == "!"):
                end = body + 1 if t[body].kind == "doc_inner" else self.match[body + 2] + 1
                self._unit("inner_doc" if t[body].kind == "doc_inner" else "inner_attr",
                           None, i, end, frames, inner, body)
                i = end
                continue
            kind, k = self._kind(body, hi)
            end, brace = self._end(kind, k, hi)
            while end < hi and t[end].kind == "comment" and t[end].line == t[end - 1].eline:
                end += 1
            name = self._name(kind, k, hi)
            container = brace is not None and kind in ("impl", "mod") and \
                brace + 1 < self.match[brace]
            if kind in ("use", "mod") or container:
                # Attached plain comments move like an item of their own.
                c = i
                while c < body and t[c].kind == "comment":
                    c += 1
                if c > i:
                    self._unit("comment", None, i, c, frames, inner, c)
                    i = c
            if kind == "mod" and brace is None:
                self._unit("moddecl", name, i, end, frames, inner, body)
                self.decls.append(self._decl(i, body, name, inner, False))
            elif container:
                f = Frame(kind, i, brace, name, t[i].line)
                self.frames.append(f)
                sub = inner + (name,) if kind == "mod" else inner
                if kind == "mod":
                    self.decls.append(self._decl(i, body, name, inner, True))
                self._split(brace + 1, self.match[brace], frames + (f,), sub)
            else:
                self._unit(kind, name, i, end, frames, inner, body)
            i = end

    def _decl(self, s, body, name, inner, inline):
        t = self.toks
        attrs, path_attr, i = [], None, s
        while i < body:
            if t[i].text == "#":
                e = self.match[i + 1] + 1
                words = tuple(x.text for x in t[i:e])
                if words[2:3] != ("doc",):
                    attrs.append(" ".join(words))
                if words[2:4] == ("path", "=") and t[i + 4].kind == "str":
                    path_attr = t[i + 4].text.strip('"')
                i = e
            else:
                i += 1
        vis = ""
        if t[body].text == "pub":
            e = body + 1
            if t[e].text == "(" and t[e + 1].text in VIS_SCOPES:
                e = self.match[e] + 1
            # As `strip_vis` spells it (`pub(crate)`, `pub(in crate::a)`): `reach` reads it.
            vis = re.sub(r" ?([()]) ?", r"\1", " ".join(x.text for x in t[body:e]))
            vis = vis.replace(" :: ", "::")
        return ModDecl(self, inner, name, tuple(attrs), vis, inline, t[body].line, path_attr)

    def _unit(self, kind, name, s, e, frames, inner, body):
        self.units.append(Unit(self, len(self.units), kind, name, s, e, frames, inner, body))

    # -- rewrites and keys --

    def apply_rewrites(self, rewrites):
        t = self.toks
        rws = sorted(rewrites, key=lambda r: -len(r.old_segs))
        i = 0
        while i < len(t):
            tk = t[i]
            if tk.kind in COMMENT_KINDS:
                new = tk.text
                for r in rws:
                    new, n = r.comment_re.subn(r.new, new)
                    r.uses += n
                if new != tk.text:
                    self.edits[i] = new
                    self.tstrs[i] = [norm_tok(Tok(tk.kind, new, 0, 0, 0, 0))]
                    self.touched[i] = True
            elif tk.kind == "ident" and self._path_start(i):
                for r in rws:
                    n = len(r.old_segs)
                    if all(i + 2 * a + 1 < len(t) and t[i + 2 * a].text == seg
                           and t[i + 2 * a + 1].text == "::" for a, seg in enumerate(r.old_segs)):
                        out = []
                        for seg in r.new_segs:
                            out += [seg, "::"]
                        self.tstrs[i] = out
                        self.edits[i] = r.new
                        for a in range(1, 2 * n):
                            self.tstrs[i + a] = []
                            self.edits[i + a] = ""
                        for a in range(2 * n):
                            self.touched[i + a] = True
                        self.applied.append((i, r))
                        r.uses += 1
                        i += 2 * n - 1
                        break
            i += 1

    def _path_start(self, i):
        t = self.toks
        if i == 0 or t[i - 1].text != "::":
            return True
        return i < 2 or not (t[i - 2].kind == "ident" or t[i - 2].text in (">", ")"))

    def compute_keys(self):
        for f in self.frames:
            strs = [x for k in range(f.s, f.b) for x in self.tstrs[k]
                    if not x.startswith(("//", "/*")) or x.startswith(("///", "/**"))]
            f.key = tuple(strip_vis(norm_commas(strs))[0])
        for u in self.units:
            strs = [x for k in range(u.s, u.e) for x in self.tstrs[k]]
            stripped, vis = strip_vis(norm_commas(strs))
            u.key = (u.impl.key if u.impl else None, tuple(stripped))
            u.vis = tuple(vis)

    def unit_text(self, u):
        """The unit's text with the rewrites spliced in, de-indented by its first column."""
        t, src = self.toks, self.src
        indent = t[u.s].start - (src.rfind("\n", 0, t[u.s].start) + 1)
        out = []
        for k in range(u.s, u.e):
            if k > u.s:
                gap = src[t[k - 1].end:t[k].start]
                if "\n" in gap:
                    lines = gap.split("\n")
                    gap = "\n".join(lines[:-1] + [_dedent(lines[-1], indent)])
                out.append(gap)
            out.append(self.edits.get(k, src[t[k].start:t[k].end]))
        return "".join(out)


def _dedent(s, n):
    k = 0
    while k < n and k < len(s) and s[k] == " ":
        k += 1
    return s[k:]


def strip_vis(strs):
    """Token strings without visibility keywords, and [(position, keyword, name)]."""
    out, vis, i = [], [], 0
    while i < len(strs):
        if strs[i] == "pub":
            j = i + 1
            if j + 1 < len(strs) and strs[j] == "(" and strs[j + 1] in VIS_SCOPES:
                depth = 0
                while j < len(strs):
                    depth += strs[j] == "("
                    depth -= strs[j] == ")"
                    j += 1
                    if depth == 0:
                        break
            text = "pub" if j == i + 1 else "pub(" + " ".join(strs[i + 2:j - 1]) + ")"
            text = text.replace(" :: ", "::")
            name = None
            for x in strs[j:j + 6]:
                if x not in ("fn", "struct", "enum", "const", "static", "type", "trait", "mod",
                             "use", "unsafe", "async", "extern", "union", "crate", "mut") and \
                        re.match(r"^[^\W\d]\w*$", x):
                    name = x
                    break
            vis.append((len(out), text, name))
            i = j
            continue
        out.append(strs[i])
        i += 1
    return out, vis


KEYWORDS = {"as", "async", "await", "box", "break", "const", "continue", "crate", "dyn", "else",
            "enum", "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match",
            "mod", "move", "mut", "pub", "ref", "return", "self", "Self", "static", "struct",
            "super", "trait", "true", "type", "union", "unsafe", "use", "where", "while", "yield"}


def norm_commas(strs):
    """Token strings without a `,` before `)`, `]` or `}`, except the comma of a one-element
    tuple (expression, pattern or type): `(x,)` is not `(x)`. A `(` after an identifier that is
    not a keyword, or after `>`, `)`, `]` or `!`, opens arguments, where the comma is
    insignificant (`f(x,)` is `f(x)`). Inside a macro invocation (`name!(...)`, `[...]`,
    `{...}`) every comma is kept: the macro sees its tokens (`stringify!(a,)` is `"a,"`)."""
    out, stack = [], []  # stack: for each open bracket, whether it is (in) a macro's input
    for k, x in enumerate(strs):
        if x in ("(", "[", "{"):
            mac = (k >= 2 and strs[k - 1] == "!" and
                   re.match(r"^(?:r#)?[^\W\d]\w*$", strs[k - 2]) is not None and
                   strs[k - 2] not in KEYWORDS) or \
                (k >= 3 and strs[k - 2] == "!" and strs[k - 3] == "macro_rules")
            stack.append(mac or (bool(stack) and stack[-1]))
        elif x in (")", "]", "}") and stack:
            stack.pop()
        if x == "," and not (stack and stack[-1]):
            j = k + 1
            while j < len(strs) and strs[j].startswith(("//", "/*")):
                j += 1
            if j < len(strs) and strs[j] in (")", "]", "}") and \
                    (strs[j] != ")" or not _one_tuple(strs, k)):
                continue
        out.append(x)
    return out


def _one_tuple(strs, comma):
    """Whether the `,` at `comma`, just before a `)`, ends a one-element tuple."""
    depth, i = 0, comma - 1
    while i >= 0:
        x = strs[i]
        if x in (")", "]", "}"):
            depth += 1
        elif x in ("(", "[", "{"):
            if depth == 0:
                break
            depth -= 1
        elif x == "," and depth == 0:
            return False
        i -= 1
    if i < 0 or strs[i] != "(" or i == comma - 1:
        return False
    prev = strs[i - 1] if i > 0 else ""
    if prev in (">", ")", "]", "!"):
        return False
    return not (re.match(r"^(?:r#)?[^\W\d]\w*$", prev) and prev not in KEYWORDS)


# ------------------------------------------------------------------------------------------
# Rewrites
# ------------------------------------------------------------------------------------------

REWRITE_RE = re.compile(r"^((?:[A-Za-z_]\w*::)+)=((?:[A-Za-z_]\w*::)+)(?:@(\S+))?$")


class UsageError(Exception):
    pass


class Rewrite:
    def __init__(self, raw):
        m = REWRITE_RE.match(raw)
        if not m:
            raise UsageError(f"rewrite '{raw}' is not 'OLD::=NEW::[@GLOB]' with path prefixes "
                             "ending in '::'")
        self.raw, self.old, self.new, self.glob = raw, m.group(1), m.group(2), m.group(3)
        self.old_segs = self.old[:-2].split("::")
        self.new_segs = self.new[:-2].split("::")
        self.absolute = self.old_segs[0] not in ("crate", "self", "super")
        self.comment_re = re.compile(r"(?<![\w:])" + re.escape(self.old))
        self.uses = 0  # applications in the text (paths and comments)
        self.resolved = 0  # applications to resolved absolute paths

    def applies(self, *paths):
        return self.glob is None or any(p and glob_re(self.glob).fullmatch(p) for p in paths)


def glob_re(glob):
    """A rewrite's path glob: `**` matches any characters, `/` included; `*` and `?` match
    within one path component (not `/`); every other character is literal."""
    out, i = [], 0
    while i < len(glob):
        if glob.startswith("**", i):
            out.append(".*")
            i += 2
        elif glob[i] == "*":
            out.append("[^/]*")
            i += 1
        elif glob[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(glob[i]))
            i += 1
    return re.compile("".join(out))


def fwd(abs_path, rewrites, paths):
    """An old absolute path in the new tree: the absolute rewrites applied once."""
    p = abs_path + "::"
    for r in sorted(rewrites, key=lambda r: -len(r.old_segs)):
        if r.absolute and r.applies(*paths) and p.startswith(r.old):
            p = r.new + p[len(r.old):]
            r.resolved += 1
            break
    return p[:-2]


# ------------------------------------------------------------------------------------------
# Git and the module tree
# ------------------------------------------------------------------------------------------


class Repo:
    def __init__(self, root):
        self.root = root
        self._ls, self._cat = {}, {}

    def git(self, *args):
        r = subprocess.run(["git", *args], cwd=self.root, capture_output=True, text=True,
                           check=False)
        if r.returncode != 0:
            raise UsageError(f"git {' '.join(args)}: {r.stderr.strip()}")
        return r.stdout

    def files(self, rev):
        if rev not in self._ls:
            self._ls[rev] = set(self.git("ls-tree", "-r", "--name-only", rev).splitlines())
        return self._ls[rev]

    def show(self, rev, path):
        if path not in self.files(rev):
            return None
        if (rev, path) not in self._cat:
            self._cat[(rev, path)] = self.git("show", f"{rev}:{path}")
        return self._cat[(rev, path)]


def crate_of(repo, rev, path):
    """(crate name, source dir, module path within the crate) of a file, by layout."""
    parts = path.split("/")
    files = repo.files(rev)
    for k in range(len(parts) - 2, -1, -1):
        top, d = parts[k], "/".join(parts[:k])
        manifest = (d + "/" if d else "") + "Cargo.toml"
        if top not in ("src", "tests", "benches", "examples") or manifest not in files:
            continue
        pkg = _cargo_name(repo.show(rev, manifest) or "") or (parts[k - 1] if k else "crate")
        rest = parts[k + 1:]
        if top == "src" and rest[:1] != ["bin"] and rest != ["main.rs"]:
            return pkg, "/".join(parts[:k + 1]), tuple(_mod_parts(rest))
        # A crate of its own: a binary, an integration test, a bench or an example.
        base = parts[:k + 2] if rest[:1] == ["bin"] else parts[:k + 1]
        if rest[:1] == ["bin"]:
            rest = rest[1:]
        name = f"{pkg}/{top}/{rest[0].removesuffix('.rs')}"
        if len(rest) == 1:
            return name, "/".join(base), ()
        return name, "/".join(base + [rest[0]]), tuple(_mod_parts(rest[1:]))
    for k in range(len(parts) - 1, -1, -1):
        if parts[k] == "src":
            return "crate", "/".join(parts[:k + 1]), tuple(_mod_parts(parts[k + 1:]))
    return "crate", "", tuple(_mod_parts(parts))


def crate_root(path, srcdir, module):
    """The root file of a crate of its own (an integration test, a bench, an example, a
    binary): `tests/t.rs` is its own root, `tests/t/main.rs` the root of `tests/t/`."""
    if module:
        return None
    if path.rsplit("/", 1)[0] == srcdir:
        return path
    return srcdir + "/main.rs"


def _cargo_name(text):
    section, names = None, {}
    for line in text.splitlines():
        m = re.match(r"^\s*\[([^\]]+)\]", line)
        if m:
            section = m.group(1).strip()
            continue
        m = re.match(r'^\s*name\s*=\s*"([^"]+)"', line)
        if m and section in ("package", "lib"):
            names[section] = m.group(1)
    name = names.get("lib") or names.get("package")
    return name.replace("-", "_") if name else None


def _mod_parts(rest):
    if not rest:
        return []
    rest = list(rest)
    last = rest[-1].removesuffix(".rs")
    if last == "mod" or (len(rest) == 1 and last in ("lib", "main")):
        return rest[:-1]
    return rest[:-1] + [last]


@dataclass
class Import:
    name: str
    segs: tuple
    glob: bool
    unit: Unit
    line: int


def parse_use(u):
    """Imports of a `use` unit: [(name, segments, glob, line)]."""
    t = u.pf.toks
    i = u.body
    while t[i].text != "use":
        i += 1
    i += 1
    out = []

    def tree(i, prefix):
        segs = list(prefix)
        if t[i].text == "::":
            segs.append("")
            i += 1
        while True:
            x = t[i].text
            if x == "{":
                i += 1
                while t[i].text != "}":
                    i = tree(i, segs)
                    if t[i].text == ",":
                        i += 1
                return i + 1
            if x == "*":
                out.append(Import("*", tuple(segs), True, u, t[i].line))
                return i + 1
            segs.append(x)
            line = t[i].line
            i += 1
            if t[i].text == "::":
                i += 1
                continue
            name = x
            if t[i].text == "as":
                name = t[i + 1].text
                i += 2
            if x == "self":
                segs = segs[:-1]
                name = segs[-1] if name == "self" else name
            if name == "_":
                name = "_:" + "::".join(segs)
            out.append(Import(name, tuple(segs), False, u, line))
            return i

    tree(i, [])
    return out


MACRO_ITEM_KWS = ("fn", "struct", "enum", "union", "const", "static", "type", "trait", "mod")


def _macro_made(pf, u):
    """The names a module-level macro invocation may define, or None when the script cannot
    tell: for a `macro_rules!` of the same file, every identifier of the input and the item
    names written in its body; for `thread_local!` its `static` names; for `proptest!` its
    `fn` names. `include!` and other macros are unknown."""
    t = pf.toks
    k = next((i for i in range(u.body, u.e) if t[i].text in "([{"), u.e)
    inner = t[k + 1:pf.match.get(k, u.e)] if k < u.e else []
    name = (u.name or "")[:-1]
    if name in ("thread_local", "proptest"):
        kw = "static" if name == "thread_local" else "fn"
        return {inner[i + 1].text for i in range(len(inner) - 1)
                if inner[i].text == kw and inner[i + 1].kind == "ident"} - {"mut"} | \
            {inner[i + 2].text for i in range(len(inner) - 2)
             if inner[i].text == "static" and inner[i + 1].text == "mut"}
    bang = next((i for i in range(u.body, u.e) if t[i].text == "!"), u.e)
    if bang - 2 >= u.body and t[bang - 2].text == "::":
        return None  # path-qualified: not this file's `macro_rules!` of that name
    rules = [x for x in pf.units if x.kind == "macro_rules" and x.name == name]
    if len(rules) != 1:
        return None
    r = rules[0]
    body = t[r.body:r.e]
    made = {x.text for x in inner if x.kind == "ident"}
    made |= {body[i + 1].text for i in range(len(body) - 1)
             if body[i].text in MACRO_ITEM_KWS and body[i + 1].kind == "ident"}
    return made


def cfg_atoms(pf, s, e):
    """The `cfg` conjuncts of the outer attributes in tokens [s, e): `all(a, b)` flattened."""
    t, atoms, i = pf.toks, set(), s
    while i < e:
        if t[i].text == "#" and i + 1 < e and t[i + 1].text == "[":
            j = pf.match[i + 1]
            if t[i + 2].text == "cfg" and t[i + 3].text == "(":
                atoms |= _flatten(t, i + 4, pf.match[i + 3])
            i = j + 1
        else:
            i += 1
    return atoms


def _flatten(t, s, e):
    if t[s].text == "all" and t[s + 1].text == "(":
        out, depth, start = set(), 0, s + 2
        for k in range(s + 2, e):
            depth += t[k].text in ("(", "[")
            depth -= t[k].text in (")", "]")
            if (t[k].text == "," and depth == 0) or (depth < 0):
                if start < k:
                    out |= _flatten(t, start, k)
                start = k + 1
            if depth < 0:
                break
        return out
    return {"".join(x.text for x in t[s:e])}


class ModInfo:
    def __init__(self, module):
        self.module = module
        self.imports = {}
        self.globs = []
        self.defs = set()
        self.decls = {}
        # Fail closed (the third code review's finding 1): names bound under a `cfg` (a `use`,
        # a definition, a `mod`), globs under a `cfg`, and the module-level macro invocations
        # (`include!` among them): [(cfg atoms, identifiers of the input, `name!`, line)].
        self.cond_defs = set()
        self.cond_imports = set()  # id() of the `Import`s under a `cfg`
        self.cond_globs = []
        self.macros = []  # (gated, names it may make or None when unknown, `name!`, line)


class ModuleDB:
    """One side of the commit: module paths to their imports, definitions and declarations."""

    def __init__(self, repo, rev, parsed):
        self.repo, self.rev = repo, rev
        self.parsed = parsed  # path -> ParsedFile, the changed files of this side
        self.crates = {}  # crate name -> source dir
        self.roots = {}  # crate name -> root file, for crates of their own (tests, bins)
        self.path_map = {}  # file -> module path, from `#[path]`
        self._files = {}
        self._info = {}
        self._defs = {}
        self._stack, self._cycle = set(), False
        self.unresolved = {}  # path -> why the resolution stops there

    def parse(self, path):
        if path in self.parsed:
            return self.parsed[path]
        if path not in self._files:
            src = self.repo.show(self.rev, path)
            pf = None
            if src is not None:
                try:
                    pf = ParsedFile(path, "?", src)
                    pf.module = self.module_of(path)
                except LexError:
                    pf = None
            self._files[path] = pf
        return self._files[path]

    def module_of(self, path):
        if path in self.path_map:
            return self.path_map[path]
        name, srcdir, mod = crate_of(self.repo, self.rev, path)
        self.crates.setdefault(name, srcdir)
        if "/" in name:
            root = crate_root(path, srcdir, mod)
            if root is not None:
                self.roots.setdefault(name, root)
            elif name not in self.roots and srcdir + "/main.rs" in self.repo.files(self.rev):
                # A file below the root of `tests/t/main.rs` (a root's `mod` lines resolve
                # in the root's own directory).
                self.roots[name] = srcdir + "/main.rs"
        return (name,) + mod

    def file_of(self, module):
        srcdir = self.crates.get(module[0])
        if srcdir is None:
            return None
        for path, m in self.path_map.items():
            if m == module:
                return path
        rel = "/".join(module[1:])
        if not rel and module[0] in self.roots:
            return self.roots[module[0]]
        cands = ([f"{srcdir}/lib.rs", f"{srcdir}/main.rs"] if not rel
                 else [f"{srcdir}/{rel}.rs", f"{srcdir}/{rel}/mod.rs"])
        files = self.repo.files(self.rev)
        for c in cands:
            if c in files:
                return c
        return None

    def info(self, module):
        if module in self._info:
            return self._info[module]
        self._info[module] = None
        pf, inner = None, ()
        path = self.file_of(module)
        if path:
            pf = self.parse(path)
        elif len(module) > 1:
            parent = self.info(module[:-1])
            if parent is not None and module[-1] in parent.decls and \
                    parent.decls[module[-1]].inline:
                d = parent.decls[module[-1]]
                pf, inner = d.pf, d.inner + (d.name,)
        if pf is None:
            return None
        info = ModInfo(module)
        for u in pf.units:
            if u.inner != inner:
                continue
            gated = bool(cfg_atoms(pf, u.s, u.body))
            if u.kind == "use":
                for imp in parse_use(u):
                    if imp.glob:
                        info.globs.append(imp)
                        if gated:
                            info.cond_globs.append(imp)
                    else:
                        info.imports.setdefault(imp.name, []).append(imp)
                        if gated:
                            info.cond_imports.add(id(imp))
            elif u.name and u.impl is None and u.kind in DEF_KINDS | {"union", "moddecl"}:
                info.defs.add(u.name)
                if gated:
                    info.cond_defs.add(u.name)
            elif u.kind == "macro" and u.impl is None:
                info.macros.append((gated, _macro_made(pf, u), u.name, u.line))
        for d in pf.decls:
            if d.inner == inner:
                info.decls[d.name] = d
                info.defs.add(d.name)
                if any(a.startswith("# [ cfg") for a in d.attrs):
                    info.cond_defs.add(d.name)
        self._info[module] = info
        return info

    def chain_atoms(self, module):
        atoms = set()
        for k in range(2, len(module) + 1):
            parent = self.info(module[:k - 1])
            d = parent.decls.get(module[k - 1]) if parent else None
            if d is not None:
                atoms |= _attr_cfgs(d.attrs)
        return atoms

    def find_crate(self, name):
        """Registers the library crate `name` of this tree (its `Cargo.toml` anywhere in the
        tree); whether it exists."""
        if name in self.crates:
            return True
        for path in sorted(self.repo.files(self.rev)):
            if not path.endswith("Cargo.toml"):
                continue
            d = path[:-len("Cargo.toml")].rstrip("/")
            lib = (d + "/" if d else "") + "src/lib.rs"
            if lib in self.repo.files(self.rev) and \
                    _cargo_name(self.repo.show(self.rev, path) or "") == name:
                self.crates[name] = (d + "/" if d else "") + "src"
                return True
        return False

    def register_path_attrs(self, declaring):
        """`#[path]` targets of the files `declaring` (found by `git grep` over the tree), so
        that a `#[path]` module file resolves wherever its declaration is."""
        for _ in range(3):  # a `#[path]` file may declare one in turn
            for path in sorted(declaring):
                pf = self.parse(path)
                if pf is None:
                    continue
                for d in pf.decls:
                    if d.path_attr and not d.inline:
                        target = path_attr_target(pf.path, self.is_modrs(pf.path), d)
                        self.path_map[target] = self.module_of(pf.path) + d.inner + (d.name,)
                        self._info.clear()
                        if target in self._files and self._files[target] is not None:
                            self._files[target].module = self.path_map[target]

    def is_modrs(self, path):
        name = path.rsplit("/", 1)[-1]
        return name in ("lib.rs", "main.rs", "mod.rs") or path in self.path_map or \
            crate_root(path, *crate_of(self.repo, self.rev, path)[1:]) == path

    def child_file(self, path, d):
        """The file of the non-inline `mod` declaration `d` of file `path`."""
        if d.path_attr:
            return path_attr_target(path, self.is_modrs(path), d)
        here = path.rsplit("/", 1)[0] if "/" in path else ""
        base = here if self.is_modrs(path) else path.removesuffix(".rs")
        stem = "/".join(x for x in [base, *d.inner, d.name] if x)
        if stem + ".rs" in self.repo.files(self.rev):
            return stem + ".rs"
        return stem + "/mod.rs"

    def reachable(self, root):
        """The files reachable from the crate root file `root` through `mod` lines."""
        seen, todo = set(), [root]
        while todo:
            path = todo.pop()
            if path in seen:
                continue
            seen.add(path)
            pf = self.parse(path)
            if pf is None:
                continue
            for d in pf.decls:
                if not d.inline:
                    todo.append(self.child_file(path, d))
        return seen

    def resolve_def(self, module, name, depth=0):
        """What `name` names in `module`, followed through workspace imports and globs:
        {(path, how)} with how "def" (a definite path), "glob" (path: an external glob's
        module), "unresolved" (path: where the script cannot tell; the reason is in
        `self.unresolved`) or "none". Unconditional definitions and explicit imports come
        before globs; a name bound only under a `cfg` or by a macro invocation has every
        binding it may have in some configuration."""
        key = (module, name)
        if key in self._defs:
            return self._defs[key]
        if key in self._stack:  # a glob cycle (`use super::*` in a child of `use child::*`)
            self._cycle = True
            return frozenset()
        outer, self._cycle = self._cycle, False
        self._stack.add(key)
        info = self.info(module) if depth < 12 else None
        out = set()
        here = "::".join(module + (name,))
        imps = info.imports.get(name, []) if info is not None else []
        certain = [i for i in imps if id(i) not in info.cond_imports]
        if info is None or (name in info.defs and name not in info.cond_defs):
            out.add((here, "def"))
        elif certain or (imps and name not in info.defs and not self._open(info, name)):
            for imp in (certain or imps):
                target = tuple(abs_path(imp.segs, module, self).split("::"))
                if len(target) > 1 and self.info(target[:-1]) is not None:
                    before = self._cycle
                    self._cycle = False
                    sub = {x for x in self.resolve_def(target[:-1], target[-1], depth + 1)
                           if x[1] != "none"}
                    cyc, self._cycle = self._cycle, before or self._cycle
                    # Not found in a workspace module: a macro-made or unseen item; on a cycle
                    # the other globs of the scope being resolved supply it.
                    out |= sub or (set() if cyc else {("::".join(target), "def")})
                else:
                    out.add(("::".join(target), "def"))
        elif any(m[1] is None for m in info.macros):
            # Fail closed: a module-level macro invocation the script cannot read (`include!`,
            # a macro defined elsewhere) may make any name.
            m = next(m for m in info.macros if m[1] is None)
            out.add((here, "unresolved"))
            self.unresolved[here] = (f"`{'::'.join(module)}` has a module-level `{m[2]}` (line "
                                     f"{m[3]}) whose items the script cannot see")
        else:
            # Every binding the name may have in some configuration (the third code review's
            # finding 1): a definition or an explicit import under a `cfg`, an item a macro
            # invocation makes (`agg_builders!(..., sum => Sum, ...)` makes `sum` here), and,
            # unless a macro makes it unconditionally, whatever the globs supply.
            if name in info.defs:
                out.add((here, "def"))
            made = [m for m in info.macros if name in m[1]]
            if made:
                out.add((here, "def"))
            for imp in imps:
                target = tuple(abs_path(imp.segs, module, self).split("::"))
                if len(target) > 1 and self.info(target[:-1]) is not None:
                    sub = {x for x in self.resolve_def(target[:-1], target[-1], depth + 1)
                           if x[1] != "none"}
                    out |= sub or {("::".join(target), "def")}
                else:
                    out.add(("::".join(target), "def"))
            if not any(not m[0] for m in made):
                out |= self._through_globs(info, module, name, depth)
        self._stack.discard(key)
        res = frozenset(out or {("", "none")})
        if not self._cycle:  # a result that met a cycle is partial: not cached
            self._defs[key] = res
        self._cycle = outer or self._cycle
        return res

    def _open(self, info, name):
        """Whether `name`, bound in the module `info` only under a `cfg`, may resolve to
        something else in another configuration: a glob or a macro invocation there."""
        return bool(info.globs) or any(m[1] is None or name in m[1] for m in info.macros)

    def _through_globs(self, info, module, name, depth):
        out = set()
        for g in info.globs:
            tmod = tuple(abs_path(g.segs, module, self).split("::"))
            if self.info(tmod) is not None:
                out |= {x for x in self.resolve_def(tmod, name, depth + 1) if x[1] != "none"}
            else:
                out.add(("::".join(tmod), "glob"))
        return out

    def resolve_path(self, module, segs):
        """A path written in `module` (its first segment resolved in that scope, the rest
        walked through workspace modules), as resolve_def's set."""
        cur = self.resolve_def(module, segs[0])
        for seg in segs[1:]:
            nxt = set()
            for path, how in cur:
                if how != "def":
                    nxt.add((path, how))
                    continue
                m = tuple(path.split("::"))
                if self.info(m) is not None:
                    nxt |= {x for x in self.resolve_def(m, seg) if x[1] != "none"}
                else:
                    nxt.add((path + "::" + seg, "def"))
            cur = frozenset(nxt)
        return cur


def path_declaring(repo, rev):
    """The `.rs` files of tree `rev` that hold a `#[path]` attribute."""
    r = subprocess.run(["git", "grep", "-l", "-I", "-E", r"#\[\s*path\s*=", rev, "--", "*.rs"],
                       cwd=repo.root, capture_output=True, text=True, check=False)
    if r.returncode not in (0, 1):
        raise UsageError(f"git grep: {r.stderr.strip()}")
    return {line.split(":", 1)[1] for line in r.stdout.splitlines()}


def tree_db(repo, rev):
    """A ModuleDB of the whole tree `rev` (nothing parsed ahead), `#[path]` modules known."""
    db = ModuleDB(repo, rev, {})
    db.register_path_attrs(path_declaring(repo, rev))
    return db


def path_attr_target(path, modrs, d):
    """The file a `#[path]` attribute on the declaration `d` of file `path` names: relative to
    the file's directory; inside inline modules, below them (and below the file's own module
    name for a file that is not `mod.rs`-like)."""
    here = path.rsplit("/", 1)[0] if "/" in path else ""
    base = here
    if d.inner:
        base = "/".join(x for x in [here if modrs else path.removesuffix(".rs"), *d.inner] if x)
    return _normpath(f"{base}/{d.path_attr}" if base else d.path_attr)


def _attr_cfgs(attrs):
    out = set()
    for a in attrs:
        toks = lex(a)
        pf = _Shim(toks)
        out |= cfg_atoms(pf, 0, len(toks))
    return out


class _Shim:
    def __init__(self, toks):
        self.toks = toks
        self.match = match_brackets(toks)


def abs_path(segs, module, db):
    if not segs:
        return "::".join(module)
    s0 = segs[0]
    if s0 == "":
        return "::".join(segs[1:])
    if s0 == "crate":
        base, rest = module[:1], segs[1:]
    elif s0 == "self":
        base, rest = module, segs[1:]
    elif s0 == "super":
        base, k = module, 0
        while k < len(segs) and segs[k] == "super":
            base, k = base[:-1], k + 1
        rest = segs[k:]
    else:
        info = db.info(module)
        if info is not None and s0 in info.defs:
            base, rest = module, segs
        else:
            return "::".join(segs)
    return "::".join(tuple(base) + tuple(rest))


@dataclass
class Resolved:
    abs: str
    atoms: frozenset
    imp: Import | None  # None: a definition or an external glob


def resolve(db, module, name, depth=0):
    info = db.info(module)
    if info is None or depth > 4:
        return []
    chain = db.chain_atoms(module)
    if name in info.imports:
        return [Resolved(abs_path(i.segs, module, db),
                         frozenset(cfg_atoms(i.unit.pf, i.unit.s, i.unit.body) | chain), i)
                for i in info.imports[name]]
    if name in info.defs:
        return [Resolved("::".join(module + (name,)), frozenset(chain), None)]
    out = []
    for g in info.globs:
        target = abs_path(g.segs, module, db)
        tmod = tuple(target.split("::"))
        if tmod[0] in db.crates:
            out += resolve(db, tmod, name, depth + 1)
        else:
            out.append(Resolved(target + "::" + name, frozenset(chain), None))
    return out


def canonical(db, path, roots, depth=0):
    """A path under a split root, followed through the split's own imports to what it names."""
    if depth > 6 or not under(path, roots):
        return path
    parts = tuple(path.split("::"))
    if len(parts) < 2 or db.info(parts[:-1]) is None:
        return path
    rs = resolve(db, parts[:-1], parts[-1])
    if len(rs) == 1 and rs[0].abs != path:
        return canonical(db, rs[0].abs, roots, depth + 1)
    return path


def under(path, roots):
    return any(path == r or path.startswith(r + "::") for r in roots)


def reach(vis, module, db):
    """The module a visibility reaches, as a tuple; () is everywhere."""
    if not vis or vis == "pub(self)":
        return module
    if vis == "pub":
        return ()
    if vis == "pub(crate)":
        return module[:1]
    if vis == "pub(super)":
        return module[:-1]
    m = re.match(r"^pub\(in (.+)\)$", vis)
    if m:
        return tuple(abs_path(tuple(m.group(1).replace(" ", "").split("::")), module,
                              db).split("::"))
    return ()


def within(a, b):
    return tuple(a[:len(b)]) == tuple(b)


def eff_reach(vis, module, db):
    """The effective reach of an item of `module` with visibility `vis`: the narrowest of its
    own reach and that of every enclosing module's declaration."""
    out = reach(vis, module, db)
    for k in range(2, len(module) + 1):
        parent = db.info(module[:k - 1])
        d = parent.decls.get(module[k - 1]) if parent else None
        if d is not None:
            r = reach(d.vis, module[:k - 1], db)
            if len(r) > len(out):
                out = r
    return out


# ------------------------------------------------------------------------------------------
# rustfmt fallback
# ------------------------------------------------------------------------------------------


class Formatter:
    def __init__(self, root, config_path):
        self.root, self.config_path = root, config_path
        self.calls, self.seconds, self.failed = 0, 0.0, None
        self._cache = {}

    def key(self, pf, u, frames):
        """The unit's key after de-indentation and rustfmt at the nesting `frames`."""
        text = pf.unit_text(u)
        wrap = [("impl __W {" if f.kind == "impl" else "mod __w {") for f in frames]
        src = "".join(w + "\n" for w in wrap) + text + "\n" + "}\n" * len(wrap)
        if src in self._cache:
            return self._cache[src]
        cmd = ["rustfmt", "--edition", "2024", "--emit", "stdout"]
        if self.config_path:
            cmd += ["--config-path", self.config_path]
        t0 = time.monotonic()
        try:
            r = subprocess.run(cmd, input=src, cwd=self.root, capture_output=True, text=True,
                               check=False)
        except FileNotFoundError:
            self.failed = "rustfmt is not installed"
            return None
        self.calls += 1
        self.seconds += time.monotonic() - t0
        if r.returncode != 0:
            self._cache[src] = None
            return None
        toks = lex(r.stdout)
        toks = toks[3 * len(wrap):len(toks) - len(wrap)]
        strs = [norm_tok(t) for t in toks]
        key = tuple(strip_vis(norm_commas(strs))[0])
        self._cache[src] = key
        return key


# ------------------------------------------------------------------------------------------
# The check
# ------------------------------------------------------------------------------------------


class Report:
    def __init__(self):
        self.sections = {}
        self.failures = []

    def add(self, section, line):
        self.sections.setdefault(section, []).append(line)

    def fail(self, line):
        self.failures.append(line)


ITEM_KINDS_FREE = ("use", "moddecl")


class Check:
    def __init__(self, repo, rev, rewrites, allow_pub, report):
        self.repo, self.rev, self.rewrites = repo, rev, rewrites
        self.allow_pub, self.r = set(allow_pub), report
        self.parent = rev + "^"
        self.old, self.new = {}, {}  # path -> ParsedFile
        self.pairs = []  # (old path or None, new path or None)
        self.nonrs = []
        self.changed = []

    # -- loading --

    def load(self):
        out = self.repo.git("show", "--name-status", "-M", "--format=", self.rev)
        for line in out.splitlines():
            if not line.strip():
                continue
            parts = line.split("\t")
            st = parts[0][0]
            if st == "R":
                o, n = parts[1], parts[2]
            elif st == "C":
                o, n = None, parts[2]
            elif st == "D":
                o, n = parts[1], None
            elif st == "A":
                o, n = None, parts[1]
            else:
                o = n = parts[1]
            self.changed += [p for p in (o, n) if p]
            # A side that is not Rust source is not a destination (or source) of items.
            for p in (o, n):
                if p and not p.endswith(".rs") and p not in self.nonrs:
                    self.nonrs.append(p)
            o = o if o and o.endswith(".rs") else None
            n = n if n and n.endswith(".rs") else None
            if o is None and n is None:
                continue
            self.pairs.append((o, n))
        self.olddb = ModuleDB(self.repo, self.parent, self.old)
        self.newdb = ModuleDB(self.repo, self.rev, self.new)
        self.path_declaring, self.included = {}, {}
        for rev in (self.parent, self.rev):
            self._scan(rev)
        for o, n in self.pairs:
            for path, side, store in ((o, self.parent, self.old), (n, self.rev, self.new)):
                if path is None:
                    continue
                src = self.repo.show(side, path)
                try:
                    store[path] = ParsedFile(path, "old" if store is self.old else "new", src)
                except LexError as e:
                    raise UsageError(f"{path} ({side}): {e}") from e
        for db, store in ((self.olddb, self.old), (self.newdb, self.new)):
            for pf in store.values():
                db.module_of(pf.path)  # registers the crate
            declaring = {pf.path for pf in store.values()
                         if any(d.path_attr and not d.inline for d in pf.decls)}
            declaring |= self.path_declaring[db.rev]
            db.register_path_attrs(declaring)
            for pf in store.values():
                pf.module = db.module_of(pf.path)
        for o, n in self.pairs:
            if o is not None:
                pf = self.old[o]
                pf.apply_rewrites([r for r in self.rewrites if r.applies(o, n)])
                pf.compute_keys()
            if n is not None:
                self.new[n].compute_keys()

    def _scan(self, rev):
        """Files named by `include!`, `include_str!`, `include_bytes!` or a `#[path]` that is
        not a `.rs` file, and the files that declare a `#[path]` module, in tree `rev`."""
        r = subprocess.run(["git", "grep", "-n", "-I", "-E",
                            r'include(_str|_bytes)?!\s*\(|#\[\s*path\s*=', rev, "--", "*.rs"],
                           cwd=self.repo.root, capture_output=True, text=True, check=False)
        if r.returncode not in (0, 1):
            raise UsageError(f"git grep: {r.stderr.strip()}")
        declaring = set()
        for line in r.stdout.splitlines():
            _, path, _, text = line.split(":", 3)
            here = path.rsplit("/", 1)[0] if "/" in path else ""
            for m in re.finditer(r'(include(?:_str|_bytes)?)!\s*\(\s*"([^"]+)"', text):
                target = _normpath(f"{here}/{m.group(2)}" if here else m.group(2))
                self.included.setdefault(target, (f"{m.group(1)}!", path))
            m = re.search(r'#\[\s*path\s*=\s*"([^"]+)"', text)
            if m:
                declaring.add(path)
                if not m.group(1).endswith(".rs"):
                    target = _normpath(f"{here}/{m.group(1)}" if here else m.group(1))
                    self.included.setdefault(target, ("#[path]", path))
        self.path_declaring[rev] = declaring

    # -- alignment and matching --

    def align(self):
        for o, n in self.pairs:
            if o is None or n is None:
                continue
            a, b = self.old[o].units, self.new[n].units
            sm = difflib.SequenceMatcher(None, [u.key for u in a], [u.key for u in b],
                                         autojunk=False)
            for blk in sm.get_matching_blocks():
                for k in range(blk.size):
                    ua, ub = a[blk.a + k], b[blk.b + k]
                    ua.partner, ub.partner = ub, ua
                    ua.how = ub.how = "retained"

    def match(self):
        removed = [u for pf in self.old.values() for u in pf.units if u.partner is None]
        added = [u for p in sorted(self.new) for u in self.new[p].units if u.partner is None]
        pool = {}
        for u in removed:
            if u.kind not in ITEM_KINDS_FREE:
                pool.setdefault(u.key, []).append(u)
        last = {}
        for u in added:
            if u.kind in ITEM_KINDS_FREE:
                continue
            cands = [c for c in pool.get(u.key, []) if c.partner is None]
            if not cands:
                continue
            # Several equal items (a `const T` in two test modules): prefer the same module,
            # then the same visibility, then source order.
            pick = min(cands, key=lambda c: (c.module != u.module, c.vis != u.vis,
                                             c.idx <= last.get((u.pf.path, c.pf.path), -1),
                                             c.pf.path, c.idx))
            pick.partner, u.partner = u, pick
            pick.how = u.how = "moved"
            last[(u.pf.path, pick.pf.path)] = pick.idx

    def fallback(self, fmt):
        removed = [u for pf in self.old.values() for u in pf.units
                   if u.partner is None and u.kind not in ITEM_KINDS_FREE]
        added = [u for p in sorted(self.new) for u in self.new[p].units
                 if u.partner is None and u.kind not in ITEM_KINDS_FREE + ("inner_doc",)]
        for u in added:
            cands = [c for c in removed if c.partner is None and c.kind == u.kind
                     and c.key[0] == u.key[0]
                     and (c.name == u.name if (c.name or u.name)
                          else c.key[1][:8] == u.key[1][:8])]
            if not cands:
                continue
            mine = fmt.key(u.pf, u, u.frames)
            for c in cands[:4]:
                theirs = fmt.key(c.pf, c, u.frames)
                if theirs is not None and theirs in (u.key[1], mine):
                    c.partner, u.partner = u, c
                    c.how = u.how = "rustfmt"
                    self.r.add("rustfmt fallback", f"{u.where()} {u.label()} (from {c.where()})")
                    break

    # -- rules --

    def split_roots(self):
        """Files whose moved items all go to modules at or below their own module."""
        self.roots, self.root_of = set(), {}
        for pf in self.old.values():
            moved = [u for u in pf.units if u.partner is not None and u.partner.pf.path != pf.path
                     or (u.partner is not None and u.partner.module != u.module)]
            if not moved:
                continue
            if all(within(u.partner.module, pf.module) for u in moved):
                self.roots.add("::".join(pf.module))
                self.root_of[pf.path] = pf.module
        self.root_strs = self.roots

    def ceiling(self, old_unit, new_unit):
        if old_unit is not None and old_unit.pf.path in self.root_of:
            return self.root_of[old_unit.pf.path]
        for root in self.root_of.values():
            if new_unit is not None and within(new_unit.module, root) and \
                    new_unit.pf.path not in self.root_of:
                return root
        m = new_unit.module if new_unit is not None else old_unit.module
        return m[:1]

    def check_units(self):
        for pf in self.old.values():
            others = {u.partner.pf.path for u in pf.units
                      if u.partner is not None and u.partner.pf.path != pf.path}
            renamed_whole = len(others) == 1 and all(u.partner is not None for u in pf.units) \
                and pf.path not in self.new
            if pf.has_macros and others and not renamed_whole:
                self.r.fail(f"{pf.path}: `macro_rules!` or `#[macro_use]` in a split source "
                            "(textual macro scope makes item order meaningful); not checked")
            for u in pf.units:
                if u.partner is not None:
                    continue
                if u.kind == "use":
                    continue
                if u.kind == "moddecl":
                    continue
                if u.kind == "inner_doc":
                    self.r.add("module docs", f"removed {u.where()}: "
                               + _short(pf.toks[u.body].text))
                    continue
                self.r.fail(f"removed {u.label()} at {u.where()}-{u.eline}: no destination "
                            "has it" + self._near(u, self.new))
        for path in sorted(self.new):
            pf = self.new[path]
            for u in pf.units:
                if u.partner is not None:
                    continue
                if u.kind in ITEM_KINDS_FREE:
                    continue
                if u.kind == "inner_doc":
                    self.r.add("module docs", f"added {u.where()}: "
                               + _short(pf.toks[u.body].text))
                    continue
                self.r.fail(f"added {u.label()} at {u.where()}-{u.eline}: not moved from "
                            "anywhere" + self._near(u, self.old))

    def _near(self, u, store):
        """A hint: the unmatched item of the other side with the same name."""
        for pf in store.values():
            for c in pf.units:
                if c.partner is None and c.kind == u.kind and c.name and c.name == u.name:
                    if c.key[0] != u.key[0]:
                        return (f"; {c.where()} has {c.label()} (a different `impl` block)")
                    return f"; {c.where()} differs: " + _first_diff(u, c)
        return ""

    def check_order(self):
        for path in sorted(self.new):
            pf = self.new[path]
            seen = {}
            for u in pf.units:
                p = u.partner
                if p is None or u.kind in ITEM_KINDS_FREE:
                    continue
                prev = seen.get(p.pf.path)
                if prev is not None and p.idx < prev.partner.idx:
                    self.r.fail(f"order: {u.label()} at {u.where()} comes after "
                                f"{prev.label()} at {prev.where()}, but precedes it in "
                                f"{p.pf.path} ({p.where()} before {prev.partner.where()})")
                if prev is None or p.idx > prev.partner.idx:
                    seen[p.pf.path] = u
            # The block map: runs of consecutive source items.
            run = None
            for u in pf.units + [None]:
                p = u.partner if u is not None else None
                if u is not None and (p is None or u.kind in ITEM_KINDS_FREE
                                      or (u.how == "retained" and p.pf.path == path)):
                    continue
                if run and u is not None and p.pf is run[0].partner.pf and \
                        self._next(run[-1].partner, p):
                    run.append(u)
                    continue
                if run:
                    a, b = run[0], run[-1]
                    note = " (rustfmt fallback)" if any(x.how == "rustfmt" for x in run) else ""
                    self.r.add("block map",
                               f"{a.partner.pf.path}:{a.partner.line}-{b.partner.eline} -> "
                               f"{path}:{a.line}-{b.eline} ({len(run)} items){note}")
                run = [u] if u is not None else None

    def _next(self, a, b):
        units = a.pf.units
        for k in range(a.idx + 1, len(units)):
            if units[k] is b:
                return True
            if units[k].kind not in ITEM_KINDS_FREE:
                return False
        return False

    def check_headers(self):
        for path in sorted(self.new):
            pf = self.new[path]
            for f in pf.frames:
                if f.kind != "impl":
                    continue
                members = [u for u in pf.units if u.impl is f]
                if not members or any(u.how == "retained" for u in members):
                    continue
                srcs = sorted({f"{u.partner.pf.path}:{u.partner.impl.line}"
                               for u in members if u.partner is not None
                               and u.partner.impl is not None})
                still = any(of.key == f.key and any(u.impl is of and u.how == "retained"
                                                    for u in opf.units)
                            for opf in self.old.values() for of in opf.frames)
                self.r.add("impl headers",
                           f"{path}:{f.line} `{pf.header_text(f)}` "
                           f"{'repeated' if still else 'moved'} (from {', '.join(srcs)})")

    def check_visibility(self):
        for path in sorted(self.new):
            for u in self.new[path].units:
                p = u.partner
                if p is None or u.kind in ITEM_KINDS_FREE:
                    continue
                old = {k: (v, n) for k, v, n in p.vis}
                new = {k: (v, n) for k, v, n in u.vis}
                for k in sorted(set(old) | set(new)):
                    ov, on = old.get(k, ("", None))
                    nv, nn = new.get(k, ("", None))
                    if ov == nv:
                        continue
                    name = nn or on or u.name or "?"
                    line = u.pf.toks[u.s].line
                    oreach = reach(ov, p.module, self.olddb)
                    oreach = tuple(fwd("::".join(oreach), self.rewrites,
                                       (p.pf.path, u.pf.path)).split("::")) if oreach else ()
                    nreach = reach(nv, u.module, self.newdb)
                    ceil = self.ceiling(p, u)
                    ok = within(nreach, oreach) or within(nreach, ceil) or name in self.allow_pub
                    verdict = "" if ok else (
                        f"  WIDER than `{'::'.join(ceil)}` (pass --allow-pub {name} if meant)")
                    self.r.add("visibility", f"{path}:{line} {name}: `{ov or 'private'}` -> "
                               f"`{nv or 'private'}`{verdict}")
                    if not ok:
                        self.r.fail(f"visibility of {name} at {path}:{line} widened to `{nv}`, "
                                    f"beyond `{'::'.join(ceil)}`")

    def check_paths(self):
        """`self::`/`super::` (and cross-crate `crate::`) paths in code whose module changed."""
        for path in sorted(self.new):
            for u in self.new[path].units:
                p = u.partner
                if p is None or u.kind == "use" or p.module == u.module:
                    continue
                t = p.pf.toks
                cross = p.module[0] != u.module[0]
                for k in range(p.s, p.e):
                    x = t[k].text
                    if x not in ("self", "super") and not (cross and x == "crate"):
                        continue
                    if k + 1 >= p.e or t[k + 1].text != "::" or p.pf.touched[k] or \
                            (k > 0 and t[k - 1].text == "::"):
                        continue
                    segs, j = [], k
                    while j < p.e and t[j].kind == "ident":
                        segs.append(t[j].text)
                        if j + 1 < p.e and t[j + 1].text == "::":
                            j += 2
                        else:
                            break
                    a = fwd(abs_path(segs, p.module, self.olddb), self.rewrites,
                            (p.pf.path, u.pf.path))
                    b = abs_path(segs, u.module, self.newdb)
                    if a != b:
                        self.r.fail(f"path `{'::'.join(segs)}` in {u.label()} "
                                    f"({p.pf.path}:{t[k].line} -> {u.where()}) named `{a}` and "
                                    f"now names `{b}`; declare a rewrite or keep the module")

    def check_imports(self):
        scopes = {}
        for path in sorted(self.new):
            for u in self.new[path].units:
                scopes.setdefault((path, u.inner), []).append(u)
        for (path, inner), units in scopes.items():
            pf = self.new[path]
            module = pf.module + inner
            sources = []
            for u in units:
                if u.partner is not None and u.partner.module not in sources:
                    sources.append(u.partner.module)
            if not sources and self.olddb.info(module) is not None:
                sources.append(module)
            for u in units:
                if u.kind != "use":
                    continue
                vis = u.vis[0][1] if u.vis else ""
                if u.how == "retained" and u.partner.module == module:
                    ov = u.partner.vis[0][1] if u.partner.vis else ""
                    if ov != vis:
                        old = eff_reach(ov, u.partner.module, self.olddb)
                        old = tuple(fwd("::".join(old), self.rewrites, (path,)).split("::")) \
                            if old else ()
                        for imp in parse_use(u):
                            shown = "::".join(imp.segs) + ("::*" if imp.glob else "")
                            self.r.add("visibility", f"{path}:{imp.line} `{vis or 'private'} use "
                                       f"{shown}` (was `{ov or 'private'}`, in place)")
                            self._reexport(f"{path}:{imp.line}", shown, vis, False, module, u,
                                           old, quiet=True)
                    continue
                atoms_new = cfg_atoms(pf, u.s, u.body) | self.newdb.chain_atoms(module)
                for imp in parse_use(u):
                    self._import(path, module, sources, imp, vis, atoms_new, u)

    def _import(self, path, module, sources, imp, vis, atoms_new, u):
        where = f"{path}:{imp.line}"
        shown = "::".join(imp.segs) + ("::*" if imp.glob else "")
        if not imp.glob and imp.segs and imp.name != imp.segs[-1]:
            shown += f" as {imp.name}"
        pd = abs_path(imp.segs, module, self.newdb)
        pd_c = pd if imp.glob else canonical(self.newdb, pd, self.roots)
        intra = under(pd, self.roots)
        files = (path,)
        if imp.glob:
            for s in sources:
                info = self.olddb.info(s)
                for g in (info.globs if info else []):
                    gabs = abs_path(g.segs, s, self.olddb)
                    old = fwd(gabs, self.rewrites, (g.unit.pf.path, path))
                    # By the commit's moves (`use super::*` of a test module whose parent moved
                    # to another crate); by a rewrite only where it names that same place.
                    if self.expect(gabs) == pd or (old == pd and self.expect(gabs) in (gabs, pd)):
                        self._reexport(where, shown, vis, intra, module, u,
                                       self._source_vis(g, s, path))
                        return
            whole = self._moved_module_glob(pd, module)
            if whole is not None:
                om, oreach = whole
                self.r.add("intra-split imports",
                           f"{where} `use {shown}` (glob of the moved module `{'::'.join(om)}`, "
                           "declared here)")
                self._reexport(where, shown, vis, False, module, u, oreach)
                return
            if intra:
                self.r.add("intra-split imports", f"{where} `use {shown}` (glob in the split)")
                self._reexport(where, shown, vis, True, module, u)
                return
            self.r.fail(f"{where}: `use {shown}` is a glob no scope of its items had")
            return
        cands = []
        for s in sources:
            for rs in resolve(self.olddb, s, imp.name):
                fp = (rs.imp.unit.pf.path,) if rs.imp else ()
                c = fwd(canonical(self.olddb, rs.abs, self.roots), self.rewrites, fp + files)
                cands.append((c, rs, s))
                if rs.imp is not None:
                    segs = _rewrite_segs(rs.imp.segs, self.rewrites, fp + files)
                    if segs != rs.imp.segs:
                        cands.append((abs_path(segs, module, self.newdb), rs, s))
        for c, rs, s in cands:
            if c in (pd, pd_c) and set(atoms_new) >= set(rs.atoms):
                if intra:
                    self.r.add("intra-split imports",
                               f"{where} `use {shown}` -> `{pd_c}` (as in the source)")
                old = self._source_vis(rs.imp, s, path) if rs.imp is not None else None
                self._reexport(where, shown, vis, intra, module, u, old)
                return
        if under(pd_c, self.roots):
            olds = [c for c, _, _ in cands]
            if olds and not any(under(c, self.roots) for c in olds):
                self.r.fail(f"{where}: `use {shown}` names `{pd_c}` in the split, where its "
                            f"items had `{olds[0]}`")
                return
            self.r.add("intra-split imports", f"{where} `use {shown}` -> `{pd_c}`")
            self._reexport(where, shown, vis, True, module, u)
            return
        if cands:
            same = [c for c, _, _ in cands if c in (pd, pd_c)]
            if same:
                self.r.fail(f"{where}: `use {shown}` drops a `cfg` its source import had "
                            f"({sorted(cands[0][1].atoms)} -> {sorted(atoms_new)})")
            else:
                self.r.fail(f"{where}: `use {shown}` imports `{imp.name}` from `{pd_c}`; the "
                            f"scope its items came from had `{cands[0][0]}`")
        else:
            self.r.fail(f"{where}: `use {shown}`: no scope its items came from imports "
                        f"`{imp.name}`")

    def _moved_module_glob(self, pd, module):
        """A glob of a module that moved whole (its file renamed: `zeta::query` ->
        `kappa::ast`), written in the module that now declares it (`pub use ast::*` at the root
        of `kappa`): (the old module, the reach its items had there, in the new tree), or None.
        Its items reach no further through the glob than a `pub` item of the old module did."""
        segs = tuple(pd.split("::"))
        if segs[:-1] != tuple(module):
            return None
        olds = [o for o, n in self.pairs if o is not None and n is not None
                and self.new[n].module == segs and self.old[o].module != segs]
        if len(olds) != 1:
            return None
        om = self.old[olds[0]].module
        if self.expect("::".join(om)) != pd:
            return None
        info = self.newdb.info(tuple(module))
        if info is None or segs[-1] not in info.decls:
            return None
        oreach = eff_reach("pub", om, self.olddb)
        if oreach:
            oreach = tuple(self.expect("::".join(oreach)).split("::"))
        return om, oreach

    def _source_vis(self, imp, scope, path):
        """The reach of the source scope's own import `imp`, in the new tree; None when `imp`
        belongs to another module (it was reached through a glob)."""
        if imp.unit.module != scope:
            return None
        ov = imp.unit.vis[0][1] if imp.unit.vis else ""
        oreach = eff_reach(ov, scope, self.olddb)
        if not oreach:
            return ()
        return tuple(fwd("::".join(oreach), self.rewrites, (imp.unit.pf.path, path)).split("::"))

    def _reexport(self, where, shown, vis, intra, module, u, old=None, quiet=False):
        """A visible `use` passes the ceiling, or is the same re-export its source scope had
        (`old`: that import's effective reach) at the same or a narrower effective reach (the
        visibility of every enclosing module counts)."""
        if not vis:
            return
        note = "" if intra else "  (not a split path)"
        nreach = eff_reach(vis, module, self.newdb)
        kept = old is not None and within(nreach, old)
        if kept and not intra:
            note += "  (as in the source)"
        if not quiet:
            self.r.add("visibility", f"{where} `{vis} use {shown}`{note}")
        if not intra and not kept and not within(nreach, self.ceiling(None, u)) \
                and shown.split("::")[-1].split(" as ")[-1] not in self.allow_pub:
            self.r.fail(f"{where}: `{vis} use {shown}` re-exports beyond the ceiling")

    def check_modules(self):
        old = {}
        for pf in self.old.values():
            for d in pf.decls:
                old.setdefault(d.module, d)
        new_mods = set()
        for path in sorted(self.new):
            for d in self.new[path].decls:
                new_mods.add(d.module)
        for path in sorted(self.new):
            for d in self.new[path].decls:
                mod = "::".join(d.module)
                od = None
                for m, cand in old.items():
                    if fwd("::".join(m), self.rewrites, (cand.pf.path, path)) == mod:
                        od = cand
                        break
                if od is None:
                    od = self.olddb.info(d.module[:-1]).decls.get(d.name) \
                        if self.olddb.info(d.module[:-1]) else None
                if od is None:
                    gone = [c for m, c in old.items() if c.name == d.name and m not in new_mods]
                    od = gone[0] if len(gone) == 1 else None
                if od is None:
                    if d.attrs:
                        self.r.fail(f"{path}:{d.line}: `mod {d.name}` replaces no module but "
                                    f"carries {' '.join(d.attrs)}")
                    self.r.add("modules", f"{path}:{d.line} new `{d.vis + ' ' if d.vis else ''}"
                               f"mod {d.name}` ({'inline' if d.inline else 'file'})")
                    if d.vis:
                        ceil = self.ceiling(None, _DeclUnit(d))
                        ok = within(eff_reach(d.vis, d.module[:-1], self.newdb), ceil) or \
                            d.name in self.allow_pub
                        self.r.add("visibility", f"{path}:{d.line} new `{d.vis} mod {d.name}`"
                                   + ("" if ok else f"  WIDER than `{'::'.join(ceil)}` (pass "
                                      f"--allow-pub {d.name} if meant)"))
                        if not ok:
                            self.r.fail(f"{path}:{d.line}: new `{d.vis} mod {d.name}` is visible "
                                        f"beyond `{'::'.join(ceil)}`")
                    continue
                if od.attrs != d.attrs:
                    self.r.fail(f"{path}:{d.line}: `mod {d.name}` has {list(d.attrs) or 'no'} "
                                f"attributes; the module it replaces ({od.pf.path}:{od.line}) "
                                f"had {list(od.attrs) or 'none'}")
                if od.vis != d.vis:
                    self.r.add("visibility", f"{path}:{d.line} mod {d.name}: "
                               f"`{od.vis or 'private'}` -> `{d.vis or 'private'}`")
                    ceil = self.ceiling(None, _DeclUnit(d))
                    if not within(reach(d.vis, d.module[:-1], self.newdb), ceil) and \
                            not within(reach(d.vis, d.module[:-1], self.newdb),
                                       reach(od.vis, od.module[:-1], self.olddb)) and \
                            d.name not in self.allow_pub:
                        self.r.fail(f"{path}:{d.line}: `mod {d.name}` widened to `{d.vis}`")
                if od.inline != d.inline or od.pf.path != path or od.module != d.module:
                    self.r.add("modules", f"{path}:{d.line} `mod {d.name}` "
                               f"({'inline' if d.inline else 'file'}) replaces "
                               f"{od.pf.path}:{od.line} ({'inline' if od.inline else 'file'})")
        new_by_mod = {"::".join(d.module) for pf in self.new.values() for d in pf.decls}
        for m, d in old.items():
            if d.inline:
                continue
            target = fwd("::".join(m), self.rewrites, (d.pf.path,))
            if target in new_by_mod:
                continue
            segs = tuple(target.split("::"))
            f = self.olddb.file_of(m)
            if len(segs) == 1:
                # The module became a crate of its own (Phase 29b M4, `rizzdb-seed`): accepted
                # only when its file was renamed to that crate's root, `src/lib.rs`.
                if self.newdb.find_crate(segs[0]) and any(
                        o == f and n == self.newdb.crates[segs[0]] + "/lib.rs"
                        for o, n in self.pairs):
                    continue
                # Or its file was renamed to a module of that crate that is declared (Phase 29b
                # item 7: `rizzdb_core::query` -> `rizzdb_query::ast`, re-exported by the crate's
                # root), and the old parent keeps no name for it (no `pub use kappa as child`).
                parent = self.newdb.info(m[:-1])
                kept = parent is not None and (d.name in parent.imports or
                                               d.name in parent.defs or
                                               d.name in parent.decls)
                if not kept and any(
                        o == f and n is not None and self.new[n].module[0] == segs[0]
                        and "::".join(self.new[n].module) in new_by_mod
                        for o, n in self.pairs):
                    continue
                self.r.fail(f"{d.pf.path}:{d.line}: `mod {d.name}` removed; its file is not "
                            f"the root of `{segs[0]}`")
                continue
            info = self.newdb.info(segs[:-1])
            if info is not None and d.name in info.decls:
                continue
            renamed = [n for o, n in self.pairs if o == f and n is not None
                       and "::".join(self.new[n].module) in new_by_mod]
            if renamed:
                continue
            stays = f is not None and f in self.repo.files(self.rev)
            self.r.fail(f"{d.pf.path}:{d.line}: `mod {d.name}` removed"
                        + (f" but {f} stays" if stays else "") + "; nothing declares it now")

    # -- rules added after the `ultra` review of items 1-3 --

    def check_rewrites(self):
        """A rewrite's old prefix names a crate or module of the old tree (`crate::`, `self::`
        and `super::` in the files its glob selects), its new prefix the place in the new tree
        where items of that module went."""
        for r in self.rewrites:
            places = []
            if r.absolute:
                if self.olddb.find_crate(r.old_segs[0]):
                    places.append((tuple(r.old_segs), None))
            else:
                for o, n in self.pairs:
                    if o is not None and r.applies(o, n):
                        mod = tuple(abs_path(tuple(r.old_segs), self.old[o].module,
                                             self.olddb).split("::"))
                        places.append((mod, n))
            olds = [(m, n) for m, n in places if self.olddb.info(m) is not None]
            if not olds:
                if places or r.absolute:
                    self.r.fail(f"rewrite '{r.raw}': `{r.old}` names no module or crate of the "
                                "old tree")
                continue
            ok = False
            for mod, n in olds:
                if r.new_segs[0] in ("crate", "self", "super"):
                    news = [self.new[n].module] if n is not None else \
                        [self.new[x].module for _, x in self.pairs if x is not None
                         and r.applies(None, x)]
                    targets = [tuple(abs_path(tuple(r.new_segs), m, self.newdb).split("::"))
                               for m in news]
                else:
                    self.newdb.find_crate(r.new_segs[0])
                    targets = [tuple(r.new_segs)]
                defs = self.olddb.info(mod).defs
                for t in targets:
                    info = self.newdb.info(t)
                    if info is not None and defs & info.defs:
                        ok = True
                    elif info is not None:
                        # The target re-exports a moved item (`kappa`, whose root has `pub use
                        # ast::*` for the module `zeta::query` that became `kappa::ast`).
                        ok = ok or any(
                            self.expect("::".join(mod + (name,))) != "::".join(mod + (name,))
                            and (self.expect("::".join(mod + (name,))), "def")
                            in self.newdb.resolve_def(t, name) for name in sorted(defs))
            if not ok:
                self.r.fail(f"rewrite '{r.raw}': `{r.new}` is not where the items of "
                            f"`{'::'.join(olds[0][0])}` went")

    def check_rewrite_uses(self):
        for r in self.rewrites:
            if r.uses + r.resolved == 0:
                self.r.fail(f"rewrite '{r.raw}' applied 0 times")

    def check_nonrs(self):
        """Files that are not Rust source: configuration fails; `Cargo.toml` changes listed;
        a changed file that an `include!` names fails."""
        config = re.compile(r"(^|/)(\.cargo/config(\.toml)?|rust-toolchain(\.toml)?|"
                            r"\.?rustfmt\.toml)$")
        for path in sorted(set(self.changed)):
            if config.search(path):
                self.r.fail(f"{path}: cargo or toolchain configuration changed")
            if path in self.included:
                how, by = self.included[path]
                self.r.fail(f"{path} is named by `{how}` ({by}); its change is not checked")
        roots = (_toml(self.repo.show(self.parent, "Cargo.toml")),
                 _toml(self.repo.show(self.rev, "Cargo.toml")))
        for path in sorted(set(self.nonrs)):
            if path.rsplit("/", 1)[-1] == "Cargo.toml":
                old, new = self.repo.show(self.parent, path), self.repo.show(self.rev, path)
                for line in cargo_changes(old, new):
                    self.r.add("Cargo.toml changes", f"{path}: {line}")
                if old is not None and new is not None:
                    for line in cargo_codegen_changes(old, new, roots[0], roots[1]):
                        self.r.fail(f"{path}: {line} changes how code compiles; not a move")
        self._check_crossing(roots)

    def _check_crossing(self, roots):
        """A file moved into another package: the packages agree on `edition` (and, for a
        package the commit creates, on the other keys that change how code compiles)."""
        done = set()
        for o, n in self.pairs:
            if o is None or n is None:
                continue
            mo, mn = manifest_of(self.repo, self.parent, o), manifest_of(self.repo, self.rev, n)
            if mo is None or mn is None or (mo, mn) in done:
                continue
            done.add((mo, mn))
            created = self.repo.show(self.parent, mn) is None
            if mo == mn and not created:
                continue
            keys = CODEGEN_KEYS[:4] if created else (("package", "edition"),)
            for line in cargo_codegen_changes(self.repo.show(self.parent, mo),
                                              self.repo.show(self.rev, mn), roots[0], roots[1],
                                              keys):
                self.r.fail(f"{o} -> {n}: {mo} and {mn} differ, {line}; the moved code "
                            "compiles differently")

    def check_reachable(self):
        """Every destination file is reachable from a crate root through `mod` lines."""
        reach = {}
        for path in sorted(self.new):
            pf = self.new[path]
            if not any(u.kind != "comment" for u in pf.units):
                continue
            name, srcdir, mod = crate_of(self.repo, self.rev, path)
            root = crate_root(path, srcdir, mod) if "/" in name else None
            if root is None:
                root = self.newdb.file_of((name,))
            if root is None:
                continue
            if root not in reach:
                reach[root] = self.newdb.reachable(root)
            if path not in reach[root]:
                self.r.fail(f"{path} is not reachable from a crate root through `mod` lines "
                            f"({root}); its items left the build")

    def check_cfg(self):
        """Each matched item keeps its module within a file and its effective `cfg` (the
        attributes of every `mod` line and inline module on its path)."""
        for path in sorted(self.new):
            for u in self.new[path].units:
                p = u.partner
                if p is None or u.kind in ITEM_KINDS_FREE + ("comment", "inner_doc"):
                    continue
                if u.how == "retained" and p.inner != u.inner:
                    self.r.fail(f"{u.label()} at {u.where()} changes module "
                                f"(`{'::'.join(p.module)}` -> `{'::'.join(u.module)}`): a `mod` "
                                "line moved over it")
                a = self.olddb.chain_atoms(p.module)
                b = self.newdb.chain_atoms(u.module)
                if a != b:
                    self.r.fail(f"{u.label()} at {u.where()}: effective cfg {sorted(a)} -> "
                                f"{sorted(b)} (from {p.where()})")

    def check_exchanged(self):
        """The old absolute path of a moved item must not name another item now."""
        for path in sorted(self.new):
            for u in self.new[path].units:
                p = u.partner
                if p is None or u.impl is not None or not u.name or \
                        u.kind not in DEF_KINDS | {"union"} or p.module == u.module:
                    continue
                old = fwd("::".join(p.module + (p.name,)), self.rewrites, (p.pf.path, path))
                new = "::".join(u.module + (u.name,))
                segs = tuple(old.split("::"))
                if old == new or len(segs) < 2 or self.newdb.info(segs[:1]) is None:
                    continue
                defs = {x for x, how in self.newdb.resolve_path(segs[:1], segs[1:])
                        if how == "def"}
                if defs and new not in defs:
                    self.r.fail(f"{u.where()}: the old path `{old}` of {u.label()} (now "
                                f"`{new}`) names a different item: two items exchanged places")

    def moves(self):
        """The commit's own moves, by old definition path (no rewrite applied): a moved item
        (`zeta::query::Query` -> `kappa::ast::Query`) and a moved file's module (`zeta::query`
        -> `kappa::ast`)."""
        if getattr(self, "_moves", None) is None:
            out = {}
            for path in sorted(self.new):
                for u in self.new[path].units:
                    p = u.partner
                    if p is not None and u.impl is None and u.name and p.module != u.module:
                        out.setdefault("::".join(p.module + (p.name,)),
                                       "::".join(u.module + (u.name,)))
                        # The items a moved macro invocation makes move with it
                        # (`thread_local!`'s statics).
                        if u.kind == "macro":
                            for n in sorted(_macro_made(p.pf, p) or ()):
                                out.setdefault("::".join(p.module + (n,)),
                                               "::".join(u.module + (n,)))
            for o, n in self.pairs:
                if o is not None and n is not None and self.old[o].module != self.new[n].module:
                    out.setdefault("::".join(self.old[o].module), "::".join(self.new[n].module))
            self._moves = out
        return self._moves

    def expect(self, path):
        """Where the old definition `path` is in the new tree: where the commit moved it (or
        the module holding it), else at its old path. A rewrite never moves an item: it only
        spells the path to where the item went."""
        moves = self.moves()
        segs = path.split("::")
        for k in range(len(segs), 0, -1):
            hit = moves.get("::".join(segs[:k]))
            if hit is not None:
                return "::".join([hit, *segs[k:]])
        return path

    def _defs_at(self, db, segs, module):
        """The definitions a path written in `module` names, followed through imports and
        re-exports (globs included) of the workspace; empty when not resolved there."""
        a = abs_path(tuple(segs), module, db).split("::")
        if len(a) < 2 or db.info((a[0],)) is None:
            return set()
        return {(x, how) for x, how in db.resolve_path((a[0],), tuple(a[1:]))
                if how in ("def", "unresolved")}

    def check_rewrite_items(self):
        """Each application of a rewrite to a path in code (`OLD::X` -> `NEW::X`) is accepted
        per item: `NEW::X` names, through the new tree's imports and re-exports, the item that
        `OLD::X` named, where the commit moved it; and `OLD::X`, if it still resolves in the new
        tree, names that item too (a prefix rewrite must not redirect an item that did not
        move). `use` lines are checked by the import and rebinding rules."""
        for pf in self.old.values():
            t = pf.toks
            for i, r in pf.applied:
                u = next((x for x in pf.units if x.s <= i < x.e), None)
                if u is None or u.partner is None or u.kind == "use":
                    continue
                if t[i].kind in COMMENT_KINDS:
                    continue
                n = len(r.old_segs)
                for rest in _rewritten_rests(pf, i + 2 * n):
                    self._check_rewrite_item(r, u, rest)

    def _check_rewrite_item(self, r, u, rest):
        old = tuple(r.old_segs) + tuple(rest)
        new = tuple(r.new_segs) + tuple(rest)
        a = self._defs_at(self.olddb, old, u.module)
        if not a:
            return
        want = {(self.expect(x), how) for x, how in a}
        b = self._defs_at(self.newdb, new, u.partner.module)
        where = f"{u.partner.where()}: rewrite '{r.raw}' in {u.partner.label()}"

        def show(xs):
            x, how = min(xs)
            if how == "unresolved":
                why = self.newdb.unresolved.get(x) or self.olddb.unresolved.get(x, "?")
                return f"`{x}` (unresolved: {why})"
            return f"`{x}`" + (f" (and {len(xs) - 1} more)" if len(xs) > 1 else "")

        if b != want or any(how == "unresolved" for _, how in b):
            now = "it did not move" if want == a else f"now {show(want)}"
            if b == want:
                now = "the same place, but it cannot be resolved without a compiler"
            self.r.fail(f"{where}: `{'::'.join(new)}` names " + (show(b) if b else "nothing")
                        + f"; `{'::'.join(old)}` named {show(a)} ({now})")
            return
        still = self._defs_at(self.newdb, old, u.partner.module)
        if still and still != want:
            self.r.fail(f"{where}: `{'::'.join(old)}` still names {show(still)}; the "
                        f"rewrite redirects it to {show(b)}")

    def moved_map(self):
        out = {}
        for path in sorted(self.new):
            for u in self.new[path].units:
                p = u.partner
                if p is not None and u.impl is None and u.name and p.module != u.module:
                    old = fwd("::".join(p.module + (p.name,)), self.rewrites, (p.pf.path, path))
                    out.setdefault(old, "::".join(u.module + (u.name,)))
        for o, n in self.pairs:
            if o is not None and n is not None and self.old[o].module != self.new[n].module:
                old = fwd("::".join(self.old[o].module), self.rewrites, (o, n))
                out.setdefault(old, "::".join(self.new[n].module))
        return out

    def _map_old(self, path, mmap, files, crate=None):
        p = fwd(path, self.rewrites, files) if path else path
        if crate and (p == "crate" or p.startswith("crate::")):  # `rizzdb_column::=crate::m::`
            p = crate + p[len("crate"):]
        segs = p.split("::")
        for k in range(len(segs), 0, -1):
            hit = mmap.get("::".join(segs[:k]))
            if hit is not None:
                return "::".join([hit, *segs[k:]])
        return p

    def check_bindings(self):
        """Rebinding: every path head a matched item uses resolves, in its new scope, to what
        it resolved to in its old scope (explicit imports and definitions before globs)."""
        mmap = self.moved_map()
        seen_headers = set()
        for path in sorted(self.new):
            for u in self.new[path].units:
                p = u.partner
                if p is None or u.kind in ITEM_KINDS_FREE + ("comment", "inner_doc",
                                                             "inner_attr"):
                    continue
                files = (p.pf.path, path)
                done, in_header = set(), set()
                f = p.impl
                if f is not None and u.impl is not None:
                    # The names of the `impl` block's header (its type and trait): a member moved
                    # to the textually equal header of another `Guard` is another block.
                    key = (p.pf.path, f.s, path, u.impl.s)
                    if key not in seen_headers:
                        seen_headers.add(key)
                        for segs in _heads_in(p.pf, f.s, f.b, bound=_generics(p.pf, f.s, f.b)):
                            a = self.olddb.resolve_path(p.module, segs)
                            b = self.newdb.resolve_path(u.module, segs)
                            msg = self._compare(a, b, mmap, files, segs, u.module[0])
                            if msg:
                                self.r.fail(f"{u.where()}: `{'::'.join(segs)}` in the header "
                                            f"`{p.pf.header_text(f)}` of {u.label()} {msg}")
                        # `impl super::Guard`: a header path from `self`, `super` or `crate`
                        # must name the same type at the new place.
                        for segs in _rel_paths(p.pf, f.s, f.b):
                            a = self.expect(abs_path(segs, p.module, self.olddb))
                            b = abs_path(segs, u.module, self.newdb)
                            if a != b:
                                self.r.fail(f"{u.where()}: `{'::'.join(segs)}` in the header "
                                            f"`{p.pf.header_text(f)}` of {u.label()} named "
                                            f"`{a}` and now names `{b}`")
                    # Paths the header check compared already; a body path with the same head
                    # (`m::helper()` beside `impl m::Tr`) is compared on its own.
                    in_header = set(_heads_in(p.pf, f.s, f.b, bound=_generics(p.pf, f.s, f.b)))
                bound = _generics(p.pf, p.s, p.e) if p.kind == "impl" else ()
                for segs in _heads_in(p.pf, p.s, p.e, p.kind == "enum", bound):
                    if segs[0] in done or segs in in_header:
                        continue
                    a = self.olddb.resolve_path(p.module, segs)
                    b = self.newdb.resolve_path(u.module, segs)
                    msg = self._compare(a, b, mmap, files, segs, u.module[0])
                    if msg:
                        done.add(segs[0])
                        self.r.fail(f"{u.where()}: `{'::'.join(segs)}` in {u.label()} {msg}")

    def _compare(self, a, b, mmap, files, segs, crate):
        # An old definition is expected where the commit moved it, or at its old path; the new
        # side's paths are definitions too (re-exports followed), so a rewritten import that
        # reaches the moved item through a re-export (`kappa::Query`, the root's `pub use
        # ast::*`) is the same item, and one that redirects an item that did not move is not.
        ad = {self.expect(x) for x, how in a if how == "def"}
        ag = {self.expect(x) for x, how in a if how == "glob"}
        bd = {x for x, how in b if how == "def"}
        bg = {x for x, how in b if how == "glob"}
        au = {self.expect(x) for x, how in a if how == "unresolved"}
        bu = {x for x, how in b if how == "unresolved"}
        if au or bu:
            # Fail closed: a name that cannot be resolved without a compiler (a `cfg`-gated
            # binding, a module-level macro invocation) passes only where the same place stops
            # the resolution on both sides (a module that moved whole, an unchanged one).
            if au == bu and ad == bd and ag == bg:
                return None
            if bu:
                return (f"cannot be resolved in its new scope: {self.newdb.unresolved[_one(bu)]}"
                        + (f" (it resolved to `{_one(ad | au)}`)" if ad or au else ""))
            return f"cannot be resolved in its old scope: {self.olddb.unresolved[_one(au)]}"
        const = " (a constant pattern becomes a binding)" if \
            re.fullmatch(r"[A-Z][A-Z0-9_]*", segs[-1]) and len(segs) == 1 else ""
        if ad:
            if bd:
                return None if ad == bd else \
                    f"resolved to `{_one(ad)}` and now to `{_one(bd)}`"
            if bg:
                return f"resolved to `{_one(ad)}` and now only through the glob `use {_one(bg)}::*`"
            return f"resolved to `{_one(ad)}` and now not at all{const}"
        if ag:
            if bd:
                names = {g + "::" + "::".join(segs) for g in ag}
                return None if bd <= names else \
                    f"resolved through the glob `use {_one(ag)}::*` and now to `{_one(bd)}`"
            if bg:
                return None if bg == ag else \
                    f"resolved through `use {_one(ag)}::*` and now through `use {_one(bg)}::*`"
            if _outside_glob_ok(segs, ag):
                return None
            return f"resolved through the glob `use {_one(ag)}::*` and now not at all"
        if bd:
            return ("did not resolve in its old scope (a local, the prelude or a generic) and "
                    f"now resolves to `{_one(bd)}`")
        return None

    def run(self, fmt):
        self.load()
        self.align()
        self.match()
        self.fallback(fmt)
        # After matching: it maps old items by the commit's moves, which need the partners.
        self._moves = None
        self.check_rewrites()
        self.split_roots()
        self.check_units()
        self.check_order()
        self.check_headers()
        self.check_visibility()
        self.check_paths()
        self.check_imports()
        self.check_modules()
        self.check_reachable()
        self.check_cfg()
        self.check_exchanged()
        self.check_bindings()
        self.check_rewrite_items()
        self.check_nonrs()
        self.check_rewrite_uses()
        if fmt.failed:
            self.r.fail(fmt.failed)


class _DeclUnit:
    def __init__(self, d):
        self.module = d.module[:-1]
        self.pf = d.pf


def _rewritten_rests(pf, j):
    """The path tails after a rewritten prefix at token `j`: `X::y` gives [(X, y)]; a brace
    group (`{other, v}`, a block's own `use` in code) gives each of its leaves; a glob, `self`
    and an alias's new name are not leaves."""
    t = pf.toks
    if j < len(t) and t[j].text == "{":
        out, k, end = [], j + 1, pf.match.get(j, j)
        while k < end:
            seg, m = [], k
            while m < end and t[m].kind == "ident" and t[m].text != "as":
                seg.append(t[m].text)
                if t[m + 1].text == "::" and m + 2 < end:
                    if t[m + 2].text == "{":
                        out += [tuple(seg) + x for x in _rewritten_rests(pf, m + 2)]
                        m = pf.match.get(m + 2, m + 2) + 1
                        seg = None
                        break
                    m += 2
                else:
                    m += 1
                    break
            if seg and seg != ["self"]:
                out.append(tuple(seg))
            while m < end and t[m].text != ",":
                m = pf.match[m] + 1 if t[m].text in ("{", "(", "[") else m + 1
            k = m + 1
        return out
    rest = []
    while j < len(t) and t[j].kind == "ident":
        rest.append(t[j].text)
        if j + 2 < len(t) and t[j + 1].text == "::" and t[j + 2].kind == "ident":
            j += 2
        else:
            break
    return [tuple(rest)] if rest else []


def _rel_paths(pf, s, e):
    """The paths starting with `self`, `super` or `crate` in the tokens [s, e)."""
    t, out, k = pf.toks, [], s
    while k < e:
        if t[k].text in ("self", "super", "crate") and k + 1 < e and t[k + 1].text == "::" and \
                (k == s or t[k - 1].text != "::"):
            segs, j = [], k
            while j < e and t[j].kind == "ident":
                segs.append(t[j].text)
                if j + 1 < e and t[j + 1].text == "::":
                    j += 2
                else:
                    break
            out.append(tuple(segs))
            k = j + 1
            continue
        k += 1
    return out


def _one(paths):
    paths = sorted(paths)
    return paths[0] + (f" (and {len(paths) - 1} more)" if len(paths) > 1 else "")


PRIMITIVES = {"bool", "char", "str", "u8", "u16", "u32", "u64", "u128", "usize", "i8", "i16",
              "i32", "i64", "i128", "isize", "f32", "f64"}
PRELUDE = {"Copy", "Send", "Sized", "Sync", "Unpin", "Drop", "Fn", "FnMut", "FnOnce", "drop",
           "Box", "ToOwned", "Clone", "PartialEq", "PartialOrd", "Eq", "Ord", "AsRef", "AsMut",
           "Into", "From", "Default", "Iterator", "Extend", "IntoIterator", "DoubleEndedIterator",
           "ExactSizeIterator", "Option", "Some", "None", "Result", "Ok", "Err", "String",
           "ToString", "Vec", "TryFrom", "TryInto", "FromIterator", "Debug", "Hash"}


def _outside_glob_ok(segs, globs):
    """A name that resolved only through a glob of a module outside the workspace (`use
    std::sync::atomic::*`) and resolves to nothing the script reads in its new scope, where
    that is the prelude, a primitive type or an extern crate: a path head in lower case
    (`std::`, `u32::MAX`; a glob that supplied a module of that name beside the extern crate
    would be an ambiguity error), a primitive, or a prelude name, except `Result` beside a glob
    of a module that has a `Result` of its own (`std::io::*`, `std::fmt::*`)."""
    head = segs[0]
    if head in PRIMITIVES or (len(segs) > 1 and head[:1].islower()):
        return True
    if head in PRELUDE:
        return head != "Result" or all(g in ("std::result", "core::result") for g in globs)
    return False


HEAD_SKIP_PREV = {".", "::", "fn", "struct", "enum", "union", "trait", "type", "mod",
                  "macro_rules", "use"}
BINDERS = ("let", "mut", "ref", "for", "fn", "struct", "enum", "union", "const", "static",
           "type", "trait", "mod")


def _binds(t, k, e):
    """Whether the keyword at `k` makes the identifier after it a name the unit binds: `let x`,
    `mut x` and `ref x` in a pattern (not `&mut T`, `*mut T`, `*const T`), `for x in`, an item
    name (`fn f`, `const C`); not `let Guard(x)` (a path pattern) nor the type after `for` in an
    `impl Trait for Type` header."""
    x = t[k].text
    if x not in BINDERS or k + 1 >= e or t[k + 1].kind != "ident" or t[k + 1].text in KEYWORDS:
        return False
    prev = t[k - 1].text if k > 0 else ""
    if x in ("mut", "ref", "const", "static") and prev in ("&", "*", "&&"):
        return False
    if x == "mut" and k > 1 and t[k - 1].kind == "lifetime" and t[k - 2].text in ("&", "&&"):
        return False  # `&'a mut T`
    if x in ("let", "mut", "ref") and k + 2 < e and t[k + 2].text in ("(", "{", "::"):
        return False
    if x == "for":
        depth, j = 0, k + 1
        while j < e:
            y = t[j].text
            if y in ("(", "[", "<"):
                depth += 1
            elif y in (")", "]", ">"):
                depth -= 1
            elif depth <= 0 and y in ("{", ";"):
                return False
            elif depth <= 0 and y == "in":
                return True
            j += 1
        return False
    return True


def _generics(pf, s, e):
    """The type and const parameters an `impl<...>` header between `s` and `e` declares."""
    t, out = pf.toks, set()
    k = next((i for i in range(s, e) if t[i].text == "impl"), None)
    if k is None or k + 1 >= e or t[k + 1].text != "<":
        return out
    depth, j = 0, k + 1
    while j < e:
        y = t[j].text
        if y == "<":
            depth += 1
        elif y == ">" and t[j - 1].text != "-":
            depth -= 1
            if depth == 0:
                break
        elif depth == 1 and t[j].kind == "ident" and t[j - 1].text in ("<", ",", "const") \
                and y not in KEYWORDS:
            out.add(y)
        j += 1
    return out


def _heads(u):
    """The path heads of a unit, from its old tokens: `a::b::c` paths (not after `.` or `::`),
    bare names written in upper case (types, constants, variants), and bare names called as
    functions; not inside attributes or `use` statements, not names the unit binds itself
    (`let`, nested items, parameters), not keywords, and not tokens a rewrite changed."""
    return _heads_in(u.pf, u.s, u.e, u.kind == "enum")


def _heads_in(pf, s, e, is_enum=False, bound=()):
    """The path heads of the tokens `s`..`e` of `pf` (a unit, or an `impl` block's header)."""
    t = pf.toks
    bound = set(bound)
    for k in range(s, e - 1):
        x = t[k].text
        if _binds(t, k, e):
            bound.add(t[k + 1].text)
        if t[k].kind == "ident" and t[k + 1].text == ":" and x[:1].islower():
            bound.add(x)
        if x == "use" and k > s:  # a block's own `use`: its names are local to the unit
            j = k + 1
            while j < e - 1 and t[j].text != ";":
                if t[j].kind == "ident" and (t[j + 1].text in (",", "}", ";") or
                                             t[j - 1].text == "as"):
                    bound.add(t[j].text)
                j += 1
    if is_enum:  # the variants it declares
        b = next((i for i in range(s, e) if t[i].text == "{"), None)
        depth = 0
        for i in range(b or e, pf.match.get(b, e) if b is not None else e):
            x = t[i].text
            if x in ("{", "(", "["):
                depth += 1
            elif x in ("}", ")", "]"):
                depth -= 1
            elif depth == 1 and t[i].kind == "ident" and i + 1 < e and \
                    t[i + 1].text in ("(", "{", ",", "=", "}"):
                bound.add(x)
    out, k = [], s
    while k < e:
        tk = t[k]
        if tk.text == "#" and k + 1 < e and t[k + 1].text in ("[", "!"):
            j = k + 1 if t[k + 1].text == "[" else k + 2
            k = pf.match.get(j, j) + 1
            continue
        if tk.text == "use" and tk.kind == "ident":
            while k < e and t[k].text != ";":
                k = pf.match[k] + 1 if t[k].text in ("{", "(", "[") else k + 1
            continue
        if tk.kind != "ident" or tk.text in KEYWORDS or tk.text in bound or \
                pf.touched[k] or tk.text.startswith("r#") or tk.text == "_" or \
                (k > s and t[k - 1].text in HEAD_SKIP_PREV) or \
                (k > s and _binds(t, k - 1, e)) or \
                (k > s and t[k - 1].kind == "lifetime"):
            k += 1
            continue
        nxt = t[k + 1].text if k + 1 < e else ""
        if nxt == "!":
            k += 1
            continue
        if nxt == "::":
            segs, j = [tk.text], k
            while j + 2 < e and t[j + 1].text == "::" and t[j + 2].kind == "ident":
                segs.append(t[j + 2].text)
                j += 2
            out.append(tuple(segs))
            k = j + 1
            continue
        if tk.text[:1].isupper() or nxt == "(":
            out.append((tk.text,))
        k += 1
    seen, uniq = set(), []
    for x in out:
        if x not in seen:
            seen.add(x)
            uniq.append(x)
    return uniq


def cargo_changes(old, new):
    """Lines naming the `[features]`, dependency, `[lib]`, `[[bin]]`, `[[test]]` and
    `[workspace]` entries of a `Cargo.toml` that changed."""
    def load(text):
        if text is None:
            return {}
        try:
            return tomllib.loads(text)
        except tomllib.TOMLDecodeError as e:
            return {"(unparsed)": str(e)}

    a, b = load(old), load(new)
    out = []

    def cmp(label, x, y):
        for key in sorted(set(x) | set(y)):
            if x.get(key) != y.get(key):
                out.append(f"[{label}] {key}: {x.get(key, '(none)')} -> {y.get(key, '(none)')}")

    sections = ["features", "dependencies", "dev-dependencies", "build-dependencies", "lib"]
    for sec in sections:
        cmp(sec, a.get(sec, {}), b.get(sec, {}))
    for sec in ("bin", "test", "bench", "example"):
        cmp(f"[{sec}]", {t.get("name", "?"): t for t in a.get(sec, [])},
            {t.get("name", "?"): t for t in b.get(sec, [])})
    ta, tb = a.get("target", {}), b.get("target", {})
    for tgt in sorted(set(ta) | set(tb)):
        for sec in ("dependencies", "dev-dependencies", "build-dependencies"):
            cmp(f"target.{tgt}.{sec}", ta.get(tgt, {}).get(sec, {}), tb.get(tgt, {}).get(sec, {}))
    wa, wb = a.get("workspace", {}), b.get("workspace", {})
    cmp("workspace", {k: v for k, v in wa.items() if k != "dependencies"},
        {k: v for k, v in wb.items() if k != "dependencies"})
    cmp("workspace.dependencies", wa.get("dependencies", {}), wb.get("dependencies", {}))
    if "(unparsed)" in a or "(unparsed)" in b:
        out.append("not parsed: " + (a.get("(unparsed)") or b.get("(unparsed)")))
    return out


CODEGEN_KEYS = (("package", "edition"), ("package", "rust-version"), ("package", "build"),
                ("lints",), ("profile",), ("workspace", "package", "edition"),
                ("workspace", "package", "rust-version"), ("workspace", "lints"))


def _toml(text):
    if text is None:
        return None
    try:
        return tomllib.loads(text)
    except tomllib.TOMLDecodeError:
        return {}


def _effective(m, root, path):
    """The value of `path` in the manifest `m`, a `workspace = true` taken from `root`'s
    `[workspace.package]` (or `[workspace.lints]`)."""
    x = m
    for k in path:
        x = x.get(k) if isinstance(x, dict) else None
    if isinstance(x, dict) and x.get("workspace") is True and len(path) <= 2:
        w = (root or {}).get("workspace", {})
        x = w.get("lints") if path == ("lints",) else w.get("package", {}).get(path[-1])
    return x


def cargo_codegen_changes(old, new, root_old=None, root_new=None, keys=CODEGEN_KEYS):
    """The changed `Cargo.toml` keys that change how code compiles, which a move may not
    touch: `package.edition`, `package.rust-version`, `package.build`, `[lints]`,
    `[profile.*]` and their `[workspace.package]` and `[workspace.lints]` counterparts;
    inherited values (`edition.workspace = true`) compared by what they inherit."""
    a, b = _toml(old) or {}, _toml(new) or {}
    out = []
    for path in keys:
        x, y = _effective(a, root_old, path), _effective(b, root_new, path)
        if x != y:
            out.append(f"{'.'.join(path)}: {x if x is not None else '(none)'} -> "
                       f"{y if y is not None else '(none)'}")
    return out


def manifest_of(repo, rev, path):
    """The `Cargo.toml` of the package a file belongs to in tree `rev` (nearest above it)."""
    files = repo.files(rev)
    parts = path.split("/")[:-1]
    while True:
        m = "/".join(parts + ["Cargo.toml"])
        if m in files:
            return m
        if not parts:
            return None
        parts = parts[:-1]


def _rewrite_segs(segs, rewrites, paths):
    p = "::".join(segs) + "::"
    for r in sorted(rewrites, key=lambda r: -len(r.old_segs)):
        if r.applies(*paths) and p.startswith(r.old):
            r.resolved += 1
            return tuple((r.new + p[len(r.old):])[:-2].split("::"))
    return segs


def _normpath(p):
    out = []
    for part in p.split("/"):
        if part == "..":
            out.pop()
        elif part not in (".", ""):
            out.append(part)
    return "/".join(out)


def _short(s, n=90):
    s = s.replace("\n", " ")
    return s if len(s) <= n else s[:n - 3] + "..."


def _first_diff(a, b):
    x, y = a.key[1], b.key[1]
    for k in range(min(len(x), len(y))):
        if x[k] != y[k]:
            lo, hi = max(0, k - 3), k + 4
            return (f"`{_short(' '.join(x[lo:hi]), 60)}` vs "
                    f"`{_short(' '.join(y[lo:hi]), 60)}`")
    return f"{len(x)} vs {len(y)} tokens"


# ------------------------------------------------------------------------------------------
# Main
# ------------------------------------------------------------------------------------------


def trailer_rewrites(repo, rev, key="Move-Rewrites"):
    out = repo.git("log", "-1", f"--format=%(trailers:key={key},valueonly)", rev)
    raws = []
    for line in out.splitlines():
        raws += [x for x in re.split(r"[,\s]+", line.strip()) if x]
    return raws


def main(argv=None):
    ap = argparse.ArgumentParser(description="Decide whether a commit is a move "
                                 "(Phase 29b spec, 'Move discipline').")
    ap.add_argument("rev")
    ap.add_argument("--rewrite", action="append", default=[],
                    help="OLD::=NEW::[@GLOB]; must also be in the Move-Rewrites: trailer")
    ap.add_argument("--allow-pub", action="append", default=[], metavar="NAME")
    args = ap.parse_args(argv)
    t0 = time.monotonic()
    try:
        root = subprocess.run(["git", "rev-parse", "--show-toplevel"], capture_output=True,
                              text=True, check=True).stdout.strip()
        repo = Repo(root)
        rev = repo.git("rev-parse", "--verify", args.rev + "^{commit}").strip()
        parents = repo.git("rev-list", "--parents", "-n", "1", rev).split()[1:]
        if len(parents) != 1:
            raise UsageError("a move is a commit with exactly one parent")
        recorded = trailer_rewrites(repo, rev)
        allowed = trailer_rewrites(repo, rev, "Move-Allow-Pub")
        rewrites = [Rewrite(x) for x in recorded]
        extra = [Rewrite(x) for x in args.rewrite if x not in recorded]
    except UsageError as e:
        print(f"check-move: {e}", file=sys.stderr)
        return 2
    except subprocess.CalledProcessError:
        print("check-move: not in a git repository", file=sys.stderr)
        return 2
    report = Report()
    subject = repo.git("log", "-1", "--format=%s", rev).strip()
    print(f"check-move: {rev[:12]} {subject}")
    for r in extra:
        report.fail(f"rewrite '{r.raw}' is not recorded in the Move-Rewrites: trailer")
    for name in allowed:
        print(f"allow-pub (trailer): {name}")
    for name in args.allow_pub:
        if name not in allowed:  # a dry run: the allowance must be recorded in the commit
            print(f"allow-pub (command line, NOT in the trailer): {name}")
            report.fail(f"allow-pub '{name}' is not recorded in the Move-Allow-Pub: trailer")
    config = None
    for name in ("rustfmt.toml", ".rustfmt.toml"):
        if name in repo.files(rev):
            config = root
    fmt = Formatter(root, config)
    check = Check(repo, rev, rewrites + extra, args.allow_pub + allowed, report)
    try:
        check.run(fmt)
    except UsageError as e:
        print(f"check-move: {e}", file=sys.stderr)
        return 2
    for r in rewrites + extra:
        how = "trailer" if r in rewrites else "command line, NOT in the trailer"
        print(f"rewrite ({how}): {r.raw}: {r.uses} in the text, {r.resolved} resolved paths")
    srcs = sorted({u.pf.path for pf in check.old.values() for u in pf.units
                   if u.partner is None or u.partner.pf.path != pf.path})
    dsts = sorted({u.pf.path for pf in check.new.values() for u in pf.units
                   if u.partner is None or u.partner.pf.path != pf.path})
    print(f"sources: {', '.join(srcs) or '-'}")
    print(f"destinations: {', '.join(dsts) or '-'}")
    if check.roots:
        print(f"split roots: {', '.join(sorted(check.roots))}")
    for section in ("block map", "rustfmt fallback", "impl headers", "visibility",
                    "intra-split imports", "modules", "module docs", "Cargo.toml changes"):
        lines = report.sections.get(section, [])
        print(f"== {section} ({len(lines)})")
        for line in lines:
            print(f"  {line}")
    if check.nonrs:
        print(f"== non-.rs files ({len(check.nonrs)})")
        sys.stdout.flush()
        print(repo.git("show", "--format=", "-M", rev, "--", *sorted(set(check.nonrs))))
    if fmt.calls:
        print(f"rustfmt fallback: {fmt.calls} runs, {fmt.seconds:.1f} s")
    elapsed = time.monotonic() - t0
    if report.failures:
        print(f"== differences ({len(report.failures)})")
        for line in report.failures:
            print(f"  {line}")
        print(f"check-move: NOT A MOVE ({len(report.failures)} differences, {elapsed:.1f} s)")
        return 1
    if check.nonrs:
        n = len(set(check.nonrs))
        print(f"check-move: MOVE (.rs only); {n} other files to read ({elapsed:.1f} s)")
        return 0
    print(f"check-move: MOVE ({elapsed:.1f} s)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
