//! Multi-way `JoinPlan` construction, join ordering, explain, and hash-join opening.

use super::*;

/// A planned join of a statement's `FROM` tables, producing the columns of `read`.
#[derive(Clone, Debug)]
pub(crate) struct JoinPlan {
    pub(super) leaves: Vec<Leaf>,
    /// The leaf and its slot of each statement slot.
    pub(super) owner: Vec<(usize, usize)>,
    /// The join that adds each leaf after the first, in the statement's order.
    pub(super) joins: Vec<Join>,
    /// Whether every join is inner, so the order is free.
    pub(super) free: bool,
    /// The statement slots the output carries, ascending.
    pub(super) read: Vec<usize>,
    /// The first table's order (its slots) and the rows the window wants.
    pub(super) window: Option<(Vec<(usize, Order)>, usize)>,
}

impl JoinPlan {
    /// Plans `s`'s `FROM` and `WHERE`, producing the statement slots `read` (ascending);
    /// `window` is the statement's order (statement slots) and wanted rows when it sorts
    /// plain columns with a constant limit. `None` when a joined input is not a table or a
    /// join is a semi-join.
    pub(crate) fn new(
        s: &BoundSelect,
        read: &[usize],
        window: Option<(Vec<(usize, Order)>, usize)>,
    ) -> Option<Self> {
        let (first, qualifier) = Leaf::new(s.from.as_ref()?)?;
        let mut ns = BindScope::new(ScopeId(0));
        ns.push_item(Some(qualifier), first.schema()).ok()?;
        // Plan slots: each input's slots in a range of their own, semi-joined ones included.
        let mut owner: Vec<(usize, usize)> = (0..first.width()).map(|s| (0, s)).collect();
        // The plan slot of each statement slot.
        let mut stmt: Vec<usize> = (0..first.width()).collect();
        let mut leaves = vec![first];
        let mut joins = Vec::with_capacity(s.joins.len());
        for bj in &s.joins {
            let (leaf, qualifier) = Leaf::new(&bj.right)?;
            let width = stmt.len();
            let base = owner.len();
            let joined = ns
                .push_join(Some(qualifier), leaf.schema(), bj.natural, &bj.using)
                .ok()?;
            let at = |x: usize| if x < width { stmt[x] } else { base + x - width };
            let mut on = Vec::new();
            for &(l, r) in &joined.natural_pairs {
                let lhs = map_slots(&ns.entries[l].to_expr(0), &at);
                on.push(TypeCoercer::coerce_expr(TypedExpr::Cmp {
                    op: CmpOp::Eq,
                    lhs: Box::new(lhs),
                    rhs: Box::new(column(at(r), leaf.types[r - width])),
                }));
            }
            ns.close_join(bj.kind, &joined);
            if let Some(e) = &bj.on {
                let mut parts = Vec::new();
                conjuncts(e.clone(), &mut parts);
                on.extend(parts.iter().map(|c| map_slots(c, &at)));
            }
            let k = leaves.len();
            owner.extend((0..leaf.width()).map(|s| (k, s)));
            if !matches!(bj.kind, JoinKind::Semi | JoinKind::Anti) {
                stmt.extend(base..base + leaf.width());
            }
            joins.push(Join {
                kind: bj.kind,
                on,
                after: Vec::new(),
            });
            leaves.push(leaf);
        }
        if joins.is_empty() {
            return None;
        }
        let mut bases = Vec::with_capacity(leaves.len());
        let mut at = 0;
        for leaf in &leaves {
            bases.push(at);
            at += leaf.width();
        }
        let read: Vec<usize> = read.iter().map(|&x| stmt[x]).collect();
        let window = window.map(|(order, want)| {
            (
                order.iter().map(|&(x, o)| (stmt[x], o)).collect::<Vec<_>>(),
                want,
            )
        });
        let leaf_set = |e: &TypedExpr| {
            let mut s = Vec::new();
            slots(e, &mut s);
            let mut ls: Vec<usize> = s.iter().map(|&x| owner[x].0).collect();
            ls.sort_unstable();
            ls.dedup();
            ls
        };
        let local = |l: usize, e: &TypedExpr| map_slots(e, &|x| x - bases[l]);
        let last_left_nullable = joins
            .iter()
            .rposition(|j| matches!(j.kind, JoinKind::Right | JoinKind::Full));
        let leaf_nullable: Vec<bool> = (0..leaves.len())
            .map(|l| {
                (l > 0 && matches!(joins[l - 1].kind, JoinKind::Left | JoinKind::Full))
                    || last_left_nullable.is_some_and(|k| l <= k)
            })
            .collect();
        // `WHERE`: each conjunct runs where its columns first exist, never pushed below a join
        // that can NULL-supply any of its leaves, and volatile predicates never push below joins.
        let mut parts = Vec::new();
        if let Some(f) = &s.filter {
            conjuncts(f.clone(), &mut parts);
        }
        for c in parts {
            let c = map_slots(&c, &|x| stmt[x]);
            if c.is_volatile() || crate::subquery::has_init_plan(&c) {
                if let Some(last_join) = joins.last_mut() {
                    last_join.after.push(c);
                }
                continue;
            }
            match leaf_set(&c).as_slice() {
                [] => match last_left_nullable {
                    None => leaves[0].pushed.push(c),
                    Some(k) => joins[k].after.push(c),
                },
                [l] if !leaf_nullable[*l] => {
                    let c = local(*l, &c);
                    leaves[*l].pushed.push(c);
                }
                [l] => {
                    let target = l
                        .saturating_sub(1)
                        .max(last_left_nullable.filter(|&k| *l <= k).unwrap_or(0));
                    joins[target].after.push(c);
                }
                [.., last] => {
                    let target = last - 1;
                    if let Some(k) = last_left_nullable.filter(|&k| target < k) {
                        joins[k].after.push(c);
                    } else {
                        let j = &mut joins[target];
                        if j.kind == JoinKind::Inner {
                            j.on.push(c);
                        } else {
                            j.after.push(c);
                        }
                    }
                }
            }
        }
        // `ON`: a non-volatile, InitPlan-free conjunct on the joined table alone runs in its plan
        // unless this join preserves unmatched right rows (`RIGHT`/`FULL`).
        for (j, join) in joins.iter_mut().enumerate() {
            if matches!(join.kind, JoinKind::Right | JoinKind::Full) {
                continue;
            }
            let mut kept = Vec::new();
            for c in std::mem::take(&mut join.on) {
                if !c.is_volatile()
                    && !crate::subquery::has_init_plan(&c)
                    && leaf_set(&c).as_slice() == [j + 1]
                {
                    let c = local(j + 1, &c);
                    leaves[j + 1].pushed.push(c);
                } else {
                    kept.push(c);
                }
            }
            join.on = kept;
        }
        // The carried slots: what the output and every conjunct between tables read.
        let mut carried: Vec<usize> = read.clone();
        for join in &joins {
            for e in join.on.iter().chain(&join.after) {
                slots(e, &mut carried);
            }
        }
        let window = if last_left_nullable.is_some() {
            None
        } else {
            window.filter(|(order, _)| order.iter().all(|&(s, _)| owner[s].0 == 0))
        };
        if let Some((order, _)) = &window {
            carried.extend(order.iter().map(|&(s, _)| s));
        }
        for &s in &carried {
            let (l, ls) = owner[s];
            leaves[l].carried.push(ls);
        }
        for leaf in &mut leaves {
            if leaf.carried.is_empty() {
                leaf.carried.push(0);
            }
            leaf.carried.sort_unstable();
            leaf.carried.dedup();
        }
        for leaf in &mut leaves {
            leaf.plan = Some(leaf.plan_of(s, &[])?);
        }
        let window = match window {
            Some((order, want)) => {
                let local: Vec<(usize, Order)> =
                    order.iter().map(|&(s, o)| (owner[s].1, o)).collect();
                leaves[0].ordered = leaves[0].plan_of(s, &local);
                leaves[0].ordered.is_some().then_some((local, want))
            }
            None => None,
        };
        // Every conjunct between tables must compile.
        for join in &joins {
            for e in join.on.iter().chain(&join.after) {
                compile(e, None).ok()?;
            }
        }
        let any_volatile = leaves
            .iter()
            .any(|l| l.plan().calls(rizzdb_sql::VOLATILE_FUNC_NAMES))
            || joins
                .iter()
                .flat_map(|j| j.on.iter().chain(&j.after))
                .any(|e| {
                    crate::select::calls_expr(e, rizzdb_sql::VOLATILE_FUNC_NAMES)
                        || crate::subquery::has_init_plan(e)
                });
        let free = !any_volatile && joins.iter().all(|j| j.kind == JoinKind::Inner);
        Some(Self {
            leaves,
            owner,
            joins,
            free,
            read,
            window,
        })
    }

