#!/usr/bin/env python3
"""MS-0006's measurement protocol for the demo e-shop (docs/records/milestones/0006-demo-fast-and-robust.md).

Runs the protocol against a demo instance and prints one table per exit criterion (E1-E5);
`--out` writes every reading as JSON, which `report` prints again and compares with another
run. Standard library only.

Where the instance is and how a fresh one is made (`--target`):

- `cloudrun`: the deployed service. A fresh instance is a new revision (`gcloud run deploy` of
  its own image with `--update-env-vars=RIZZDB_MEASURE_START=...`), so the host needs gcloud
  with the right to deploy the service; each new instance reports its open time (E1) in /api/memory. The
  workflow `deploy-demo.yml` runs it so when started with `measure` (docs/user/guides/demo-shop.md).
- `local`: a binary this program starts itself (`--bin`, `--dir` with a seeded database), each
  start after a page-cache drop (`--drop-caches`) and, with `--limit`, under a cgroup of 1 CPU
  and 512 MiB like the deployed instance (`systemd-run --scope`), or `--cpus 1` pins it to one CPU (`taskset`) where there is no cgroup, as in a cloud session:
  the quick check of a change, not the criteria's figure.
- `url`: an instance already running (`--base`): no fresh starts, so only E3, E4 and E5.

Engine time is the sum of the response's `queries[].ms` (each operation's own measured time,
the query profile's total). Requests that write (cart, checkout) are not measured.

    scripts/demo-measure.py list
    scripts/demo-measure.py run --target url --base https://demo.rizzdb.com --only E3,E4
    scripts/demo-measure.py run --target local --bin target/release/rizzdb-demo-shop \\
        --dir /tmp/demo-1m --drop-caches --limit --out local.json
    scripts/demo-measure.py report local.json [--before older.json]
"""

from __future__ import annotations

import argparse
import concurrent.futures
import json
import os
import re
import statistics
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from dataclasses import dataclass

# ---- the protocol (fixed before the data, MS-0006) -----------------------------------------


@dataclass(frozen=True)
class Req:
    name: str
    kind: str  # "storefront", "analytics" or "preset"
    path: str
    sql: str | None = None  # a playground preset: POST /api/sql


def _get(name, path, kind="storefront"):
    return Req(name, kind, path)


def _sql(name, sql):
    return Req(name, "preset", "/api/sql", sql)


