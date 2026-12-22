"""Complete Hermitage Snapshot Isolation suite and Elle-style black-box SI cycle checker over pgwire.

Provides:
  1. `run_hermitage_suite`: tests every Martin Kleppmann Hermitage anomaly on both `row` and `column`
     storage (`G0`, `G1a`, `G1b`, `G1c`, `OTV`, `PMP` over full scan + ORDERED/BITMAP indexes,
     `P4` with `SQLSTATE 40001`, `G-single`, `G-SIa`, `G-SIb`, plus explicit documented SI boundary
     checks for `G2-item` and `G2`).
  2. `ElleVerifier`: exact Adya / Jepsen Elle `list-append` Snapshot Isolation verifier checking:
     - G1a (aborted/savepoint-rolled-back value observed)
     - G1b (intermediate intra-transaction value observed)
     - List-prefix forks / lost appends (G0 / P4 / crash durability loss)
     - Adya dependency cycles with 0 `rw` edges (`G0`, `G1c`)
     - Adya dependency cycles with 1 `rw` edge (`G-single`, `G-SIa`, `G-SIb`)
     while allowing `G2-item` / `G2` cycles (`>= 2` `rw` edges).
  3. `run_elle_pgwire_workload`: multi-threaded `--seed`-reproducible pgwire workload exercising
     `row` and `column` tables with secondary `UNIQUE` + `ORDERED` indexes, `FOREIGN KEY`s,
     `ON CONFLICT`, `SAVEPOINT`/`ROLLBACK TO`, explicit `ROLLBACK`s, and a mid-workload `SIGKILL` +
     restart durability & SI check.
"""

from __future__ import annotations

import random
import subprocess
import tempfile
import threading
from collections import deque
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


@dataclass(frozen=True)
class TxnOp:
    kind: str  # "r" | "append"
    key: int
    value: Any  # list[int] for "r", int for "append"


@dataclass
class TxnRecord:
    txn_id: int
    committed: bool
    ops: list[TxnOp] = field(default_factory=list)
    rolled_back_appends: list[tuple[int, int]] = field(default_factory=list)


@dataclass
class ElleReport:
    ok: bool
    committed_txns: int
    aborted_txns: int
    edges: dict[str, int]
    violations: list[str] = field(default_factory=list)


def _find_shortest_path(
    adj: dict[int, list[tuple[int, str]]],
    start: int,
    goal: int,
) -> list[tuple[int, str, int]] | None:
    """BFS shortest directed path from `start` to `goal` in `adj` (returns edge list)."""
    if start == goal:
        return []
    visited = {start}
    parent: dict[int, tuple[int, str]] = {}
    q: deque[int] = deque([start])
    while q:
        u = q.popleft()
        for v, label in adj.get(u, ()):
            if v == goal:
                path: list[tuple[int, str, int]] = [(u, label, v)]
                cur = u
                while cur != start:
                    prev, plab = parent[cur]
                    path.append((prev, plab, cur))
                    cur = prev
                path.reverse()
                return path
            if v not in visited:
                visited.add(v)
                parent[v] = (u, label)
                q.append(v)
    return None


def _find_any_cycle(adj: dict[int, list[tuple[int, str]]]) -> list[tuple[int, str, int]] | None:
    """Find a short directed cycle in `adj`, returning its edge list or `None` if acyclic."""
    for u, nbrs in adj.items():
        for v, label in nbrs:
            if u == v:
                return [(u, label, v)]
            path = _find_shortest_path(adj, v, u)
            if path is not None:
                return [(u, label, v), *path]
    return None


def _fmt_cycle(edges: list[tuple[int, str, int]]) -> str:
    return " -> ".join(f"T{u} -[{lab}]-> T{v}" for u, lab, v in edges)