    pub(crate) fn tables(&self) -> impl Iterator<Item = TableId> + '_ {
        self.leaves.iter().flat_map(|l| l.plan().tables())
    }

    pub(crate) fn number_scans(&mut self, next: &mut usize) {
        for l in &mut self.leaves {
            if let Some(p) = &mut l.plan {
                p.number_scans(next);
            }
        }
    }

    pub(crate) fn calls(&self, names: &[&str]) -> bool {
        self.joins
            .iter()
            .flat_map(|j| j.on.iter().chain(&j.after))
            .any(|e| crate::select::calls_expr(e, names))
            || self.leaves.iter().any(|l| l.plan().calls(names))
    }

    /// The order the leaves join in: the statement's unless every join is inner (and no
    /// window applies), else the smallest estimated table first, then each time the
    /// connected table that keeps the fewest estimated rows.
    pub(super) fn order(&self, storage: &dyn Storage) -> Vec<usize> {
        let n = self.leaves.len();
        if !self.free || self.window.is_some() || n < 3 {
            return (0..n).collect();
        }
        let est: Vec<(Option<u64>, f64)> = self.leaves.iter().map(|l| l.rows(storage)).collect();
        let distinct = |l: usize| est[l].0.map_or(ASSUMED_ROWS, |r| r as f64).max(1.0);
        let edge_ndistinct = |l: usize, expr: &TypedExpr| -> f64 {
            let leaf = &self.leaves[l];
            let Some((table, _)) = &leaf.table else {
                return distinct(l);
            };
            crate::jsonb_selectivity::estimate_expr_ndistinct(
                expr,
                *table,
                &|stmt_slot| {
                    let (ol, local) = *self.owner.get(stmt_slot)?;
                    (ol == l).then(|| leaf.cols.get(local).copied()).flatten()
                },
                storage,
            )
            .map_or_else(|| distinct(l), |nd| nd.max(1.0))
        };
        // The equality keys (columns or expressions) between two leaves, with their distinctness.
        let mut edges: Vec<(usize, usize, f64)> = Vec::new();
        for e in self.joins.iter().flat_map(|j| &j.on) {
            if let Some((la, lb)) = expr_eq_leaves(e, &self.owner)
                && let TypedExpr::Cmp { lhs, rhs, .. } = e
            {
                let d = edge_ndistinct(la, lhs).max(edge_ndistinct(lb, rhs));
                edges.push((la, lb, d));
            }
        }
        let mut order = Vec::with_capacity(n);
        let mut placed = vec![false; n];
        let first = (0..n)
            .min_by(|&a, &b| est[a].1.total_cmp(&est[b].1))
            .unwrap_or(0);
        order.push(first);
        placed[first] = true;
        let mut rows = est[first].1;
        while order.len() < n {
            let mut best: Option<(bool, f64, usize)> = None;
            for l in (0..n).filter(|&l| !placed[l]) {
                let link = edges
                    .iter()
                    .filter_map(|&(a, b, d)| {
                        if (b == l && placed[a]) || (a == l && placed[b]) {
                            Some(d)
                        } else {
                            None
                        }
                    })
                    .max_by(f64::total_cmp);
                let out = match link {
                    Some(d) => rows * est[l].1 / d,
                    None => rows * est[l].1,
                };
                let key = (link.is_some(), out, l);
                let better = match best {
                    None => true,
                    Some((c, o, _)) => (key.0 && !c) || (key.0 == c && out < o),
                };
                if better {
                    best = Some(key);
                }
            }
            let (_, out, l) = best.expect("a leaf is left");
            order.push(l);
            placed[l] = true;
            rows = out.max(1.0);
        }
        order
    }

    /// The steps of the join in `order`, and each leaf's first column in the joined batches.
    pub(super) fn steps(
        &self,
        order: &[usize],
        params: &[Value],
    ) -> Result<(Vec<Step>, Vec<usize>)> {
        let mut base = vec![0usize; self.leaves.len()];
        let mut at = 0;
        for &l in order {
            base[l] = at;
            at += self.leaves[l].carried.len();
        }
        let pos = |s: usize| {
            let (l, ls) = self.owner[s];
            base[l] + self.leaves[l].carried_pos(ls)
        };
        // Each join's conjuncts: in the statement's order its own; in a chosen order each
        // conjunct joins the step that first has its tables.
        let fixed = order.iter().enumerate().all(|(i, &l)| i == l);
        let mut placed = vec![false; self.leaves.len()];
        placed[order[0]] = true;
        let pool: Vec<&TypedExpr> = self.joins.iter().flat_map(|j| &j.on).collect();
        let mut used = vec![false; pool.len()];
        let mut steps = Vec::with_capacity(order.len() - 1);
        for &l in &order[1..] {
            placed[l] = true;
            let (kind, on, after): (JoinKind, Vec<&TypedExpr>, Vec<&TypedExpr>) = if fixed {
                let j = &self.joins[l - 1];
                (j.kind, j.on.iter().collect(), j.after.iter().collect())
            } else {
                let mut on = Vec::new();
                for (k, e) in pool.iter().enumerate() {
                    let mut s = Vec::new();
                    slots(e, &mut s);
                    if !used[k] && s.iter().all(|&x| placed[self.owner[x].0]) {
                        used[k] = true;
                        on.push(*e);
                    }
                }
                (JoinKind::Inner, on, Vec::new())
            };
            let mut probe_keys = Vec::new();
            let mut build_keys = Vec::new();
            let mut residual = Vec::new();
            for e in on {
                if let Some((p_expr, b_expr)) = equi_join_pair(e, &self.owner, &placed, l) {
                    let unwrap_same_domain = |expr: &TypedExpr| -> Option<usize> {
                        let slot = crate::access::unwrap_lossless_column(expr)?;
                        let target_dt = expr.data_type()?;
                        let (owner_leaf, leaf_slot) = self.owner[slot];
                        let raw_dt = self.leaves[owner_leaf].types[leaf_slot];
                        (raw_dt == target_dt || (raw_dt.is_integer() && target_dt.is_integer()))
                            .then_some(slot)
                    };
                    let pk = match unwrap_same_domain(p_expr) {
                        Some(slot) => JoinKey::Slot(pos(slot)),
                        None => JoinKey::Expr(compile(&map_slots(p_expr, &pos), Some(params))?),
                    };
                    let bk = match unwrap_same_domain(b_expr) {
                        Some(slot) => BuildKey::Slot(self.owner[slot].1),
                        None => {
                            let build_pos = |s: usize| self.leaves[l].carried_pos(self.owner[s].1);
                            BuildKey::Expr(compile(&map_slots(b_expr, &build_pos), Some(params))?)
                        }
                    };
                    probe_keys.push(pk);
                    build_keys.push(bk);
                    continue;
                }
                residual.push(map_slots(e, &pos));
            }
            let after: Vec<TypedExpr> = after.iter().map(|e| map_slots(e, &pos)).collect();
            steps.push(Step {
                kind,
                probe_keys,
                build_keys,
                residual: compile_all(residual, params)?,
                after: compile_all(after, params)?,
            });
        }
        Ok((steps, base))
    }

    /// The joined rows, as batches of the `read` columns.
    /// The name `EXPLAIN` gives statement slot `s`.
    pub(crate) fn slot_name(&self, s: usize) -> String {
        self.owner
            .get(s)
            .and_then(|&(l, ls)| self.leaves[l].names.get(ls).cloned())
            .unwrap_or_else(|| format!("${s}"))
    }

    /// The name `EXPLAIN` gives output column `i` of the join (mapped through `self.read`).
    pub(crate) fn output_slot_name(&self, i: usize) -> String {
        self.read
            .get(i)
            .map_or_else(|| format!("${i}"), |&raw| self.slot_name(raw))
    }

    /// Pushes the `EXPLAIN` lines of the join, in the optimizer's chosen execution order
    /// ([`Self::order`]), to `out` (docs/internals/query-execution.md).
    pub(crate) fn explain(
        &self,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let order = self.order(storage);
        let window_want = self.window.as_ref().and_then(|(_, want)| {
            self.steps(&order, &env.params)
                .ok()
                .filter(|(steps, _)| self.window_keys(steps))
                .map(|_| *want)
        });
        let fixed = order.iter().enumerate().all(|(i, &l)| i == l);
        let step_meta: Vec<(JoinKind, Vec<&TypedExpr>, Vec<&TypedExpr>)> = if fixed {
            self.joins
                .iter()
                .map(|j| (j.kind, j.on.iter().collect(), j.after.iter().collect()))
                .collect()
        } else {
            let mut placed = vec![false; self.leaves.len()];
            placed[order[0]] = true;
            let pool: Vec<&TypedExpr> = self.joins.iter().flat_map(|j| &j.on).collect();
            let mut used = vec![false; pool.len()];
            let mut meta = Vec::with_capacity(order.len() - 1);
            for &l in &order[1..] {
                placed[l] = true;
                let mut on = Vec::new();
                for (k, e) in pool.iter().enumerate() {
                    let mut s = Vec::new();
                    slots(e, &mut s);
                    if !used[k] && s.iter().all(|&x| placed[self.owner[x].0]) {
                        used[k] = true;
                        on.push(*e);
                    }
                }
                meta.push((JoinKind::Inner, on, Vec::new()));
            }
            meta
        };
        self.explain_upto(
            &order,
            &step_meta,
            order.len() - 1,
            window_want,
            env,
            storage,
            out,
        )
    }

    /// The lines of the inputs up to `pos` in `order`, joined.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn explain_upto(
        &self,
        order: &[usize],
        step_meta: &[(JoinKind, Vec<&TypedExpr>, Vec<&TypedExpr>)],
        pos: usize,
        window_want: Option<usize>,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        if pos == 0 {
            return self.explain_leaf(order[0], window_want, env, storage, out);
        }
        let (kind, ref on_exprs, ref after_exprs) = step_meta[pos - 1];
        let name = |s: usize| self.slot_name(s);
        let on: Vec<String> = on_exprs
            .iter()
            .map(|e| crate::explain::expr(e, &name))
            .collect();
        let win = match window_want {
            Some(want) if pos == order.len() - 1 => format!(" window={want}"),
            _ => String::new(),
        };
        out.push(format!("Join {kind:?}{win} on=[{}]", on.join(", ")));
        out.nest(|out| {
            for e in after_exprs {
                out.push(format!("Filter {}", crate::explain::expr(e, &name)));
            }
            self.explain_upto(order, step_meta, pos - 1, window_want, env, storage, out)?;
            self.explain_leaf(order[pos], None, env, storage, out)
        })
    }

    pub(super) fn explain_leaf(
        &self,
        l: usize,
        window_want: Option<usize>,
        env: &Env<'_>,
        storage: &dyn Storage,
        out: &mut crate::explain::Lines,
    ) -> Result<()> {
        let leaf = &self.leaves[l];
        let plan = if l == 0 && window_want.is_some() {
            leaf.ordered.as_ref().or(leaf.plan.as_ref())
        } else {
            leaf.plan.as_ref()
        };
        match plan {
            Some(p) => p.explain(env, storage, None, out),
            None => {
                out.push(format!("Input [{}]", leaf.names.join(", ")));
                Ok(())
            }
        }
    }

    pub(crate) fn open<'a>(&'a self, env: Env<'a>, storage: &'a dyn Storage) -> Result<Joined<'a>> {
        let order = self.order(storage);
        let (mut steps, base) = self.steps(&order, &env.params)?;
        let mut held = Reservation::new(env.rc);
        let mut out_pos: Vec<usize> = Vec::with_capacity(self.read.len());
        for &s in &self.read {
            let (l, ls) = self.owner[s];
            out_pos.push(base[l] + self.leaves[l].carried_pos(ls));
        }
        let mut joined = Joined {
            plan: self,
            env: env.clone(),
            storage,
            order,
            hashed: Vec::new(),
            probe_types: Vec::new(),
            source: SourceRows::Empty,
            source_done: false,
            flush_step: 0,
            flush_cursor: 0,
            buf: VecDeque::new(),
            pending: Vec::new(),
            out_pos,
            window: None,
            steps: Vec::new(),
            held: Reservation::new(env.rc),
            spilled_stream: None,
        };
        let can_spill = storage.create_spill_file().is_some();
        let any_leaf_volatile = self.calls(rizzdb_sql::VOLATILE_FUNC_NAMES);
        if !any_leaf_volatile
            && let Some((order, want)) = &self.window
            && self.window_keys(&steps)
        {
            joined.window = Some((order.as_slice(), *want));
            joined.steps = std::mem::take(&mut steps);
            let win_res = {
                let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
                joined.fill_window()
            };
            match win_res {
                Ok(()) => return Ok(joined),
                Err(rizzdb_core::Error::MemoryBudgetExceeded { .. }) if can_spill => {
                    steps = std::mem::take(&mut joined.steps);
                    joined.window = None;
                    joined.buf.clear();
                    joined.pending.clear();
                    joined.held = Reservation::new(env.rc);
                }
                Err(e) => return Err(e),
            }
        }
        let leaves: Vec<&Leaf> = joined.order.iter().map(|&l| &self.leaves[l]).collect();
        let mut step_probe_types: Vec<Vec<DataType>> = Vec::with_capacity(steps.len());
        let mut cur_probe_types = leaves[0].carried_types();
        for j in 0..steps.len() {
            step_probe_types.push(cur_probe_types.clone());
            cur_probe_types.extend(leaves[j + 1].carried_types());
        }
        let orig_probe_keys0 = steps[0].probe_keys.clone();
        // Volatile leaves (e.g. `nextval()`, `random()`, `clock_timestamp()`) must never be
        // executed speculatively and retried on spill fallback: route spill-capable volatile joins
        // directly to the single-pass hybrid `GraceJoinStep` pipeline (stays in memory when it
        // fits, flushes already-read batches to spill partitions without re-scanning when tight).
        let mut spill_needed = any_leaf_volatile && can_spill;
        let mut hashed = Vec::with_capacity(steps.len());
        let mut source = SourceRows::Empty;
        let empty = |kind: JoinKind, b: &Build| {
            b.len == 0 && matches!(kind, JoinKind::Inner | JoinKind::Semi)
        };
        if !spill_needed {
            let _spec = can_spill.then(|| rizzdb_core::ctx::SpeculativeGuard::new(env.rc));
            let in_mem: Result<()> = (|| {
                let first_res = first_join(
                    env.clone(),
                    storage,
                    &leaves,
                    &mut steps[0],
                    &mut held,
                    can_spill,
                )?;
                if let Some((src, build0, swapped)) = first_res {
                    source = if empty(steps[0].kind, &build0) {
                        SourceRows::Empty
                    } else {
                        src
                    };
                    let h0 = if can_spill {
                        Hashed::try_new(build0, swapped, steps[0].kind, &mut held)?
                    } else {
                        Some(Hashed::new(build0, swapped, steps[0].kind, &mut held)?)
                    };
                    if let Some(h0) = h0 {
                        hashed.push(h0);
                        for (j, st) in steps.iter().enumerate().skip(1) {
                            let bkeys: Vec<JoinKey> = st
                                .build_keys
                                .iter()
                                .map(|k| k.to_join_key(leaves[j + 1]))
                                .collect();
                            let maybe = if can_spill {
                                try_build_leaf(
                                    env.clone(),
                                    storage,
                                    leaves[j + 1],
                                    &bkeys,
                                    None,
                                    &mut held,
                                )?
                            } else {
                                Some(build_leaf(
                                    env.clone(),
                                    storage,
                                    leaves[j + 1],
                                    &bkeys,
                                    None,
                                    &mut held,
                                )?)
                            };
                            match maybe {
                                Some(build) => {
                                    if empty(st.kind, &build) {
                                        source = SourceRows::Empty;
                                    }
                                    let h = if can_spill {
                                        Hashed::try_new(build, false, st.kind, &mut held)?
                                    } else {
                                        Some(Hashed::new(build, false, st.kind, &mut held)?)
                                    };
                                    match h {
                                        Some(h) => hashed.push(h),
                                        None => {
                                            spill_needed = true;
                                            break;
                                        }
                                    }
                                }
                                None => {
                                    spill_needed = true;
                                    break;
                                }
                            }
                        }
                    } else {
                        spill_needed = true;
                    }
                } else {
                    spill_needed = true;
                }
                Ok(())
            })();
            match in_mem {
                Ok(()) => {}
                Err(Error::MemoryBudgetExceeded { .. }) if can_spill => {
                    spill_needed = true;
                }
                Err(e) => return Err(e),
            }
        }
        if !spill_needed
            && can_spill
            && !matches!(source, SourceRows::Empty)
            && held.bytes() > 0
            && !crate::spill::has_probe_headroom(env.rc, crate::spill::ProbeSource::UpstreamScan)
        {
            spill_needed = true;
        }
        if spill_needed {
            // Release all in-memory build state before building the spilling Grace hash pipeline.
            drop(hashed);
            drop(source);
            drop(held);
            steps[0].probe_keys = orig_probe_keys0;
            let mut probe_types = leaves[0].carried_types();
            let mut stream: Box<dyn Iterator<Item = Result<ResultBatch>> + 'a> =
                Box::new(leaves[0].plan().rows(env.clone(), storage)?);
            for (j, step) in steps.into_iter().enumerate() {
                let build_leaf_ref = leaves[j + 1];
                let build_types = build_leaf_ref.carried_types();
                let build_key_pos: Vec<JoinKey> = step
                    .build_keys
                    .iter()
                    .map(|k| k.to_join_key(build_leaf_ref))
                    .collect();
                let next_probe_types: Vec<DataType> = probe_types
                    .iter()
                    .copied()
                    .chain(build_types.iter().copied())
                    .collect();
                let step_iter = GraceJoinStep::new(
                    env.clone(),
                    storage,
                    stream,
                    probe_types,
                    build_leaf_ref,
                    build_types,
                    build_key_pos,
                    step,
                )?;
                stream = Box::new(step_iter);
                probe_types = next_probe_types;
            }
            joined.spilled_stream = Some(stream);
            return Ok(joined);
        }
        joined.hashed = hashed;
        joined.probe_types = step_probe_types;
        joined.source = source;
        joined.steps = steps;
        joined.held = held;
        Ok(joined)
    }

    /// Whether every join of the window plan reads at most one row a probe row by key.
    pub(super) fn window_keys(&self, steps: &[Step]) -> bool {
        steps.iter().enumerate().all(|(j, st)| {
            let leaf = &self.leaves[j + 1];
            matches!(st.probe_keys.as_slice(), [JoinKey::Slot(_)])
                && match st.build_keys.as_slice() {
                    [BuildKey::Slot(r)] => leaf.primary_key(*r),
                    _ => false,
                }
        })
    }
}

