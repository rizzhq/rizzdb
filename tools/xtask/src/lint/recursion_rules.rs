//! AST, JSON, and expression recursion-budget lint rules (`docs/internals/sql-and-types.md`).
//!
//! Any recursive function (direct or intra-file mutually recursive) in untrusted AST, JSON, SQL,
//! or expression-evaluation modules must thread an explicit `DepthBudget` parameter, invoke a
//! `DepthBudget`-backed `with_depth` / `enter` / `try_enter` guard, or carry an explicit
//! `// recursion-bounded: <reason>` marker explaining why its call depth is statically bounded.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::ops::Range;

use crate::tokens::{Tok, direct, items, named, path_sep, test_only};

use super::{Source, marked};

struct FnInfo {
    name: String,
    line: usize,
    takes_self: bool,
    is_budgeted: bool,
    body: Range<usize>,
}

/// Scans `src` for non-test recursive functions (direct or intra-file mutually recursive) that do
/// not pass through a `DepthBudget` parameter or `DepthBudget` guard (`with_depth`, `try_enter`,
/// `enter`) on every cycle, and do not carry a `// recursion-bounded: <reason>` comment.
pub(crate) fn unbounded_recursion(src: &Source) -> BTreeSet<usize> {
    let t = &src.toks;
    let mut fns = Vec::new();
    collect_fns(t, src.all(), &mut fns);
    if fns.is_empty() {
        return BTreeSet::new();
    }

    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (idx, f) in fns.iter().enumerate() {
        by_name.entry(f.name.as_str()).or_default().push(idx);
    }

    // Build intra-file call graph over *unbudgeted* functions only: any cycle that passes through
    // a function with a `DepthBudget` parameter or guard (`with_depth`, `try_enter`, `enter`) is
    // bounded by that budget on every iteration.
    let mut adj: Vec<Vec<usize>> = vec![Vec::new(); fns.len()];
    for (idx, f) in fns.iter().enumerate() {
        if f.is_budgeted {
            continue;
        }
        let mut called = Vec::new();
        collect_called_names(t, f.body.clone(), &by_name, &mut called);
        for (name, is_method_call) in called {
            if let Some(targets) = by_name.get(name) {
                for &target in targets {
                    if fns[target].is_budgeted {
                        continue;
                    }
                    if is_method_call == fns[target].takes_self {
                        adj[idx].push(target);
                    }
                }
            }
        }
    }

    // A function has unbounded recursion if it can reach itself in >= 1 hop without passing
    // through any budgeted function.
    let mut recursive_unbudgeted = BTreeSet::new();
    for (start, f) in fns.iter().enumerate() {
        if f.is_budgeted {
            continue;
        }
        if can_reach(start, start, &adj) {
            recursive_unbudgeted.insert(f.line);
        }
    }

    recursive_unbudgeted
        .iter()
        .copied()
        .filter(|&line| !marked(src, line, "// recursion-bounded:", &recursive_unbudgeted))
        .collect()
}

fn can_reach(start: usize, goal: usize, adj: &[Vec<usize>]) -> bool {
    let mut visited = vec![false; adj.len()];
    let mut q = VecDeque::new();
    for &next in &adj[start] {
        if next == goal {
            return true;
        }
        if !visited[next] {
            visited[next] = true;
            q.push_back(next);
        }
    }
    while let Some(cur) = q.pop_front() {
        for &next in &adj[cur] {
            if next == goal {
                return true;
            }
            if !visited[next] {
                visited[next] = true;
                q.push_back(next);
            }
        }
    }
    false
}

fn collect_fns(t: &[Tok], range: Range<usize>, out: &mut Vec<FnInfo>) {
    for item in items(t, range) {
        if test_only(t, &item) {
            continue;
        }
        if let Some((name, name_idx)) = named(t, &item, "fn") {
            if let Some((params, body)) = fn_params_and_body(t, name_idx, item.body.end) {
                let takes_self = direct(t, params.clone())
                    .into_iter()
                    .take(4)
                    .any(|i| t[i].is_ident("self"));
                let has_budget_param = params.clone().any(|i| t[i].is_ident("DepthBudget"));
                let calls_budget_guard = body_has_budget_guard(t, body.clone());
                out.push(FnInfo {
                    name: name.to_owned(),
                    line: t[name_idx].line,
                    takes_self,
                    is_budgeted: has_budget_param || calls_budget_guard,
                    body: body.clone(),
                });
                // Also inspect nested helper `fn` items inside the body.
                collect_fns(t, body, out);
            }
            continue;
        }
        for i in direct(t, item.body) {
            if let Some(close) = t[i].opens('{') {
                collect_fns(t, i + 1..close, out);
            }
        }
    }
}