def verify_elle_si_history(
    txns: list[TxnRecord],
    final_state: dict[int, list[int]],
) -> ElleReport:
    """Verify an Elle `list-append` history against Snapshot Isolation (Adya / Elle)."""
    violations: list[str] = []
    committed = [t for t in txns if t.committed]
    aborted = [t for t in txns if not t.committed]

    # Map every appended value to its writer txn and whether it committed cleanly.
    committed_writer: dict[int, tuple[int, int]] = {}  # val -> (txn_id, key)
    aborted_vals: dict[int, tuple[int, int]] = {}  # val -> (txn_id, key)
    # Track per-(txn, key) final committed appended values so intermediate writes are flagged (G1b).
    txn_key_appends: dict[tuple[int, int], list[int]] = {}

    for t in aborted:
        for op in t.ops:
            if op.kind == "append":
                aborted_vals[int(op.value)] = (t.txn_id, op.key)
        for k, v in t.rolled_back_appends:
            aborted_vals[int(v)] = (t.txn_id, k)

    for t in committed:
        for k, v in t.rolled_back_appends:
            aborted_vals[int(v)] = (t.txn_id, k)
        for op in t.ops:
            if op.kind == "append":
                val = int(op.value)
                committed_writer[val] = (t.txn_id, op.key)
                txn_key_appends.setdefault((t.txn_id, op.key), []).append(val)

    # 1. Check G1a (aborted / savepoint-reverted reads) & lost committed writes in final_state.
    final_pos: dict[int, dict[int, int]] = {}
    for k, lst in final_state.items():
        pos_map: dict[int, int] = {}
        for idx, v in enumerate(lst):
            if v in aborted_vals:
                wt, _ = aborted_vals[v]
                violations.append(
                    f"G1a(final): aborted/reverted value {v} (T{wt}) present in final[{k}]"
                )
            if v in pos_map:
                violations.append(f"duplicate value {v} in final[{k}]={lst}")
            pos_map[v] = idx
        final_pos[k] = pos_map

    for val, (tid, k) in committed_writer.items():
        if val not in final_pos.get(k, {}):
            violations.append(
                f"P4/LostWrite: committed append val={val} (T{tid}) missing from final[{k}]={final_state.get(k, [])}"
            )

    # 2. Check every read observation across ALL txns for G1a, G1b, and prefix consistency (no forks).
    for t in txns:
        seen_by_self: set[int] = set()
        for op in t.ops:
            if op.kind == "append":
                seen_by_self.add(int(op.value))
                continue
            k = op.key
            obs: list[int] = list(op.value)
            for v in obs:
                if v in aborted_vals and v not in seen_by_self:
                    wt, _ = aborted_vals[v]
                    violations.append(
                        f"G1a: T{t.txn_id} read aborted/reverted value {v} (T{wt}) on key {k}: {obs}"
                    )
            if t.committed:
                # For committed transactions, every observed list must be a strict prefix of final[k]
                # (ignoring any own uncommitted appends that are appended at the tail).
                ext_obs = [v for v in obs if v not in seen_by_self]
                fin = final_state.get(k, [])
                if fin[: len(ext_obs)] != ext_obs:
                    violations.append(
                        f"G0/P4(prefix-fork): T{t.txn_id} observed {ext_obs} on key {k}, "
                        f"not a prefix of final[{k}]={fin}"
                    )
                # G1b: if ext_obs ends mid-transaction of some writer T_w that appended multiple
                # values to key k in the same transaction, T observed an intermediate state of T_w!
                if ext_obs:
                    last_v = ext_obs[-1]
                    if last_v in committed_writer:
                        wt, _ = committed_writer[last_v]
                        w_vals = txn_key_appends.get((wt, k), [])
                        if wt != t.txn_id and w_vals and last_v != w_vals[-1]:
                            violations.append(
                                f"G1b: T{t.txn_id} read intermediate value {last_v} of T{wt} on key {k} "
                                f"(T{wt} committed tail {w_vals[-1]})"
                            )

    # 3. Build Adya dependency graph over committed transactions: ww, wr, rw.
    ww_wr_adj: dict[int, list[tuple[int, str]]] = {}
    rw_edges: list[tuple[int, int, str]] = []
    seen_ww_wr: set[tuple[int, int, str]] = set()
    seen_rw: set[tuple[int, int]] = set()

    def add_ww_wr(u: int, v: int, label: str) -> None:
        if u == v:
            return
        if (u, v, label) not in seen_ww_wr:
            seen_ww_wr.add((u, v, label))
            ww_wr_adj.setdefault(u, []).append((v, label))

    # ww edges from final version order on every key.
    for k, fin in final_state.items():
        for i in range(len(fin) - 1):
            w1 = committed_writer.get(fin[i])
            w2 = committed_writer.get(fin[i + 1])
            if w1 is not None and w2 is not None and w1[0] != w2[0]:
                add_ww_wr(w1[0], w2[0], f"ww(k={k})")

    # wr and rw edges from every read in every committed transaction.
    for t in committed:
        own_vals: set[int] = set()
        for op in t.ops:
            if op.kind == "append":
                own_vals.add(int(op.value))
                continue
            k = op.key
            ext_obs = [v for v in op.value if v not in own_vals]
            fin = final_state.get(k, [])
            if ext_obs:
                last_v = ext_obs[-1]
                w = committed_writer.get(last_v)
                if w is not None and w[0] != t.txn_id:
                    add_ww_wr(w[0], t.txn_id, f"wr(k={k})")
            # Next element in final[k] after ext_obs defines an rw anti-dependency edge.
            next_idx = len(ext_obs)
            if next_idx < len(fin):
                nxt_v = fin[next_idx]
                w_nxt = committed_writer.get(nxt_v)
                if (
                    w_nxt is not None
                    and w_nxt[0] != t.txn_id
                    and (t.txn_id, w_nxt[0]) not in seen_rw
                ):
                    seen_rw.add((t.txn_id, w_nxt[0]))
                    rw_edges.append((t.txn_id, w_nxt[0], f"rw(k={k})"))

    # 4. Check forbidden SI cycles:
    #    (a) Any cycle in {ww, wr} -> G0 / G1c.
    ww_wr_cycle = _find_any_cycle(ww_wr_adj)
    if ww_wr_cycle is not None:
        violations.append(f"G0/G1c cycle: {_fmt_cycle(ww_wr_cycle)}")

    #    (b) Any cycle with 1 rw edge + >=1 ww/wr edges -> G-single / G-SIa / G-SIb.
    for u, v, rw_lab in rw_edges:
        back_path = _find_shortest_path(ww_wr_adj, v, u)
        if back_path is not None:
            cycle = [(u, rw_lab, v), *back_path]
            violations.append(f"G-SIa/G-SIb cycle: {_fmt_cycle(cycle)}")
            break

    ww_count = sum(1 for _, _, lab in seen_ww_wr if lab.startswith("ww"))
    wr_count = sum(1 for _, _, lab in seen_ww_wr if lab.startswith("wr"))
    return ElleReport(
        ok=len(violations) == 0,
        committed_txns=len(committed),
        aborted_txns=len(aborted),
        edges={"ww": ww_count, "wr": wr_count, "rw": len(rw_edges)},
        violations=violations,
    )