/// `exprs` and-ed and compiled with `params` bound.
pub(super) fn compile_all(exprs: Vec<TypedExpr>, params: &[Value]) -> Result<Option<CompiledExpr>> {
    match rizzdb_sql::combine_typed_conjuncts(exprs) {
        Some(mut e) => {
            select::bind_params(&mut e, Some(params))?;
            crate::vector::compile_typed_filter(&e)
                .map(Some)
                .ok_or_else(|| Error::InvalidQuery {
                    kind: rizzdb_core::QueryErrorKind::Syntax,
                    message: "expression outside the evaluator".into(),
                })
        }
        None => Ok(None),
    }
}

/// `e` compiled with `params` bound (`None`: each parameter `NULL`).
pub(super) fn compile(e: &TypedExpr, params: Option<&[Value]>) -> Result<CompiledExpr> {
    let mut e = e.clone();
    select::bind_params(&mut e, params)?;
    compile_typed_expr(&e).ok_or_else(|| Error::InvalidQuery {
        kind: rizzdb_core::QueryErrorKind::Syntax,
        message: "expression outside the evaluator".into(),
    })
}

/// `leaf`'s rows (optionally read by keyed lookup `(raw_slot, probe_key_cols)`) hashed on `keys_of`.
pub(super) fn build_leaf(
    env: Env<'_>,
    storage: &dyn Storage,
    leaf: &Leaf,
    keys_of: &[JoinKey],
    lookup: Option<(usize, &[&Column])>,
    held: &mut Reservation<'_>,
) -> Result<Build> {
    let batches = match lookup {
        Some((raw_slot, cols)) => {
            let values = key_values(cols, env.rc.hash_seed());
            if values.is_empty() {
                Vec::new()
            } else {
                leaf.collect(env.clone(), storage, Some((raw_slot, values)), held)?
            }
        }
        None => leaf.collect(env.clone(), storage, None, held)?,
    };
    let (cols, len) = concat(batches, &leaf.carried_types());
    Build::new(&env, cols, len, keys_of, held)
}