# The storefront requests a visitor's pages make (assets/app.js), the analytics page, and the
# playground's presets (SQL_PRESETS in assets/app.js, verbatim).
REQUESTS = (
    _get("categories", "/api/categories"),
    _get("home", "/api/products?limit=24"),
    _get("category", "/api/products?category=1&limit=24"),
    _get("category-price", "/api/products?category=1&sort=price&limit=24"),
    _get("category-filters", "/api/products?category=1&brand=NordTech&s2=64%20GB&limit=24"),
    _get("narrow-range", "/api/products?category=2&min_price=10000&max_price=12000&limit=24"),
    _get("wide-range", "/api/products?category=2&min_price=10000&max_price=90000&limit=24"),
    _get("search", "/api/products?q=headphones&limit=24"),
    _get("search-price", "/api/products?q=headphones&sort=price&limit=24"),
    _get("search-price-desc", "/api/products?q=headphones&sort=-price&limit=24"),
    _get("search-page-3", "/api/products?q=wireless&sort=id&after=2000&limit=24"),
    _get("suggest", "/api/suggest?q=head"),
    _get("product", "/api/products/123457?user_id=7"),
    _get("orders", "/api/orders?user_id=7&limit=30"),
    _get("analytics", "/api/analytics", "analytics"),
    _sql(
        "preset-category-price-stats",
        "SELECT c.name AS category, COUNT(*) AS products, MIN(p.price_cents)/100 AS min_usd, "
        "MAX(p.price_cents)/100 AS max_usd\nFROM products p\nJOIN categories c ON c.id = "
        "p.category_id\nGROUP BY c.name\nORDER BY products DESC",
    ),
    _sql(
        "preset-laptops-cpu-ram",
        "SELECT specs->>'processor' AS processor, specs->>'ram' AS ram, COUNT(*) AS models, "
        "AVG(price_cents) / 100.0 AS avg_usd\nFROM products\nWHERE category_id = 1 AND in_stock "
        "= true\nGROUP BY specs->>'processor', specs->>'ram'\nORDER BY models DESC\nLIMIT 20",
    ),
    _sql(
        "preset-explain-bitmap",
        "EXPLAIN SELECT id, name, price_cents FROM products WHERE category_id = 1 AND brand = "
        "'NordTech' AND specs->>'ram' = '64 GB'",
    ),
    _sql(
        "preset-explain-analyze-join",
        "EXPLAIN ANALYZE SELECT c.name AS category, SUM(oi.qty) AS units, "
        "SUM(oi.line_total_cents)/100 AS revenue_usd\nFROM order_items oi\nJOIN categories c "
        "ON c.id = oi.category_id\nGROUP BY c.name\nORDER BY revenue_usd DESC",
    ),
    _sql(
        "preset-top-cities",
        "SELECT u.city, COUNT(*) AS orders, SUM(o.total_cents)/100 AS revenue_usd\nFROM orders "
        "o\nJOIN users u ON u.id = o.user_id\nWHERE o.status != 'cancelled'\nGROUP BY "
        "u.city\nORDER BY revenue_usd DESC",
    ),
)

# E5: Phase 64's burst of 26 concurrent heavy requests (4 analytics, 4 "Category Price
# Stats", 2 "Laptops by CPU", 2 each of SELECT *, ORDER BY name, GROUP BY name and a 1M-row
# join, 4 searches, 4 listings), BURSTS times on a fresh instance.
_BY_NAME = {r.name: r for r in REQUESTS}
BURST = (
    *[_BY_NAME["analytics"]] * 4,
    *[_BY_NAME["preset-category-price-stats"]] * 4,
    *[_BY_NAME["preset-laptops-cpu-ram"]] * 2,
    *[_sql("select-all", "SELECT * FROM products")] * 2,
    *[_sql("order-by-name", "SELECT id, name, price_cents FROM products ORDER BY name")] * 2,
    *[_sql("group-by-name", "SELECT name, COUNT(*) AS n FROM products GROUP BY name")] * 2,
    *[
        _sql(
            "join-1m",
            "SELECT p.id, p.name, c.name AS category FROM products p JOIN categories "
            "c ON c.id = p.category_id",
        )
    ]
    * 2,
    _get("burst-search-1", "/api/products?q=headphones&limit=24"),
    _get("burst-search-2", "/api/products?q=wireless&sort=-price&limit=24"),
    _get("burst-search-3", "/api/products?q=laptop&sort=price&limit=24"),
    _get("burst-search-4", "/api/products?q=camera&limit=24"),
    _get("burst-list-1", "/api/products?limit=24"),
    _get("burst-list-2", "/api/products?category=3&sort=-rating&limit=24"),
    _get("burst-list-3", "/api/products?category=5&min_price=5000&max_price=50000&limit=24"),
    _get("burst-list-4", "/api/products?category=2&sort=price&after=20000_0&limit=24"),
)
BURSTS = 4
MIB = 1024 * 1024

TARGETS = {
    "E1": "median <= 3 s over 10 starts, every start <= 6 s",
    "E2": "<= 300 ms each",
    "E3": "<= 1.3 x its warm time",
    "E4": "storefront <= 40 ms, presets <= 150 ms (medians)",
    "E5": "peak RSS <= 480 MiB, every query answers or fails with the query-memory error, "
    "no restart",
}
E1_MEDIAN_MS, E1_MAX_MS, E1_STARTS = 3000.0, 6000.0, 10
E2_MS = 300.0
E3_RATIO = 1.3
E4_MS = {"storefront": 40.0, "preset": 150.0}
E5_PEAK = 480 * MIB
SAMPLE_S = 0.25  # E5: /api/memory sampled this often during the bursts
STARTS = 3  # E2: one reading of each first request per start, three starts
E3_READINGS = 3
E4_RUNS = 5


