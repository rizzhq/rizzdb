"""Black-box SIGKILL durability + atomicity + index-consistency probe.

Usage: python3 docs/reviews/2026-12-12-claude/crash_bank.py [--storage row|column] [--rounds N] [--seed S]

Workers move money between accounts and append a ledger row in the same explicit
transaction; a side worker churns DDL (CREATE/DROP INDEX) and CHECKPOINT/COMPACT.
The server is SIGKILLed at a random moment each round, restarted, and checked:
  * sum(balance) is unchanged (atomicity),
  * every transfer whose COMMIT was acknowledged has its ledger row (durability),
  * no ledger row exists for a transfer whose COMMIT definitely failed,
  * balances equal the initial balance plus the ledger's net effect,
  * index paths (ordered / unique / bitmap / fulltext) agree with full scans.
"""

from __future__ import annotations

import argparse
import random
import sys
import threading
import time

import psycopg

from common import Rizz

ACCOUNTS = 40
INITIAL = 1000


def setup(rz: Rizz, storage: str) -> None:
    c = rz.connect()
    c.execute(
        f"CREATE TABLE acct (id int PRIMARY KEY, balance bigint NOT NULL CHECK (balance >= -1000000), "
        f"tag text NOT NULL) WITH (storage = '{storage}')"
    )
    c.execute(
        f"CREATE TABLE ledger (id bigint PRIMARY KEY, src int NOT NULL REFERENCES acct(id), dst int NOT NULL, "
        f"amount int NOT NULL, token text NOT NULL UNIQUE, note text NOT NULL) WITH (storage = '{storage}')"
    )
    c.execute("CREATE INDEX ledger_src ON ledger USING ORDERED (src ASC, id DESC)")
    c.execute("CREATE INDEX ledger_bm ON ledger USING BITMAP (dst)")
    c.execute("CREATE INDEX ledger_fts ON ledger USING FULLTEXT (note)")
    for i in range(ACCOUNTS):
        c.execute("INSERT INTO acct VALUES (%s, %s, %s)", (i, INITIAL, f"t{i % 5}"))
    c.close()


class State:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.acked: dict[int, tuple[int, int, int]] = {}
        self.failed: set[int] = set()
        self.unknown: dict[int, tuple[int, int, int]] = {}
        self.next_id = 1
        self.stop = False

    def alloc(self) -> int:
        with self.lock:
            i = self.next_id
            self.next_id += 1
            return i


def worker(rz: Rizz, st: State, seed: int) -> None:
    rnd = random.Random(seed)
    try:
        c = rz.connect(autocommit=True)
    except psycopg.Error:
        return
    while not st.stop:
        lid = st.alloc()
        src, dst = rnd.sample(range(ACCOUNTS), 2)
        amt = rnd.randint(1, 50)
        in_commit = False
        try:
            c.execute("BEGIN")
            c.execute("UPDATE acct SET balance = balance - %s WHERE id = %s", (amt, src))
            c.execute("UPDATE acct SET balance = balance + %s WHERE id = %s", (amt, dst))
            c.execute(
                "INSERT INTO ledger VALUES (%s, %s, %s, %s, %s, %s)",
                (lid, src, dst, amt, f"tok{lid}", f"transfer w{seed} word{lid % 7} from{src} to{dst}"),
            )
            in_commit = True
            c.execute("COMMIT")
            with st.lock:
                st.acked[lid] = (src, dst, amt)
        except psycopg.OperationalError:
            with st.lock:
                if in_commit:
                    st.unknown[lid] = (src, dst, amt)
                else:
                    st.failed.add(lid)
            return
        except psycopg.Error:
            with st.lock:
                st.failed.add(lid)
            try:
                c.execute("ROLLBACK")
            except psycopg.Error:
                return


def churn(rz: Rizz, st: State, seed: int) -> None:
    rnd = random.Random(seed)
    try:
        c = rz.connect()
    except psycopg.Error:
        return
    n = 0
    while not st.stop:
        n += 1
        try:
            op = rnd.choice(["idx", "checkpoint", "compact", "sleep"])
            if op == "idx":
                c.execute(f"CREATE INDEX churn_{seed}_{n} ON ledger USING ORDERED (amount ASC, id ASC)")
                time.sleep(rnd.random() * 0.05)
                c.execute(f"DROP INDEX churn_{seed}_{n}")
            elif op == "checkpoint":
                c.execute("CHECKPOINT")
            elif op == "compact":
                c.execute("COMPACT")
            else:
                time.sleep(rnd.random() * 0.05)
        except psycopg.OperationalError:
            return
        except psycopg.Error:
            pass