/// Like [`build_leaf`], returning `Ok(None)` without latching `MemoryBudgetExceeded` if the
/// build side exceeds the query budget (`ADR-0080`).
pub(super) fn try_build_leaf(
    env: Env<'_>,
    storage: &dyn Storage,
    leaf: &Leaf,
    keys_of: &[JoinKey],
    lookup: Option<(usize, &[&Column])>,
    held: &mut Reservation<'_>,
) -> Result<Option<Build>> {
    let batches = match lookup {
        Some((raw_slot, cols)) => {
            let values = key_values(cols, env.rc.hash_seed());
            if values.is_empty() {
                Vec::new()
            } else {
                match leaf.try_collect(env.clone(), storage, Some((raw_slot, values)), held)? {
                    Some(b) => b,
                    None => return Ok(None),
                }
            }
        }
        None => match leaf.try_collect(env.clone(), storage, None, held)? {
            Some(b) => b,
            None => return Ok(None),
        },
    };
    let (cols, len) = concat(batches, &leaf.carried_types());
    Build::try_new(&env, cols, len, keys_of, held)
}

/// How the first join reads its sides.
#[derive(PartialEq)]
pub(super) enum First {
    /// The first table streams; the second is hashed.
    Normal,
    /// The second table streams; the first is hashed (inner joins).
    Swapped,
    /// The first table is read first, and its keys select the second table's rows.
    DriveLeft,
    /// The second table is read first, and its keys select the first table's rows (inner
    /// joins).
    DriveRight,
}