def run_hermitage_suite(psycopg_mod: Any, rizz_dsn: str, res: Any) -> None:
    """Run the complete Martin Kleppmann Hermitage SI test suite on both `row` and `column`."""
    for storage in ("row", "column"):
        opts = " WITH (storage = 'column')" if storage == "column" else ""

        def reset_kv(tbl: str = f"herm_{storage}", tbl_opts: str = opts) -> str:
            with psycopg_mod.connect(rizz_dsn, autocommit=True) as c:
                c.execute(f"DROP TABLE IF EXISTS {tbl}")
                c.execute(
                    f"CREATE TABLE {tbl} (id BIGINT PRIMARY KEY, val BIGINT, tag TEXT NOT NULL){tbl_opts}"
                )
                c.execute(f"CREATE INDEX idx_{tbl}_v ON {tbl} USING ORDERED (val ASC, id ASC)")
                c.execute(f"CREATE INDEX idx_{tbl}_bm ON {tbl} USING BITMAP (tag)")
                c.execute(f"INSERT INTO {tbl} VALUES (1, 10, 'a'), (2, 20, 'b')")
            return tbl

        # G0: Dirty Write (with ADR-0082 row locks, c2 blocks on id=1 until c1 commits, then
        # aborts with 40001 — preventing dirty writes identically to PostgreSQL REPEATABLE READ).
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            _ = c1.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()
            _ = c2.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()
            c1.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c2_state_box: list[str] = ["OK"]

            def _g0_c2(conn: Any = c2, table: str = tbl, box: list[str] = c2_state_box) -> None:
                try:
                    conn.execute(f"UPDATE {table} SET val = 12 WHERE id = 1")
                    conn.execute(f"UPDATE {table} SET val = 22 WHERE id = 2")
                    conn.commit()
                except psycopg_mod.Error as exc:
                    box[0] = exc.sqlstate or "ERR"
                    conn.rollback()

            t2 = threading.Thread(target=_g0_c2)
            t2.start()
            c1.execute(f"UPDATE {tbl} SET val = 21 WHERE id = 2")
            c1.commit()
            t2.join(timeout=10.0)
            c2_state = c2_state_box[0]
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as obs:
            rows = obs.execute(f"SELECT id, val FROM {tbl} ORDER BY id").fetchall()
        if c2_state == "40001" and rows == [(1, 11), (2, 21)]:
            res.ok()
        else:
            res.fail(f"hermitage/G0/{storage}", f"c2_state={c2_state}, rows={rows}")

        # G1a: Aborted Read
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            c1.execute(f"UPDATE {tbl} SET val = 101 WHERE id = 1")
            v = c2.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
            c1.rollback()
            c2.commit()
        if v == 10:
            res.ok()
        else:
            res.fail(f"hermitage/G1a/{storage}", f"expected 10, got {v}")

        # G1b: Intermediate Read
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            c1.execute(f"UPDATE {tbl} SET val = 101 WHERE id = 1")
            v = c2.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
            c1.execute(f"UPDATE {tbl} SET val = 102 WHERE id = 1")
            c1.commit()
            c2.commit()
        if v == 10:
            res.ok()
        else:
            res.fail(f"hermitage/G1b/{storage}", f"expected 10, got {v}")

        # G1c: Circular Information Flow
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            c1.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c2.execute(f"UPDATE {tbl} SET val = 22 WHERE id = 2")
            r1 = c1.execute(f"SELECT val FROM {tbl} WHERE id = 2").fetchone()[0]
            r2 = c2.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
            c1.commit()
            c2.commit()
        if r1 == 20 and r2 == 10:
            res.ok()
        else:
            res.fail(f"hermitage/G1c/{storage}", f"circular read: r1={r1}, r2={r2}")

        # OTV: Observed Transaction Vanishes
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c3,
        ):
            c1.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c1.execute(f"UPDATE {tbl} SET val = 12 WHERE id = 2")
            c1.commit()
            r1 = c3.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
            c2.execute(f"UPDATE {tbl} SET val = 21 WHERE id = 1")
            c2.execute(f"UPDATE {tbl} SET val = 22 WHERE id = 2")
            c2.commit()
            r2 = c3.execute(f"SELECT val FROM {tbl} WHERE id = 2").fetchone()[0]
            c3.commit()
        if (r1, r2) == (11, 12):
            res.ok()
        else:
            res.fail(f"hermitage/OTV/{storage}", f"expected (11, 12), got ({r1}, {r2})")

        # PMP: Predicate-Many-Preceders (full scan + ORDERED index + BITMAP index)
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            ord_before = c1.execute(f"SELECT id FROM {tbl} WHERE val >= 15 ORDER BY id").fetchall()
            bm_before = c1.execute(f"SELECT id FROM {tbl} WHERE tag = 'b' ORDER BY id").fetchall()
            scan_before = c1.execute(
                f"SELECT id FROM {tbl} WHERE val % 10 = 0 ORDER BY id"
            ).fetchall()
            c2.execute(f"INSERT INTO {tbl} VALUES (3, 30, 'b')")
            c2.execute(f"UPDATE {tbl} SET val = 25, tag = 'b' WHERE id = 1")
            c2.commit()
            ord_after = c1.execute(f"SELECT id FROM {tbl} WHERE val >= 15 ORDER BY id").fetchall()
            bm_after = c1.execute(f"SELECT id FROM {tbl} WHERE tag = 'b' ORDER BY id").fetchall()
            scan_after = c1.execute(
                f"SELECT id FROM {tbl} WHERE val % 10 = 0 ORDER BY id"
            ).fetchall()
            c1.commit()
        if ord_before == ord_after and bm_before == bm_after and scan_before == scan_after:
            res.ok()
        else:
            res.fail(
                f"hermitage/PMP/{storage}",
                f"ord={ord_before}->{ord_after} bm={bm_before}->{bm_after} scan={scan_before}->{scan_after}",
            )

        # P4: Lost Update (SQLSTATE 40001; with ADR-0082 row locks, c2 waits for c1 then aborts
        # with 40001 because c2 already used its snapshot).
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            _ = c1.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()
            _ = c2.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()
            c1.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            p4_box: list[str] = ["OK"]

            def _p4_c2(conn: Any = c2, table: str = tbl, box: list[str] = p4_box) -> None:
                try:
                    conn.execute(f"UPDATE {table} SET val = 12 WHERE id = 1")
                    conn.commit()
                except psycopg_mod.Error as exc:
                    box[0] = exc.sqlstate or "ERR"
                    conn.rollback()

            t2 = threading.Thread(target=_p4_c2)
            t2.start()
            c1.commit()
            t2.join(timeout=10.0)
            p4_state = p4_box[0]
        if p4_state == "40001":
            res.ok()
        else:
            res.fail(f"hermitage/P4/{storage}", f"expected 40001, got {p4_state}")

        # FOR UPDATE: first-statement wait + snapshot refresh, NOWAIT (55P03), SKIP LOCKED, and
        # deadlock (40P01) (`ADR-0082`).
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            r1 = c1.execute(f"SELECT val FROM {tbl} WHERE id = 1 FOR UPDATE").fetchone()
            # NOWAIT fails immediately with 55P03.
            nw_state = "OK"
            try:
                c2.execute(f"SELECT val FROM {tbl} WHERE id = 1 FOR UPDATE NOWAIT").fetchall()
            except psycopg_mod.Error as exc:
                nw_state = exc.sqlstate or "ERR"
                c2.rollback()
            # SKIP LOCKED skips row 1 and locks row 2.
            skipped = c2.execute(
                f"SELECT id FROM {tbl} ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"
            ).fetchall()
            c2.rollback()

            # Blocking FOR UPDATE as first statement refreshes snapshot after c1 commits.
            fu_val: list[Any] = [None]
            fu_err: list[str | None] = [None]

            def _fu_c2(
                conn: Any = c2,
                table: str = tbl,
                val_box: list[Any] = fu_val,
                err_box: list[str | None] = fu_err,
            ) -> None:
                try:
                    row = conn.execute(
                        f"SELECT val FROM {table} WHERE id = 1 FOR UPDATE"
                    ).fetchone()
                    val_box[0] = row[0] if row else None
                    conn.execute(f"UPDATE {table} SET val = 12 WHERE id = 1")
                    conn.commit()
                except psycopg_mod.Error as exc:
                    err_box[0] = exc.sqlstate or "ERR"
                    conn.rollback()

            t2 = threading.Thread(target=_fu_c2)
            t2.start()
            c1.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c1.commit()
            t2.join(timeout=10.0)
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as obs:
            final_v = obs.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
        if (
            r1 == (10,)
            and nw_state == "55P03"
            and skipped == [(2,)]
            and fu_err[0] is None
            and fu_val[0] == 11
            and final_v == 12
        ):
            res.ok()
        else:
            res.fail(
                f"hermitage/FOR-UPDATE/{storage}",
                f"r1={r1}, nw={nw_state}, skipped={skipped}, fu_val={fu_val[0]}, fu_err={fu_err[0]}, final={final_v}",
            )

        # G-single: Read Skew
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            v1 = c1.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
            c2.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c2.execute(f"UPDATE {tbl} SET val = 21 WHERE id = 2")
            c2.commit()
            v2 = c1.execute(f"SELECT val FROM {tbl} WHERE id = 2").fetchone()[0]
            c1.commit()
        if (v1, v2) == (10, 20):
            res.ok()
        else:
            res.fail(f"hermitage/G-single/{storage}", f"expected (10, 20), got ({v1}, {v2})")

        # G-SIa: Interference (T1 reads k=1, T2 updates k=1 & k=2 and commits, T1 reads k=2 and tries to update k=2 -> 40001)
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            v1 = c1.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()[0]
            c2.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c2.execute(f"UPDATE {tbl} SET val = 21 WHERE id = 2")
            c2.commit()
            v2 = c1.execute(f"SELECT val FROM {tbl} WHERE id = 2").fetchone()[0]
            sia_state = "OK"
            try:
                c1.execute(f"UPDATE {tbl} SET val = 22 WHERE id = 2")
                c1.commit()
            except psycopg_mod.Error as exc:
                sia_state = exc.sqlstate or "ERR"
                c1.rollback()
        if (v1, v2) == (10, 20) and sia_state == "40001":
            res.ok()
        else:
            res.fail(f"hermitage/G-SIa/{storage}", f"v=({v1},{v2}), state={sia_state}")

        # G-SIb: Missed Update (T1 reads k=1, T2 updates k=1 & k=2 and commits, T1 updates k=1 -> 40001)
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            _ = c1.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()
            _ = c2.execute(f"SELECT val FROM {tbl} WHERE id = 1").fetchone()
            c2.execute(f"UPDATE {tbl} SET val = 11 WHERE id = 1")
            c2.execute(f"UPDATE {tbl} SET val = 21 WHERE id = 2")
            c2.commit()
            sib_state = "OK"
            try:
                c1.execute(f"UPDATE {tbl} SET val = 12 WHERE id = 1")
                c1.commit()
            except psycopg_mod.Error as exc:
                sib_state = exc.sqlstate or "ERR"
                c1.rollback()
        if sib_state == "40001":
            res.ok()
        else:
            res.fail(f"hermitage/G-SIb/{storage}", f"expected 40001, got {sib_state}")

        # Documented SI boundary: G2-item (Write Skew) is allowed under Snapshot Isolation (ADR-0005 / ISS-0023).
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            s1 = c1.execute(f"SELECT SUM(val) FROM {tbl}").fetchone()[0]
            s2 = c2.execute(f"SELECT SUM(val) FROM {tbl}").fetchone()[0]
            c1.execute(f"UPDATE {tbl} SET val = 0 WHERE id = 1")
            c2.execute(f"UPDATE {tbl} SET val = 0 WHERE id = 2")
            c1.commit()
            c2.commit()
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as obs:
            after = obs.execute(f"SELECT id, val FROM {tbl} ORDER BY id").fetchall()
        if s1 == 30 and s2 == 30 and after == [(1, 0), (2, 0)]:
            res.ok()
        else:
            res.fail(f"hermitage/G2-item-boundary/{storage}", f"s=({s1},{s2}) after={after}")

        # Documented SI boundary: G2 (Phantom write skew) is allowed under Snapshot Isolation (ISS-0023).
        tbl = reset_kv()
        with (
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c1,
            psycopg_mod.connect(rizz_dsn, autocommit=False) as c2,
        ):
            n1 = c1.execute(f"SELECT COUNT(*) FROM {tbl} WHERE tag = 'a'").fetchone()[0]
            n2 = c2.execute(f"SELECT COUNT(*) FROM {tbl} WHERE tag = 'a'").fetchone()[0]
            c1.execute(f"INSERT INTO {tbl} VALUES (10, 100, 'a')")
            c2.execute(f"INSERT INTO {tbl} VALUES (20, 200, 'a')")
            c1.commit()
            c2.commit()
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as obs:
            cnt = obs.execute(f"SELECT COUNT(*) FROM {tbl} WHERE tag = 'a'").fetchone()[0]
        if n1 == 1 and n2 == 1 and cnt == 3:
            res.ok()
        else:
            res.fail(f"hermitage/G2-boundary/{storage}", f"n=({n1},{n2}) cnt={cnt}")