# ---- HTTP ----------------------------------------------------------------------------------


class Http:
    def __init__(self, base, timeout=180.0):
        self.base = base.rstrip("/")
        self.timeout = timeout

    def call(self, req):
        """(status, body as JSON or None, wall ms)."""
        url = self.base + req.path
        data = None
        headers = {"Accept": "application/json"}
        if req.sql is not None:
            data = json.dumps({"sql": req.sql}).encode()
            headers["Content-Type"] = "application/json"
        r = urllib.request.Request(
            url, data=data, headers=headers, method="POST" if data else "GET"
        )
        t0 = time.perf_counter()
        try:
            with urllib.request.urlopen(r, timeout=self.timeout) as resp:
                status, raw = resp.status, resp.read()
        except urllib.error.HTTPError as e:
            status, raw = e.code, e.read()
        wall = (time.perf_counter() - t0) * 1000.0
        try:
            body = json.loads(raw)
        except ValueError:
            body = None
        return status, body, wall

    def memory(self):
        st, body, _ = self.call(Req("memory", "-", "/api/memory"))
        if st != 200 or not isinstance(body, dict):
            raise RuntimeError(f"/api/memory answered {st}")
        return body


def engine_ms(body):
    """The sum of the response's operations' measured times."""
    if not isinstance(body, dict):
        return None
    qs = body.get("queries")
    if not isinstance(qs, list):
        return None
    return round(sum(float(q.get("ms", 0.0)) for q in qs), 3)


def profile_sum(body):
    """The operations' profiles added up: {"phases": {name: ms}, "counters": {name: n}}."""
    phases, counters = {}, {}
    for q in body.get("queries", []):
        prof = q.get("profile") or {}
        for ph in prof.get("phases", []):
            if isinstance(ph, list) and len(ph) >= 2:
                phases[ph[0]] = round(phases.get(ph[0], 0.0) + float(ph[1]), 3)
        for k, v in (prof.get("counters") or {}).items():
            if isinstance(v, (int, float)):
                counters[k] = counters.get(k, 0) + v
    return {"phases": phases, "counters": counters}


def reading(http, req):
    st, body, wall = http.call(req)
    if st != 200:
        err = body.get("error") if isinstance(body, dict) else None
        raise RuntimeError(f"{req.name}: HTTP {st} {err or ''}".strip())
    ms = engine_ms(body)
    if ms is None:
        raise RuntimeError(f"{req.name}: the response has no queries[]")
    return {"engine_ms": ms, "wall_ms": round(wall, 3), **profile_sum(body)}


# ---- fresh instances -----------------------------------------------------------------------


class UrlTarget:
    """An instance already running: no fresh starts."""

    fresh = False

    def __init__(self, base):
        self.http = Http(base)

    def start(self):
        raise RuntimeError("--target url cannot start a fresh instance")

    def stop(self):
        pass

    def open_times(self, starts):
        return starts