fn fn_params_and_body(
    t: &[Tok],
    name_idx: usize,
    item_end: usize,
) -> Option<(Range<usize>, Range<usize>)> {
    let mut j = name_idx + 1;
    // Skip optional generic parameter list `<...>`.
    if j < item_end && t[j].is_punct('<') {
        let mut depth = 0usize;
        while j < item_end {
            if t[j].is_punct('<') {
                depth += 1;
            } else if t[j].is_punct('>') {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    j += 1;
                    break;
                }
            }
            j += 1;
        }
    }
    if j >= item_end {
        return None;
    }
    let close_paren = t[j].opens('(')?;
    let params = (j + 1)..close_paren;
    let mut k = close_paren + 1;
    while k < item_end {
        if let Some(close_brace) = t[k].opens('{') {
            return Some((params, (k + 1)..close_brace));
        }
        if let Some(close) = t[k].close() {
            k = close + 1;
        } else {
            k += 1;
        }
    }
    None
}

fn body_has_budget_guard(t: &[Tok], range: Range<usize>) -> bool {
    let mut i = range.start;
    while i < range.end {
        // Skip nested `fn` item bodies so a nested helper's guard does not excuse the outer `fn`.
        if t[i].is_ident("fn") {
            let mut k = i + 1;
            while k < range.end {
                if let Some(close) = t[k].opens('{') {
                    i = close + 1;
                    break;
                }
                if t[k].is_punct(';') {
                    i = k + 1;
                    break;
                }
                k = t[k].close().unwrap_or(k) + 1;
            }
            continue;
        }
        if t[i].is_ident("DepthBudget") {
            return true;
        }
        if t[i].is_punct('.')
            && i + 2 < range.end
            && (t[i + 1].is_ident("with_depth")
                || t[i + 1].is_ident("try_enter")
                || t[i + 1].is_ident("enter"))
            && t[i + 2].opens('(').is_some()
        {
            return true;
        }
        i += 1;
    }
    false
}

fn collect_called_names<'a>(
    t: &'a [Tok],
    range: Range<usize>,
    known: &HashMap<&'a str, Vec<usize>>,
    out: &mut Vec<(&'a str, bool)>,
) {
    let mut i = range.start;
    while i < range.end {
        // Skip nested `fn` item definitions (they are analyzed as their own nodes).
        if t[i].is_ident("fn") {
            let mut k = i + 1;
            while k < range.end {
                if let Some(close) = t[k].opens('{') {
                    i = close + 1;
                    break;
                }
                if t[k].is_punct(';') {
                    i = k + 1;
                    break;
                }
                k = t[k].close().unwrap_or(k) + 1;
            }
            continue;
        }
        if let Some(id) = t[i].ident()
            && known.contains_key(id)
        {
            let next = i + 1;
            let has_call_paren = next < range.end && t[next].opens('(').is_some();
            let has_turbofish =
                next + 2 < range.end && path_sep(t, next) && t[next + 2].is_punct('<');
            let preceded_by_dot = i > range.start && t[i - 1].is_punct('.');
            let preceded_by_self_path =
                i >= range.start + 3 && t[i - 3].is_ident("Self") && path_sep(t, i - 2);
            let preceded_by_other_path =
                i >= range.start + 2 && path_sep(t, i - 2) && !preceded_by_self_path;

            if preceded_by_other_path {
                i += 1;
                continue;
            }

            if preceded_by_dot {
                // Skip delegation to a non-recursive wrapper field (`self.inner.method(...)`).
                let is_self_field_delegate =
                    i >= range.start + 4 && t[i - 4].is_ident("self") && t[i - 3].is_punct('.');
                if (has_call_paren || has_turbofish) && !is_self_field_delegate {
                    out.push((id, true));
                }
            } else if preceded_by_self_path {
                // `Self::method` can reference either a method or an associated function.
                out.push((id, true));
                out.push((id, false));
            } else if has_call_paren || has_turbofish {
                out.push((id, false));
            }
        }
        i += 1;
    }
}