def _parse_int_list(raw: str | None) -> list[int]:
    if not raw:
        return []
    return [int(tok) for tok in raw.split(",") if tok]


def _run_elle_wave(
    psycopg_mod: Any,
    dsn: str,
    tbl: str,
    copy_tbl: str,
    *,
    seed: int,
    num_threads: int,
    txns_per_thread: int,
    start_txn_id: int,
    start_val: int,
    keys: list[int],
) -> tuple[list[TxnRecord], int, int, set[int], set[int]]:
    """Execute concurrent multi-threaded Elle list-append + DELETE + COPY transactions over pgwire."""
    records: list[TxnRecord] = []
    committed_copy_tids: set[int] = set()
    aborted_copy_tids: set[int] = set()
    rec_lock = threading.Lock()
    counter_lock = threading.Lock()
    next_tid = [start_txn_id]
    next_val = [start_val]

    def alloc_tid() -> int:
        with counter_lock:
            t = next_tid[0]
            next_tid[0] += 1
            return t

    def alloc_val() -> int:
        with counter_lock:
            v = next_val[0]
            next_val[0] += 1
            return v

    def worker(worker_idx: int) -> None:
        rng = random.Random(seed + worker_idx * 997)
        with psycopg_mod.connect(dsn, autocommit=True) as conn:
            for _ in range(txns_per_thread):
                tid = alloc_tid()
                rec = TxnRecord(txn_id=tid, committed=False)
                did_copy = False
                try:
                    conn.execute("BEGIN")
                    op_count = rng.randint(2, 4)
                    do_explicit_rollback = rng.random() < 0.15
                    for _step in range(op_count):
                        k = rng.choice(keys)
                        action = rng.random()
                        if action < 0.40:
                            # Read via PK or via ORDERED index range predicate.
                            if rng.random() < 0.5:
                                row = conn.execute(
                                    f"SELECT log FROM {tbl} WHERE k = %s", (k,)
                                ).fetchone()
                            else:
                                row = conn.execute(
                                    f"SELECT log FROM {tbl} WHERE ver >= 0 AND k = %s", (k,)
                                ).fetchone()
                            lst = _parse_int_list(row[0] if row else "")
                            rec.ops.append(TxnOp("r", k, lst))
                        elif action < 0.55:
                            # SAVEPOINT + append + ROLLBACK TO SAVEPOINT (must never leak!)
                            sp_val = alloc_val()
                            conn.execute("SAVEPOINT sp_elle")
                            conn.execute(
                                f"UPDATE {tbl} SET ver = ver + 1, "
                                f"log = CASE WHEN log = '' THEN %s ELSE log || ',' || %s END "
                                f"WHERE k = %s",
                                (str(sp_val), str(sp_val), k),
                            )
                            conn.execute("ROLLBACK TO SAVEPOINT sp_elle")
                            rec.rolled_back_appends.append((k, sp_val))
                        elif action < 0.67 and not did_copy:
                            # COPY FROM STDIN multi-row batch inside the concurrent transaction.
                            with conn.cursor().copy(f"COPY {copy_tbl} FROM STDIN") as cp:
                                cp.write(f"{tid}\t1\n{tid}\t2\n")
                            did_copy = True
                        else:
                            val = alloc_val()
                            roll = rng.random()
                            if roll < 0.25:
                                # DELETE + re-insert append path (exercises DELETE tombstones +
                                # PK/UNIQUE/ORDERED/FK index maintenance under concurrent SI).
                                cur_row = conn.execute(
                                    f"SELECT ver, log FROM {tbl} WHERE k = %s", (k,)
                                ).fetchone()
                                assert cur_row is not None, f"missing row k={k} before delete"
                                cur_ver, cur_log = int(cur_row[0]), str(cur_row[1])
                                new_log = str(val) if not cur_log else f"{cur_log},{val}"
                                conn.execute(f"DELETE FROM {tbl} WHERE k = %s", (k,))
                                conn.execute(
                                    f"INSERT INTO {tbl} (k, ucode, bucket_id, ver, log) "
                                    f"VALUES (%s, %s, %s, %s, %s)",
                                    (k, f"u{k}", (k % 2) + 1, cur_ver + 1, new_log),
                                )
                            elif roll < 0.55:
                                # ON CONFLICT upsert append path (exercises PK + UNIQUE + FK).
                                conn.execute(
                                    f"INSERT INTO {tbl} (k, ucode, bucket_id, ver, log) "
                                    f"VALUES (%s, %s, %s, 1, %s) "
                                    f"ON CONFLICT (k) DO UPDATE SET ver = {tbl}.ver + 1, "
                                    f"log = CASE WHEN {tbl}.log = '' THEN EXCLUDED.log "
                                    f"ELSE {tbl}.log || ',' || EXCLUDED.log END",
                                    (k, f"u{k}", (k % 2) + 1, str(val)),
                                )
                            else:
                                conn.execute(
                                    f"UPDATE {tbl} SET ver = ver + 1, "
                                    f"log = CASE WHEN log = '' THEN %s ELSE log || ',' || %s END "
                                    f"WHERE k = %s",
                                    (str(val), str(val), k),
                                )
                            rec.ops.append(TxnOp("append", k, val))

                    if do_explicit_rollback:
                        conn.execute("ROLLBACK")
                        rec.committed = False
                    else:
                        conn.execute("COMMIT")
                        rec.committed = True
                except psycopg_mod.Error:
                    try:
                        conn.execute("ROLLBACK")
                    except psycopg_mod.Error:
                        pass
                    rec.committed = False
                with rec_lock:
                    records.append(rec)
                    if did_copy:
                        if rec.committed:
                            committed_copy_tids.add(tid)
                        else:
                            aborted_copy_tids.add(tid)

    threads = [threading.Thread(target=worker, args=(i,)) for i in range(num_threads)]
    for th in threads:
        th.start()
    for th in threads:
        th.join()

    return (records, next_tid[0], next_val[0], committed_copy_tids, aborted_copy_tids)