class LocalTarget:
    """A demo binary started by this program, on 127.0.0.1."""

    fresh = True
    # The deployed image's malloc settings (crates/rizzdb-demo-shop/Dockerfile).
    ENV = (
        ("MALLOC_ARENA_MAX", "2"),
        ("MALLOC_MMAP_THRESHOLD_", "131072"),
        ("MALLOC_TRIM_THRESHOLD_", "1048576"),
    )

    def __init__(self, binary, directory, port, drop_caches, limit, log, cpus=None):
        self.binary, self.dir, self.port = binary, directory, port
        self.drop_caches, self.limit, self.log = drop_caches, limit, log
        self.cpus = cpus
        self.http = Http(f"http://127.0.0.1:{port}")
        self.proc = None
        self.n = 0

    def _drop(self):
        subprocess.run(["sync"], check=True)
        with open("/proc/sys/vm/drop_caches", "w", encoding="utf-8") as f:
            f.write("3\n")

    def start(self):
        self.stop()
        if self.drop_caches:
            self._drop()
        self.n += 1
        argv = [self.binary, "--dir", self.dir, "--addr", f"127.0.0.1:{self.port}"]
        if self.limit:
            unit = f"demo-measure-{os.getpid()}-{self.n}"
            argv = [
                "systemd-run",
                "--scope",
                "--quiet",
                f"--unit={unit}",
                "-p",
                "MemoryMax=512M",
                "-p",
                "MemorySwapMax=0",
                "-p",
                "CPUQuota=100%",
                *argv,
            ]
        if self.cpus:
            argv = ["taskset", "-c", f"0-{self.cpus - 1}", *argv]
        env = dict(os.environ, **dict(self.ENV))
        t0 = time.time()
        self.proc = subprocess.Popen(
            argv, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, text=True
        )
        open_ms = None
        for line in self.proc.stdout:
            if self.log:
                self.log.write(line)
            m = re.search(r"DB ready \(([0-9.]+) ms\)", line)
            if m:
                open_ms = float(m.group(1))
            if "listening on" in line:
                break
        else:
            raise RuntimeError(f"the demo exited before listening ({self.proc.wait()})")
        # Keep draining its output so it never blocks on a full pipe.
        threading.Thread(target=self._drain, args=(self.proc,), daemon=True).start()
        mem = self.http.memory()
        return {
            "instance": mem["instance"],
            "open_ms": open_ms,
            "process_ms": round((time.time() - t0) * 1000.0, 1),
        }

    def _drain(self, proc):
        for line in proc.stdout:
            if self.log:
                self.log.write(line)

    def stop(self):
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.proc = None

    def open_times(self, starts):
        return starts


class CloudRunTarget:
    """The deployed service: a fresh instance is a new revision; its open time is the one the
    instance reports in /api/memory."""

    fresh = True

    def __init__(self, base, service, region, project, gcloud_extra):
        self.http = Http(base)
        self.service, self.region, self.project = service, region, project
        self.extra = gcloud_extra

    def _gcloud(self, *args):
        argv = ["gcloud", *args, f"--project={self.project}", *self.extra]
        p = subprocess.run(argv, capture_output=True, text=True, check=False)
        if p.returncode != 0:
            raise RuntimeError(f"{' '.join(argv)}: {p.stderr.strip()[-2000:]}")
        return p.stdout

    def start(self):
        before = None
        try:
            before = self.http.memory().get("instance")
        except (OSError, RuntimeError):
            pass
        nonce = f"{int(time.time())}-{os.getpid()}"
        # `run deploy` of the service's own image, as the deploy workflow does: its identity may
        # deploy the service but not list the project's revisions, which `services update` needs.
        image = self._gcloud(
            "run",
            "services",
            "describe",
            self.service,
            f"--region={self.region}",
            "--format=value(spec.template.spec.containers[0].image)",
        ).strip()
        self._gcloud(
            "run",
            "deploy",
            self.service,
            f"--region={self.region}",
            f"--image={image}",
            f"--update-env-vars=RIZZDB_MEASURE_START={nonce}",
            "--quiet",
        )
        rev = self._gcloud(
            "run",
            "services",
            "describe",
            self.service,
            f"--region={self.region}",
            "--format=value(status.latestReadyRevisionName)",
        ).strip()
        deadline = time.time() + 300
        while True:
            try:
                mem = self.http.memory()
                if mem.get("instance") != before:
                    return {
                        "instance": mem["instance"],
                        "revision": rev,
                        "open_ms": mem.get("open_ms"),
                    }
            except (OSError, RuntimeError):
                pass
            if time.time() > deadline:
                raise RuntimeError(f"no new instance of {rev} within 300 s")
            time.sleep(2)

    def stop(self):
        pass

    def open_times(self, starts):
        return starts


