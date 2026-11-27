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
keywords taken out (they are compared on their own) and a `,` before `)`, `]` or `}` removed.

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

Limits (what the script cannot see; the reviewer reads these by eye):
- It is not a compiler. Name resolution is approximate: globs are followed through modules of
  the workspace only (not through re-exports outside the split), the 2018 rule "a local item
  shadows an extern crate" is checked only for items defined in the same module, macro-
  generated items and `include!` are invisible, and `#[path]` is honoured only on `mod` lines
  of the changed files. A name collision through a glob or a missing import is left to the
  compiler.
- Names reached through a glob (`use super::*` in a new child file) are not checked one by
  one: the glob itself is checked and printed. A constant used as a match pattern that is no
  longer in scope becomes a binding (seen in the rehearsal: `REP_RETIRED_PROJECTION =>`); the
  script does not see it, rustc warns (unreachable pattern, unused variable) and the per-push
  `clippy -D warnings` stops it.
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
  item or field name, the type for a tuple-struct field.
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
            vis = " ".join(x.text for x in t[body:e])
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
                    new = r.comment_re.sub(r.new, new)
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


def norm_commas(strs):
    out = []
    for k, x in enumerate(strs):
        if x == ",":
            j = k + 1
            while j < len(strs) and strs[j].startswith(("//", "/*")):
                j += 1
            if j < len(strs) and strs[j] in (")", "]", "}"):
                continue
        out.append(x)
    return out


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
            if u.kind == "use":
                for imp in parse_use(u):
                    if imp.glob:
                        info.globs.append(imp)
                    else:
                        info.imports.setdefault(imp.name, []).append(imp)
            elif u.name and u.kind in DEF_KINDS | {"union", "moddecl"}:
                info.defs.add(u.name)
        for d in pf.decls:
            if d.inner == inner:
                info.decls[d.name] = d
                info.defs.add(d.name)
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
            if not any(p and p.endswith(".rs") for p in (o, n)):
                self.nonrs += [p for p in (o, n) if p]
                continue
            self.pairs.append((o, n))
        self.olddb = ModuleDB(self.repo, self.parent, self.old)
        self.newdb = ModuleDB(self.repo, self.rev, self.new)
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
            for pf in store.values():
                for d in pf.decls:
                    if d.path_attr and not d.inline:
                        base = pf.path.rsplit("/", 1)[0]
                        target = _normpath(base + "/" + d.path_attr)
                        mod = db.module_of(pf.path) + d.inner + (d.name,)
                        db.path_map[target] = mod
            for pf in store.values():
                pf.module = db.module_of(pf.path)
        for o, n in self.pairs:
            if o is not None:
                pf = self.old[o]
                pf.apply_rewrites([r for r in self.rewrites if r.applies(o, n)])
                pf.compute_keys()
            if n is not None:
                self.new[n].compute_keys()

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
                if u.how == "retained" and u.partner.module == module:
                    continue
                vis = u.vis[0][1] if u.vis else ""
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
                    old = fwd(abs_path(g.segs, s, self.olddb), self.rewrites,
                              (g.unit.pf.path, path))
                    if old == pd:
                        self._reexport(where, shown, vis, intra, module, u,
                                       self._source_vis(g, s, path))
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

    def _source_vis(self, imp, scope, path):
        """The reach of the source scope's own import `imp`, in the new tree; None when `imp`
        belongs to another module (it was reached through a glob)."""
        if imp.unit.module != scope:
            return None
        ov = imp.unit.vis[0][1] if imp.unit.vis else ""
        oreach = reach(ov, scope, self.olddb)
        if not oreach:
            return ()
        return tuple(fwd("::".join(oreach), self.rewrites, (imp.unit.pf.path, path)).split("::"))

    def _reexport(self, where, shown, vis, intra, module, u, old=None):
        """A visible `use` passes the ceiling, or is the same re-export its source scope had
        (`old`: that import's reach) at the same or a narrower reach."""
        if not vis:
            return
        note = "" if intra else "  (not a split path)"
        nreach = reach(vis, module, self.newdb)
        kept = old is not None and within(nreach, old)
        if kept and not intra:
            note += "  (as in the source)"
        self.r.add("visibility", f"{where} `{vis} use {shown}`{note}")
        if not intra and not kept and not within(nreach, self.ceiling(None, u)) \
                and shown.split("::")[-1] not in self.allow_pub:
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
            info = self.newdb.info(tuple(target.split("::"))[:-1])
            if info is not None and d.name in info.decls:
                continue
            f = self.olddb.file_of(m)
            if f is not None and f in self.repo.files(self.rev) and f not in self.old:
                self.r.fail(f"{d.pf.path}:{d.line}: `mod {d.name}` removed but {f} stays")

    def run(self, fmt):
        self.load()
        self.align()
        self.match()
        self.fallback(fmt)
        self.split_roots()
        self.check_units()
        self.check_order()
        self.check_headers()
        self.check_visibility()
        self.check_paths()
        self.check_imports()
        self.check_modules()
        if fmt.failed:
            self.r.fail(fmt.failed)


class _DeclUnit:
    def __init__(self, d):
        self.module = d.module[:-1]
        self.pf = d.pf


def _rewrite_segs(segs, rewrites, paths):
    p = "::".join(segs) + "::"
    for r in sorted(rewrites, key=lambda r: -len(r.old_segs)):
        if r.applies(*paths) and p.startswith(r.old):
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


def trailer_rewrites(repo, rev):
    out = repo.git("log", "-1", "--format=%(trailers:key=Move-Rewrites,valueonly)", rev)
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
    for r in rewrites:
        print(f"rewrite (trailer): {r.raw}")
    for r in extra:
        print(f"rewrite (command line, NOT in the trailer): {r.raw}")
        report.fail(f"rewrite '{r.raw}' is not recorded in the Move-Rewrites: trailer")
    config = None
    for name in ("rustfmt.toml", ".rustfmt.toml"):
        if name in repo.files(rev):
            config = root
    fmt = Formatter(root, config)
    check = Check(repo, rev, rewrites + extra, args.allow_pub, report)
    try:
        check.run(fmt)
    except UsageError as e:
        print(f"check-move: {e}", file=sys.stderr)
        return 2
    srcs = sorted({u.pf.path for pf in check.old.values() for u in pf.units
                   if u.partner is None or u.partner.pf.path != pf.path})
    dsts = sorted({u.pf.path for pf in check.new.values() for u in pf.units
                   if u.partner is None or u.partner.pf.path != pf.path})
    print(f"sources: {', '.join(srcs) or '-'}")
    print(f"destinations: {', '.join(dsts) or '-'}")
    if check.roots:
        print(f"split roots: {', '.join(sorted(check.roots))}")
    for section in ("block map", "rustfmt fallback", "impl headers", "visibility",
                    "intra-split imports", "modules", "module docs"):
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
    print(f"check-move: MOVE ({elapsed:.1f} s)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