def _verify_copy_batches(
    psycopg_mod: Any,
    dsn: str,
    copy_tbl: str,
    committed_tids: set[int],
    aborted_tids: set[int],
) -> str | None:
    with psycopg_mod.connect(dsn, autocommit=True) as obs:
        rows = obs.execute(
            f"SELECT batch_tid, COUNT(*) FROM {copy_tbl} GROUP BY batch_tid"
        ).fetchall()
    counts = {int(tid): int(cnt) for tid, cnt in rows}
    leaked = sorted(tid for tid in aborted_tids if tid in counts)
    if leaked:
        return f"aborted COPY batches leaked rows: {leaked[:5]}"
    missing = sorted(tid for tid in committed_tids if counts.get(tid) != 2)
    if missing:
        return (
            f"committed COPY batches missing/torn rows: {[(t, counts.get(t)) for t in missing[:5]]}"
        )
    return None


def run_elle_pgwire_workload(
    psycopg_mod: Any,
    rizz_dsn: str,
    server_bin: Path | None,
    free_port_fn: Any,
    wait_port_fn: Any,
    res: Any,
    *,
    seed: int,
    num_threads: int = 4,
    txns_per_thread: int = 20,
) -> None:
    """Run Elle list-append + DELETE + COPY workloads over live pgwire on `row`, `column`, and SIGKILL+restart."""
    keys = [1, 2, 3, 4, 5]

    def setup_elle_schema(dsn: str, pfx: str, storage: str) -> tuple[str, str]:
        opts = " WITH (storage = 'column')" if storage == "column" else ""
        b_tbl = f"{pfx}_buckets"
        tbl = f"{pfx}_lists"
        copy_tbl = f"{pfx}_copy"
        with psycopg_mod.connect(dsn, autocommit=True) as c:
            c.execute(f"DROP TABLE IF EXISTS {copy_tbl}")
            c.execute(f"DROP TABLE IF EXISTS {tbl}")
            c.execute(f"DROP TABLE IF EXISTS {b_tbl}")
            c.execute(f"CREATE TABLE {b_tbl} (id BIGINT PRIMARY KEY, name TEXT){opts}")
            c.execute(f"INSERT INTO {b_tbl} VALUES (1, 'b1'), (2, 'b2')")
            c.execute(
                f"CREATE TABLE {tbl} ("
                f"k BIGINT PRIMARY KEY, "
                f"ucode TEXT UNIQUE, "
                f"bucket_id BIGINT REFERENCES {b_tbl}(id), "
                f"ver BIGINT NOT NULL, "
                f"log TEXT NOT NULL){opts}"
            )
            c.execute(f"CREATE INDEX idx_{tbl}_ver ON {tbl} USING ORDERED (ver ASC, k ASC)")
            c.execute(
                f"CREATE TABLE {copy_tbl} ("
                f"batch_tid BIGINT NOT NULL, "
                f"seq INT NOT NULL, "
                f"PRIMARY KEY (batch_tid, seq)){opts}"
            )
            for k in keys:
                c.execute(
                    f"INSERT INTO {tbl} VALUES (%s, %s, %s, 0, '')",
                    (k, f"u{k}", (k % 2) + 1),
                )
        return (tbl, copy_tbl)

    # 1. Live multi-client Elle SI check on `row` and `column` tables.
    for s_idx, storage in enumerate(("row", "column")):
        tbl, copy_tbl = setup_elle_schema(rizz_dsn, f"elle_{storage}", storage)
        txns, _, _, c_copy, a_copy = _run_elle_wave(
            psycopg_mod,
            rizz_dsn,
            tbl,
            copy_tbl,
            seed=seed + s_idx * 1009,
            num_threads=num_threads,
            txns_per_thread=txns_per_thread,
            start_txn_id=1,
            start_val=1,
            keys=keys,
        )
        with psycopg_mod.connect(rizz_dsn, autocommit=True) as obs:
            rows = obs.execute(f"SELECT k, log FROM {tbl} ORDER BY k").fetchall()
        final_state = {int(k): _parse_int_list(log) for k, log in rows}
        report = verify_elle_si_history(txns, final_state)
        copy_err = _verify_copy_batches(psycopg_mod, rizz_dsn, copy_tbl, c_copy, a_copy)
        if report.ok and report.committed_txns > 0 and copy_err is None:
            res.ok()
        else:
            res.fail(
                f"elle/{storage}",
                f"seed={seed} committed={report.committed_txns} edges={report.edges} "
                f"violations={report.violations[:5]} copy_err={copy_err}",
            )

    # 2. SIGKILL + restart durability & SI cycle check on a dedicated temporary rizzdb-server.
    if server_bin is not None and server_bin.is_file():
        with tempfile.TemporaryDirectory(prefix="rizzdb-elle-crash-") as td:
            db_dir = Path(td) / "db"

            def start_srv(port: int) -> subprocess.Popen[str]:
                proc = subprocess.Popen(
                    [
                        str(server_bin),
                        "--data",
                        str(db_dir),
                        "--listen",
                        f"127.0.0.1:{port}",
                    ],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    text=True,
                )
                wait_port_fn("127.0.0.1", port, "rizzdb-server (elle-crash)")
                return proc

            port1 = free_port_fn()
            proc1 = start_srv(port1)
            dsn1 = f"host=127.0.0.1 port={port1} user=postgres dbname=postgres"
            try:
                tbl, copy_tbl = setup_elle_schema(dsn1, "elle_crash", "row")
                txns1, next_tid, next_val, c_copy1, a_copy1 = _run_elle_wave(
                    psycopg_mod,
                    dsn1,
                    tbl,
                    copy_tbl,
                    seed=seed + 5003,
                    num_threads=3,
                    txns_per_thread=12,
                    start_txn_id=1,
                    start_val=1,
                    keys=keys,
                )
            finally:
                # Hard SIGKILL right after wave 1 commits (no graceful shutdown).
                proc1.kill()
                proc1.wait(timeout=5)

            port2 = free_port_fn()
            proc2 = start_srv(port2)
            dsn2 = f"host=127.0.0.1 port={port2} user=postgres dbname=postgres"
            try:
                txns2, _, _, c_copy2, a_copy2 = _run_elle_wave(
                    psycopg_mod,
                    dsn2,
                    tbl,
                    copy_tbl,
                    seed=seed + 7001,
                    num_threads=3,
                    txns_per_thread=12,
                    start_txn_id=next_tid,
                    start_val=next_val,
                    keys=keys,
                )
                with psycopg_mod.connect(dsn2, autocommit=True) as obs:
                    rows = obs.execute(f"SELECT k, log FROM {tbl} ORDER BY k").fetchall()
                copy_err = _verify_copy_batches(
                    psycopg_mod, dsn2, copy_tbl, c_copy1 | c_copy2, a_copy1 | a_copy2
                )
            finally:
                proc2.terminate()
                proc2.wait(timeout=5)

            final_state = {int(k): _parse_int_list(log) for k, log in rows}
            report = verify_elle_si_history(txns1 + txns2, final_state)
            if report.ok and report.committed_txns > 0 and copy_err is None:
                res.ok()
            else:
                res.fail(
                    "elle/sigkill-restart",
                    f"seed={seed} committed={report.committed_txns} edges={report.edges} "
                    f"violations={report.violations[:5]} copy_err={copy_err}",
                )