# ---- the criteria --------------------------------------------------------------------------


def say(text):
    print(text, file=sys.stderr, flush=True)


def selected(names):
    if not names:
        return list(REQUESTS)
    want = set(names.split(","))
    unknown = want - set(_BY_NAME)
    if unknown:
        raise SystemExit(f"unknown requests: {', '.join(sorted(unknown))}")
    return [r for r in REQUESTS if r.name in want]


def run_e2(target, reqs, starts_per, res):
    """E2 (and E1's starts): each request as the first one on a fresh instance."""
    for i in range(starts_per):
        for req in reqs:
            s = target.start()
            r = reading(target.http, req)
            s["first"] = req.name
            res["starts"].append(s)
            res["E2"].setdefault(req.name, []).append(r)
            say(f"E2 start {i + 1} {req.name}: {r['engine_ms']} ms (open {s.get('open_ms')} ms)")


def run_e1_extra(target, res):
    while len(res["starts"]) < E1_STARTS:
        s = target.start()
        s["first"] = None
        res["starts"].append(s)
        say(f"E1 start: open {s.get('open_ms')} ms")


def run_e3(target, reqs, res):
    """Each preset after the fixed sequence of the other storefront and analytics requests."""
    others = [r for r in REQUESTS if r.kind != "preset"]
    for req in [r for r in reqs if r.kind == "preset"]:
        for i in range(E3_READINGS):
            for o in others:
                reading(target.http, o)
            r = reading(target.http, req)
            res["E3"].setdefault(req.name, []).append(r)
            say(f"E3 {req.name} #{i + 1}: {r['engine_ms']} ms")


def run_e4(target, reqs, res):
    """Each request once to warm up, then five times in a row."""
    for req in reqs:
        reading(target.http, req)
        rs = [reading(target.http, req) for _ in range(E4_RUNS)]
        res["E4"][req.name] = rs
        say(f"E4 {req.name}: {[x['engine_ms'] for x in rs]}")


def run_e5(target, res):
    """BURSTS bursts of the 26 heavy requests at once on a fresh instance."""
    if target.fresh:
        target.start()
    before = target.http.memory()
    outcomes = []
    samples, stop = [], threading.Event()

    def sample():
        t0 = time.time()
        while not stop.is_set():
            try:
                m = target.http.memory()
                cg = m.get("cgroup") or {}
                samples.append(
                    {
                        "t": round(time.time() - t0, 2),
                        "instance": m.get("instance"),
                        "rss": m.get("rss_bytes"),
                        "cgroup": cg.get("current"),
                        "stat": cg.get("stat"),
                    }
                )
            except (OSError, RuntimeError, ValueError):
                samples.append({"t": round(time.time() - t0, 2), "error": True})
            stop.wait(SAMPLE_S)

    sampler = threading.Thread(target=sample, daemon=True)
    sampler.start()
    for b in range(BURSTS):
        with concurrent.futures.ThreadPoolExecutor(len(BURST)) as pool:
            futs = [pool.submit(target.http.call, req) for req in BURST]
            for req, fut in zip(BURST, futs):
                try:
                    st, body, wall = fut.result()
                    err = body.get("error", "") if isinstance(body, dict) else ""
                except OSError as e:
                    st, err, wall = None, f"{type(e).__name__}: {e}", None
                ok = st == 200 or (st == 503 and "memory" in err)
                outcomes.append(
                    {
                        "burst": b + 1,
                        "request": req.name,
                        "status": st,
                        "ok": ok,
                        "error": err[:200] if st != 200 else "",
                        "wall_ms": round(wall, 1) if wall else None,
                    }
                )
        say(
            f"E5 burst {b + 1}: {sum(o['status'] == 200 for o in outcomes[-len(BURST) :])} "
            f"answered, {sum(o['status'] == 503 for o in outcomes[-len(BURST) :])} refused"
        )
    stop.set()
    sampler.join()
    after = target.http.memory()
    cg = [x for x in samples if x.get("cgroup") is not None]
    top = max(cg, key=lambda x: x["cgroup"]) if cg else None
    res["E5"] = {
        "instance_before": before["instance"],
        "instance_after": after["instance"],
        "rss_before": before.get("rss_bytes"),
        "rss_after": after.get("rss_bytes"),
        "peak_rss": after.get("peak_rss_bytes"),
        "cpus": before.get("cpus"),
        "cgroup_before": before.get("cgroup"),
        "cgroup_after": after.get("cgroup"),
        "cgroup_peak_sampled": top,
        "samples": samples,
        "requests": outcomes,
    }
    if top:
        say(
            f"E5 sampled cgroup peak {top['cgroup'] / MIB:.1f} MiB at {top['t']} s: "
            f"{top.get('stat')}"
        )