/// The first join's streamed rows and hashed side, and whether the sides are swapped. Returns
/// `Ok(None)` without latching `MemoryBudgetExceeded` when `soft` is true and the build side
/// exceeds the query budget.
pub(super) fn first_join<'a>(
    env: Env<'a>,
    storage: &'a dyn Storage,
    leaves: &[&'a Leaf],
    step: &mut Step,
    held: &mut Reservation<'_>,
    soft: bool,
) -> Result<Option<(SourceRows<'a>, Build, bool)>> {
    let kind = step.kind;
    let (leaf0, leaf1) = (leaves[0], leaves[1]);
    let probe_left = step.probe_keys.clone();
    let probe_right: Vec<JoinKey> = step
        .build_keys
        .iter()
        .map(|k| k.to_join_key(leaf1))
        .collect();
    let (rows0, rows1) = (leaf0.rows(storage).0, leaf1.rows(storage).0);
    let small = |leaf: &Leaf, rows: Option<u64>| {
        !leaf.pushed.is_empty() || rows.is_some_and(|r| r <= KEY_LOOKUP_MAX_KEYS as u64)
    };
    let (first, drive_slots) = match (step.probe_keys.as_slice(), step.build_keys.as_slice()) {
        ([JoinKey::Slot(p0)], [BuildKey::Slot(r0)]) => {
            let l0 = leaf0.carried[*p0];
            let (lk, rk) = (leaf0.keyed(storage, l0), leaf1.keyed(storage, *r0));
            let (lf, rf) = (!leaf0.pushed.is_empty(), !leaf1.pushed.is_empty());
            // A derived table has no estimate: its first rows tell whether it is small.
            let small0 = small(leaf0, rows0) || leaf0.table.is_none();
            if !matches!(kind, JoinKind::Right | JoinKind::Full)
                && rk
                && (!lk || (!rf && lf))
                && small0
            {
                (First::DriveLeft, Some((*p0, l0, *r0)))
            } else if kind == JoinKind::Inner && lk && (!rk || (!lf && rf)) && small(leaf1, rows1) {
                (First::DriveRight, Some((*p0, l0, *r0)))
            } else {
                (First::Normal, None)
            }
        }
        _ => (First::Normal, None),
    };
    let larger = matches!((rows1, rows0), (Some(x), Some(y)) if x > y);
    let first = if first == First::Normal && kind == JoinKind::Inner && larger {
        First::Swapped
    } else {
        first
    };
    let stream = |leaf: &'a Leaf| -> Result<SourceRows<'a>> {
        Ok(SourceRows::Rows(Box::new(
            leaf.plan().rows(env.clone(), storage)?,
        )))
    };
    let build_one = |leaf: &Leaf,
                     keys_of: &[JoinKey],
                     lookup: Option<(usize, &[&Column])>,
                     held: &mut Reservation<'_>|
     -> Result<Option<Build>> {
        if soft {
            try_build_leaf(env.clone(), storage, leaf, keys_of, lookup, held)
        } else {
            build_leaf(env.clone(), storage, leaf, keys_of, lookup, held).map(Some)
        }
    };
    let (source, build, swapped) = match first {
        First::Normal => {
            let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                return Ok(None);
            };
            (stream(leaf0)?, b, false)
        }
        First::Swapped => {
            let Some(b) = build_one(leaf0, &probe_left, None, held)? else {
                return Ok(None);
            };
            (stream(leaf1)?, b, true)
        }
        First::DriveLeft if leaf0.table.is_none() => {
            let (p0, _, r0) = drive_slots.expect("DriveLeft has slot keys");
            let Some(collected) =
                collect_upto(leaf0, env.clone(), storage, KEY_LOOKUP_MAX_KEYS, held, soft)?
            else {
                return Ok(None);
            };
            match collected {
                (buf, None) => {
                    let key_cols: Vec<&Column> = buf.iter().map(|b| &b.columns()[p0]).collect();
                    let Some(b) = build_one(leaf1, &probe_right, Some((r0, &key_cols)), held)?
                    else {
                        return Ok(None);
                    };
                    (SourceRows::Batches(buf.into_iter()), b, false)
                }
                (buf, Some(rest)) => {
                    let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                        return Ok(None);
                    };
                    (
                        SourceRows::Prefixed(buf.into_iter(), Box::new(rest)),
                        b,
                        false,
                    )
                }
            }
        }
        First::DriveLeft => {
            let (p0, _, r0) = drive_slots.expect("DriveLeft has slot keys");
            let buf = if soft {
                let Some(b) = leaf0.try_collect(env.clone(), storage, None, held)? else {
                    return Ok(None);
                };
                b
            } else {
                leaf0.collect(env.clone(), storage, None, held)?
            };
            let rows: usize = buf.iter().map(ResultBatch::len).sum();
            if rows <= KEY_LOOKUP_MAX_KEYS {
                let key_cols: Vec<&Column> = buf.iter().map(|b| &b.columns()[p0]).collect();
                let Some(b) = build_one(leaf1, &probe_right, Some((r0, &key_cols)), held)? else {
                    return Ok(None);
                };
                (SourceRows::Batches(buf.into_iter()), b, false)
            } else if kind == JoinKind::Inner && rows1.is_some_and(|r| r > rows as u64) {
                let (cols, len) = concat(buf, &leaf0.carried_types());
                let b = if soft {
                    let Some(b) = Build::try_new(&env, cols, len, &probe_left, held)? else {
                        return Ok(None);
                    };
                    b
                } else {
                    Build::new(&env, cols, len, &probe_left, held)?
                };
                (stream(leaf1)?, b, true)
            } else {
                let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                    return Ok(None);
                };
                (SourceRows::Batches(buf.into_iter()), b, false)
            }
        }
        First::DriveRight => {
            let (_, l0, r0) = drive_slots.expect("DriveRight has slot keys");
            let r_pos = leaf1.carried_pos(r0);
            let Some(b) = build_one(leaf1, &probe_right, None, held)? else {
                return Ok(None);
            };
            if b.len <= KEY_LOOKUP_MAX_KEYS {
                let values = key_values(&[&b.cols[r_pos]], env.rc.hash_seed());
                if values.is_empty() {
                    // An inner join: no key, no row.
                    (SourceRows::Empty, b, false)
                } else {
                    let rows = leaf0.plan().rows_keyed(env, storage, l0, values)?;
                    (SourceRows::Rows(Box::new(rows)), b, false)
                }
            } else {
                (stream(leaf0)?, b, false)
            }
        }
    };
    if swapped {
        step.probe_keys = probe_right;
    }
    Ok(Some((source, build, swapped)))
}

/// Where the first rows come from.
pub(super) enum SourceRows<'a> {
    Rows(Box<select::Rows<'a>>),
    Batches(std::vec::IntoIter<ResultBatch>),
    /// Rows already read, then the rest.
    Prefixed(std::vec::IntoIter<ResultBatch>, Box<select::Rows<'a>>),
    /// An inner join with an empty hashed side: no row.
    Empty,
}

/// A batch some joins in: its rows from `start` still go through step `step` on.
pub(super) struct Pending {
    pub(super) step: usize,
    pub(super) batch: ResultBatch,
    pub(super) start: ProbeCursor,
}