def verify(rz: Rizz, st: State, problems: list[str], rnd_tag: str) -> None:
    c = rz.connect()
    total = c.execute("SELECT sum(balance), count(*) FROM acct").fetchone()
    if total != (ACCOUNTS * INITIAL, ACCOUNTS):
        problems.append(f"{rnd_tag}: sum(balance), count = {total}")
    rows = c.execute("SELECT id, src, dst, amount, token FROM ledger").fetchall()
    present = {r[0]: (r[1], r[2], r[3]) for r in rows}
    if len(present) != len(rows):
        problems.append(f"{rnd_tag}: duplicate ledger ids")
    for lid, t in st.acked.items():
        if present.get(lid) != t:
            problems.append(f"{rnd_tag}: ACKED ledger {lid} lost or changed: {present.get(lid)} != {t}")
    for lid in st.failed:
        if lid in present:
            problems.append(f"{rnd_tag}: failed/rolled-back ledger {lid} is present")
    # unknown outcomes resolve either way; fold survivors into acked for later rounds
    for lid, t in list(st.unknown.items()):
        if lid in present:
            st.acked[lid] = t
        else:
            st.failed.add(lid)
    st.unknown.clear()
    extra = set(present) - set(st.acked)
    if extra:
        problems.append(f"{rnd_tag}: ledger rows never attempted/committed: {sorted(extra)[:5]}")
    expect = dict.fromkeys(range(ACCOUNTS), INITIAL)
    for src, dst, amt in present.values():
        expect[src] -= amt
        expect[dst] += amt
    got = dict(c.execute("SELECT id, balance FROM acct").fetchall())
    if got != expect:
        bad = [(k, got.get(k), v) for k, v in expect.items() if got.get(k) != v][:5]
        problems.append(f"{rnd_tag}: balances disagree with ledger (id, got, expected): {bad}")
    # index paths vs full scan
    for src in (0, 7, 19):
        via_idx = c.execute("SELECT id FROM ledger WHERE src = %s ORDER BY id DESC", (src,)).fetchall()
        want = sorted((i for i, t in present.items() if t[0] == src), reverse=True)
        if [r[0] for r in via_idx] != want:
            problems.append(f"{rnd_tag}: ordered index src={src} mismatch ({len(via_idx)} vs {len(want)})")
    for dst in (1, 13):
        n = c.execute("SELECT count(*) FROM ledger WHERE dst = %s", (dst,)).fetchone()[0]
        want_n = sum(1 for t in present.values() if t[1] == dst)
        if n != want_n:
            problems.append(f"{rnd_tag}: bitmap index dst={dst} count {n} != {want_n}")
    for w in ("word3", "from7"):
        n = c.execute("SELECT count(*) FROM ledger WHERE fts_match(%s)", (w,)).fetchone()[0]
        if w == "word3":
            want_n = sum(1 for i in present if i % 7 == 3)
        else:
            want_n = sum(1 for t in present.values() if t[0] == 7)
        if n != want_n:
            problems.append(f"{rnd_tag}: fulltext '{w}' count {n} != {want_n}")
    for lid in list(present)[:50]:
        r = c.execute("SELECT id FROM ledger WHERE token = %s", (f"tok{lid}",)).fetchall()
        if r != [(lid,)]:
            problems.append(f"{rnd_tag}: unique index lookup tok{lid} -> {r}")
    try:
        c.execute("INSERT INTO ledger VALUES (%s, 0, 1, 1, %s, 'dup')", (10**12, f"tok{next(iter(present))}"))
        problems.append(f"{rnd_tag}: duplicate token accepted after recovery")
        c.execute("DELETE FROM ledger WHERE id = %s", (10**12,))
    except (psycopg.Error, StopIteration):
        pass
    c.close()


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--storage", default="row")
    ap.add_argument("--rounds", type=int, default=8)
    ap.add_argument("--seed", type=int, default=1)
    ap.add_argument("--workers", type=int, default=6)
    a = ap.parse_args()
    rnd = random.Random(a.seed)
    rz = Rizz("--allow-maintenance")
    setup(rz, a.storage)
    st = State()
    problems: list[str] = []
    for r in range(a.rounds):
        st.stop = False
        ths = [threading.Thread(target=worker, args=(rz, st, a.seed * 1000 + r * 10 + i)) for i in range(a.workers)]
        ths.append(threading.Thread(target=churn, args=(rz, st, r)))
        for t in ths:
            t.start()
        time.sleep(rnd.uniform(0.3, 2.5))
        rz.kill9()
        st.stop = True
        for t in ths:
            t.join()
        try:
            rz.start()
        except RuntimeError:
            problems.append(f"round {r}: server failed to restart: {rz.log_tail(5)}")
            break
        verify(rz, st, problems, f"round {r}")
        print(f"round {r}: acked={len(st.acked)} failed={len(st.failed)} problems={len(problems)}", flush=True)
    for p in problems[:40]:
        print("PROBLEM:", p)
    print("RESULT:", "FAIL" if problems else "PASS", f"storage={a.storage} seed={a.seed}")
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