# ---- tables --------------------------------------------------------------------------------


def med(xs):
    xs = [x for x in xs if x is not None]
    return round(statistics.median(xs), 1) if xs else None


def verdict(ok):
    return "n/a" if ok is None else ("met" if ok else "MISSED")


def table(title, head, rows):
    out = [
        f"\n## {title}\n",
        "| " + " | ".join(head) + " |",
        "| " + " | ".join("---" for _ in head) + " |",
    ]
    out += ["| " + " | ".join("" if c is None else str(c) for c in r) + " |" for r in rows]
    return "\n".join(out)


def e4_medians(res):
    return {n: med([x["engine_ms"] for x in rs]) for n, rs in res.get("E4", {}).items()}


def criteria(res):
    """{criterion: (verdict, rows)}: one table each; a criterion without readings is n/a."""
    kinds = {r.name: r.kind for r in REQUESTS}
    out = {}
    opens = [s["open_ms"] for s in res.get("starts", []) if s.get("open_ms") is not None]
    if opens:
        ok = (
            len(opens) >= E1_STARTS
            and statistics.median(opens) <= E1_MEDIAN_MS
            and max(opens) <= E1_MAX_MS
        )
        out["E1"] = (
            verdict(ok),
            [
                [
                    "open (ms)",
                    len(opens),
                    med(opens),
                    round(min(opens), 1),
                    round(max(opens), 1),
                    verdict(ok),
                ]
            ],
        )
    if res.get("E2"):
        rows, oks = [], []
        for name, rs in res["E2"].items():
            m = med([x["engine_ms"] for x in rs])
            ok = m <= E2_MS
            oks.append(ok)
            rows.append(
                [name, kinds.get(name), ", ".join(str(x["engine_ms"]) for x in rs), m, verdict(ok)]
            )
        out["E2"] = (verdict(all(oks)), rows)
    warm = e4_medians(res)
    if res.get("E3"):
        rows, oks = [], []
        for name, rs in res["E3"].items():
            m = med([x["engine_ms"] for x in rs])
            w = warm.get(name)
            ratio = round(m / w, 2) if w else None
            ok = None if ratio is None else ratio <= E3_RATIO
            oks.append(ok)
            rows.append(
                [name, ", ".join(str(x["engine_ms"]) for x in rs), m, w, ratio, verdict(ok)]
            )
        out["E3"] = (verdict(None if None in oks else all(oks)), rows)
    if res.get("E4"):
        rows, oks = [], []
        for name, rs in res["E4"].items():
            m = warm[name]
            limit = E4_MS.get(kinds.get(name))
            ok = None if limit is None else m <= limit
            if ok is not None:
                oks.append(ok)
            rows.append(
                [
                    name,
                    kinds.get(name),
                    ", ".join(str(x["engine_ms"]) for x in rs),
                    m,
                    limit,
                    verdict(ok),
                ]
            )
        out["E4"] = (verdict(all(oks)), rows)
    e5 = res.get("E5")
    if e5:
        reqs = e5["requests"]
        bad = [r for r in reqs if not r["ok"]]
        restarted = e5["instance_before"] != e5["instance_after"]
        peak = e5.get("peak_rss")
        ok = peak is not None and peak <= E5_PEAK and not bad and not restarted
        out["E5"] = (
            verdict(ok),
            [
                [
                    len(reqs),
                    sum(r["status"] == 200 for r in reqs),
                    sum(r["status"] == 503 and r["ok"] for r in reqs),
                    len(bad),
                    "yes" if restarted else "no",
                    None if peak is None else round(peak / MIB, 1),
                    round(cgp["cgroup"] / MIB, 1)
                    if (cgp := e5.get("cgroup_peak_sampled"))
                    else None,
                    verdict(ok),
                ]
            ],
        )
    return out


HEADS = {
    "E1": ["", "starts", "median", "min", "max", "verdict"],
    "E2": ["request", "kind", "readings (ms)", "median", "verdict"],
    "E3": ["preset", "readings (ms)", "median", "warm median (E4)", "ratio", "verdict"],
    "E4": ["request", "kind", "readings (ms)", "median", "target", "verdict"],
    "E5": [
        "requests",
        "answered",
        "refused (memory)",
        "other",
        "restart",
        "peak RSS (MiB)",
        "cgroup peak, sampled (MiB)",
        "verdict",
    ],
}


def report(res, before=None):
    lines = [
        f"# Demo measurement: {res.get('meta', {}).get('label', '')}",
        "",
        json.dumps(res.get("meta", {}), sort_keys=True),
    ]
    cur = criteria(res)
    old = criteria(before) if before else {}
    for c in ("E1", "E2", "E3", "E4", "E5"):
        if c in cur:
            lines.append(table(f"{c}: {TARGETS[c]} -- {cur[c][0]}", HEADS[c], cur[c][1]))
    if before:
        lines.append(
            table(
                "Before and after (medians, ms; E5 peak RSS in MiB)",
                ["criterion", "item", "before", "after"],
                compare(old, cur),
            )
        )
    lines.append(
        table(
            "Summary",
            ["criterion", "verdict"],
            [[c, cur[c][0]] for c in ("E1", "E2", "E3", "E4", "E5") if c in cur],
        )
    )
    return "\n".join(lines) + "\n"


def compare(old, cur):
    # The median's column in each criterion's rows.
    col = {"E1": 2, "E2": 3, "E3": 2, "E4": 3, "E5": 5}
    rows = []
    for c in ("E1", "E2", "E3", "E4", "E5"):
        if c not in cur:
            continue
        before = {r[0]: r[col[c]] for r in old.get(c, ("", []))[1]}
        for r in cur[c][1]:
            rows.append([c, r[0], before.get(r[0]), r[col[c]]])
    return rows


# ---- main ----------------------------------------------------------------------------------


def make_target(a):
    if a.target == "url":
        return UrlTarget(a.base)
    if a.target == "local":
        log = open(a.server_log, "a", encoding="utf-8") if a.server_log else None  # noqa: SIM115 (open for the run's lifetime)
        return LocalTarget(a.bin, a.dir, a.port, a.drop_caches, a.limit, log, a.cpus)
    extra = [f"--billing-project={a.billing_project}"] if a.billing_project else []
    return CloudRunTarget(a.base, a.service, a.region, a.project, extra)


def cmd_run(a):
    only = set((a.only or "E1,E2,E3,E4,E5").split(","))
    target = make_target(a)
    if not target.fresh and only & {"E1", "E2"}:
        raise SystemExit("E1 and E2 need fresh instances: --target local or cloudrun")
    reqs = selected(a.requests)
    res = {
        "meta": {
            "label": a.label,
            "target": a.target,
            "base": target.http.base,
            "started": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "only": sorted(only),
            "starts_per_request": a.starts,
        },
        "starts": [],
        "E2": {},
        "E3": {},
        "E4": {},
    }
    try:
        if "E2" in only:
            run_e2(target, reqs, a.starts, res)
        if "E1" in only:
            run_e1_extra(target, res)
        if only & {"E3", "E4"}:
            if target.fresh:
                target.start()
            # E3's ratio needs the warm medians: E4 runs first, on the same instance.
            run_e4(target, reqs, res)
            if "E3" in only:
                run_e3(target, reqs, res)
        if "E5" in only:
            run_e5(target, res)
    finally:
        target.stop()
        res["starts"] = target.open_times(res["starts"])
        if a.out:
            with open(a.out, "w", encoding="utf-8") as f:
                json.dump(res, f, indent=1, sort_keys=True)
    if "E4" not in only:
        res.pop("E4")
    text = report(res)
    print(text)
    if a.report:
        with open(a.report, "w", encoding="utf-8") as f:
            f.write(text)
    return 0


def cmd_report(a):
    with open(a.file, encoding="utf-8") as f:
        res = json.load(f)
    before = None
    if a.before:
        with open(a.before, encoding="utf-8") as f:
            before = json.load(f)
    print(report(res, before))
    return 0


def cmd_list(_a):
    for r in REQUESTS:
        print(f"{r.name:32} {r.kind:11} {r.path}" + (f"  {r.sql!r}" if r.sql else ""))
    print(f"\nE5 burst ({len(BURST)} at once, {BURSTS} times):")
    for r in BURST:
        print(f"  {r.name}")
    return 0


def parse(argv):
    p = argparse.ArgumentParser(description=__doc__.split("\n", 1)[0])
    sub = p.add_subparsers(dest="cmd", required=True)
    sub.add_parser("list", help="the measured requests")
    r = sub.add_parser("run", help="run the protocol")
    r.add_argument("--target", choices=("url", "local", "cloudrun"), required=True)
    r.add_argument("--base", default="https://demo.rizzdb.com")
    r.add_argument("--only", help="criteria to measure, e.g. E3,E4 (default: all)")
    r.add_argument("--requests", help="names of the requests to measure (default: all)")
    r.add_argument("--starts", type=int, default=STARTS, help="E2's starts per request")
    r.add_argument("--label", default="")
    r.add_argument("--out", help="the readings as JSON")
    r.add_argument("--report", help="the tables as Markdown")
    r.add_argument("--bin", help="local: the rizzdb-demo-shop binary")
    r.add_argument("--dir", help="local: the seeded database's directory")
    r.add_argument("--port", type=int, default=18080)
    r.add_argument("--drop-caches", action="store_true", help="local: before each start")
    r.add_argument("--limit", action="store_true", help="local: 1 CPU, 512 MiB (systemd-run)")
    r.add_argument("--server-log", help="local: append the server's output here")
    r.add_argument(
        "--cpus",
        type=int,
        help="local: pin the server to this many CPUs (taskset), where --limit has no cgroup",
    )
    r.add_argument("--service", default="rizzdb-demo-shop")
    r.add_argument("--region", default="europe-west1")
    r.add_argument("--project", default="jsedlacek-nexdb-bench")
    r.add_argument("--billing-project")
    rep = sub.add_parser("report", help="print a run's tables again")
    rep.add_argument("file")
    rep.add_argument("--before", help="an earlier run to compare with")
    a = p.parse_args(argv)
    if a.cmd == "run" and a.target == "local" and not (a.bin and a.dir):
        p.error("--target local needs --bin and --dir")
    return a


def main(argv):
    a = parse(argv)
    return {"list": cmd_list, "run": cmd_run, "report": cmd_report}[a.cmd](a)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
