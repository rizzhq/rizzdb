#!/usr/bin/env python3
"""First-request measurements on a fresh Cloud Run instance, outside the production service.

The image is the demo's (its binary and its pre-seeded /data, unchanged) plus a DuckDB file
holding the same products and categories. Run as a Cloud Run job: each task is a fresh
instance and runs one mode, chosen by CLOUD_RUN_TASK_INDEX (`modes_for`), and prints one
JSON line `{"bench": mode, ...}` to the log.

Modes:
- `rizz-NAME`: starts the demo server, makes NAME as its first request, reports the query
  profile (engine ms, file reads) and the open time.
- `duck-NAME`: opens the DuckDB file in this process (one thread) and runs NAME: the first run
  and a second, warm one.
- `probe-scatter`: READS preads of CHUNK bytes spread evenly over /data's run files (the shape
  of a two-column scan of a wide table); then the same reads again (page cache).
- `probe-contig`: the same bytes as one contiguous range, in CHUNK reads and again as one read.
- `probe-stride`: STRIDE_READS small reads at each distance of STRIDES apart, each distance in a
  file of its own (how far apart two reads must be to cost two first touches).
- `probe-touch`: on TOUCH_THREADS threads, 1, 2, 4 and 8 reads 1 MiB apart in each of TOUCH_FILES
  files (other files for each count): what a scan costs by the regions it touches per file.
- `probe-stream`: STREAM_MB of the run files in 1 MiB reads (the disk's sequential rate).

`bench.py build` (at image build): exports products and categories from the demo server
through /api/sql and loads them into DuckDB.
"""

import glob
import http.client
import json
import os
import shutil
import subprocess
import sys
import time

DATA = os.environ.get("BENCH_DATA", "/data")
DUCK = os.environ.get("BENCH_DUCK", "/duck/duck.db")
BIN = os.environ.get("BENCH_BIN", "/usr/local/bin/rizzdb-demo-shop")
PORT = 18080
READS = 800
CHUNK = 2300
STREAM_MB = 64
STRIDES = (16 << 10, 64 << 10, 256 << 10, 1 << 20, 4 << 20)
STRIDE_READS = 12
TOUCH_FILES = 13
TOUCH_THREADS = 8
TOUCH_COUNTS = (1, 2, 4, 8)
REPEATS = 3

# The playground presets (assets/app.js, as scripts/demo-measure.py) and one storefront request.
STATS = (
    "SELECT c.name AS category, COUNT(*) AS products, MIN(p.price_cents)/100 AS min_usd, "
    "MAX(p.price_cents)/100 AS max_usd\nFROM products p\nJOIN categories c ON c.id = "
    "p.category_id\nGROUP BY c.name\nORDER BY products DESC"
)
LAPTOPS = (
    "SELECT specs->>'processor' AS processor, specs->>'ram' AS ram, COUNT(*) AS models, "
    "AVG(price_cents) / 100.0 AS avg_usd\nFROM products\nWHERE category_id = 1 AND in_stock = true"
    "\nGROUP BY specs->>'processor', specs->>'ram'\nORDER BY models DESC\nLIMIT 20"
)
POINT = "SELECT * FROM products WHERE id = 123457"
SQL = {"stats": STATS, "laptops": LAPTOPS, "point": POINT}
GETS = {
    "search-price-desc": "/api/products?q=headphones&sort=-price&limit=24",
    "analytics": "/api/analytics",
}

MODES = (
    "rizz-stats",
    "rizz-laptops",
    "rizz-point",
    "rizz-search-price-desc",
    "rizz-analytics",
    "duck-stats",
    "duck-laptops",
    "duck-point",
    "probe-scatter",
    "probe-contig",
    "probe-stream",
    "probe-stride",
    "probe-touch",
)


def modes_for(index, modes=MODES, repeats=REPEATS):
    """The mode of task `index`: each mode `repeats` times, the modes interleaved."""
    if not 0 <= index < len(modes) * repeats:
        raise ValueError(f"task index {index} outside {len(modes)} modes x {repeats}")
    return modes[index % len(modes)]


def ms(since):
    return round((time.perf_counter() - since) * 1000, 3)


# ---- the demo server ---------------------------------------------------------------------------


def start_server(data):
    """Starts the demo server on `data`; returns (process, its 'DB ready' line)."""
    p = subprocess.Popen(
        [BIN, "--addr", f"127.0.0.1:{PORT}", "--dir", data],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
    )
    ready = p.stdout.readline().strip()
    listening = p.stdout.readline().strip()
    if "listening" not in listening:
        raise RuntimeError(f"server did not start: {ready!r} {listening!r}")
    return p, ready


def request(path, sql=None):
    """One request on a new connection; returns (parsed JSON, wall ms)."""
    conn = http.client.HTTPConnection("127.0.0.1", PORT, timeout=300)
    t = time.perf_counter()
    if sql is None:
        conn.request("GET", path, headers={"Connection": "close"})
    else:
        conn.request(
            "POST",
            "/api/sql",
            body=json.dumps({"sql": sql}),
            headers={"Content-Type": "application/json", "Connection": "close"},
        )
    body = conn.getresponse().read()
    wall = ms(t)
    conn.close()
    return json.loads(body), wall


def profile_of(answer):
    """The summed query profile of an API answer: engine ms, counters, phases."""
    queries = answer.get("queries") or []
    counters, phases = {}, {}
    for q in queries:
        prof = q.get("profile") or {}
        for k, v in (prof.get("counters") or {}).items():
            counters[k] = counters.get(k, 0) + v
        for name, t, _n in prof.get("phases") or []:
            phases[name] = round(phases.get(name, 0) + t, 3)
    return {
        "engine_ms": round(sum(q.get("ms", 0) for q in queries), 3),
        "counters": counters,
        "phases": phases,
    }


def run_rizz(name):
    p, ready = start_server(DATA)
    try:
        time.sleep(1.0)  # as a deployed instance: ready, then the first request
        first, wall = request(GETS.get(name, "/api/sql"), SQL.get(name))
        warm, warm_wall = request(GETS.get(name, "/api/sql"), SQL.get(name))
    finally:
        p.terminate()
        p.wait()
    out = {"ready": ready, "wall_ms": wall, **profile_of(first)}
    out["warm_engine_ms"] = profile_of(warm)["engine_ms"]
    out["warm_wall_ms"] = warm_wall
    return out


# ---- DuckDB ------------------------------------------------------------------------------------


def run_duck(name):
    import duckdb

    t = time.perf_counter()
    con = duckdb.connect(DUCK, read_only=True, config={"threads": 1})
    con.execute("SELECT 42").fetchall()
    opened = ms(t)
    t = time.perf_counter()
    rows = con.execute(SQL[name]).fetchall()
    first = ms(t)
    t = time.perf_counter()
    con.execute(SQL[name]).fetchall()
    warm = ms(t)
    return {
        "open_ms": opened,
        "first_ms": first,
        "warm_ms": warm,
        "rows": len(rows),
        "file_bytes": os.path.getsize(DUCK),
        "version": duckdb.__version__,
    }


# ---- the image's disk --------------------------------------------------------------------------


def run_files():
    """The run files of /data, largest first: (path, size)."""
    files = [(f, os.path.getsize(f)) for f in glob.glob(os.path.join(DATA, "*.run"))]
    return sorted(files, key=lambda f: (-f[1], f[0]))


def scatter_plan(files, reads, chunk):
    """`reads` (path, offset) pairs spread evenly over the files' bytes."""
    total = sum(size for _, size in files)
    plan = []
    for i in range(reads):
        at = total * i // reads
        for path, size in files:
            if at < size:
                plan.append((path, min(at, max(size - chunk, 0))))
                break
            at -= size
    return plan


def timed_reads(plan, chunk):
    """Reads `chunk` bytes at each (path, offset); returns total ms and the slowest reads."""
    fds, times = {}, []
    t0 = time.perf_counter()
    for path, off in plan:
        fd = fds.get(path)
        if fd is None:
            fd = fds[path] = os.open(path, os.O_RDONLY)
        t = time.perf_counter()
        os.pread(fd, chunk, off)
        times.append(ms(t))
    total = ms(t0)
    for fd in fds.values():
        os.close(fd)
    times.sort()
    return {
        "ms": total,
        "reads": len(plan),
        "files": len(fds),
        "p50_ms": times[len(times) // 2],
        "max_ms": times[-1],
    }


def stride_plans(files, strides=STRIDES, reads=STRIDE_READS, chunk=CHUNK):
    """Per stride, a file of its own (the largest first for the widest stride) and the offsets
    of up to `reads` reads `stride` apart that fit in it: [(stride, path, [offset])]."""
    plans = []
    for (path, size), stride in zip(files, sorted(strides, reverse=True)):
        offsets = [i * stride for i in range(reads) if i * stride + chunk <= size]
        plans.append((stride, path, offsets))
    return plans


def touch_plans(files, counts=TOUCH_COUNTS, per=TOUCH_FILES, step=1 << 20, chunk=CHUNK):
    """Per count, `per` files of its own and `count` offsets `step` apart in each (those that
    fit): [(count, [(path, offset)])]."""
    plans = []
    for i, count in enumerate(counts):
        plan = [
            (path, k * step)
            for path, size in files[i * per : (i + 1) * per]
            for k in range(count)
            if k * step + chunk <= size
        ]
        plans.append((count, plan))
    return plans


def run_probe(kind):
    files = run_files()
    out = {"run_files": len(files), "run_bytes": sum(s for _, s in files)}
    if kind == "scatter":
        plan = scatter_plan(files, READS, CHUNK)
        out["first"] = timed_reads(plan, CHUNK)
        out["again"] = timed_reads(plan, CHUNK)
    elif kind == "contig":
        path = files[0][0]
        base = files[0][1] // 4
        plan = [(path, base + i * CHUNK) for i in range(READS)]
        out["first"] = timed_reads(plan, CHUNK)
        # Another file, the same bytes as one read.
        other = files[min(1, len(files) - 1)][0]
        out["one_read"] = timed_reads([(other, base)], READS * CHUNK)
    elif kind == "stride":
        out["strides"] = []
        for stride, path, offsets in stride_plans(files):
            fd = os.open(path, os.O_RDONLY)
            times = []
            for off in offsets:
                t = time.perf_counter()
                os.pread(fd, CHUNK, off)
                times.append(round(ms(t), 2))
            os.close(fd)
            out["strides"].append(
                {"stride": stride, "file_bytes": os.path.getsize(path), "ms": times}
            )
    elif kind == "touch":
        from concurrent.futures import ThreadPoolExecutor

        def touch(item):
            fd = os.open(item[0], os.O_RDONLY)
            try:
                os.pread(fd, CHUNK, item[1])
            finally:
                os.close(fd)

        out["touch"] = []
        with ThreadPoolExecutor(TOUCH_THREADS) as pool:
            for count, plan in touch_plans(files):
                t = time.perf_counter()
                list(pool.map(touch, plan))
                out["touch"].append({"per_file": count, "reads": len(plan), "ms": ms(t)})
    elif kind == "stream":
        step, left = 1 << 20, STREAM_MB << 20
        plan = []
        for path, size in files:
            for off in range(0, size, step):
                if left <= 0:
                    break
                plan.append((path, off))
                left -= step
        out["first"] = timed_reads(plan, step)
        out["mb"] = len(plan)
    else:
        raise ValueError(kind)
    return out


# ---- the image build ---------------------------------------------------------------------------

COLUMNS = (
    "id INT PRIMARY KEY, sku TEXT NOT NULL, name TEXT NOT NULL, category_id INT NOT NULL, "
    "brand TEXT NOT NULL, color TEXT NOT NULL, warranty_months INT NOT NULL, "
    "price_cents INT NOT NULL, stock INT NOT NULL, in_stock BOOL NOT NULL, "
    "rating_tenths INT NOT NULL, specs JSON NOT NULL, tags TEXT NOT NULL"
)
PAGE = 200  # the playground shows at most 200 rows of a result


def build():
    """Exports products and categories from a copy of /data and loads them into DuckDB."""
    import duckdb

    work = os.path.join(os.path.dirname(DUCK), "export-data")
    tsv = os.path.join(os.path.dirname(DUCK), "products.tsv")
    os.makedirs(os.path.dirname(DUCK), exist_ok=True)
    shutil.copytree(DATA, work)
    p, _ = start_server(work)
    try:
        cats, _ = request("/api/sql", "SELECT id, slug, name FROM categories ORDER BY id")
        total, _ = request("/api/sql", "SELECT COUNT(*) AS n, MAX(id) AS m FROM products")
        count, top = total["rows"][0]
        with open(tsv, "w", encoding="utf-8") as out:
            for lo in range(0, top, PAGE):
                page, _ = request(
                    "/api/sql",
                    f"SELECT * FROM products WHERE id > {lo} AND id <= {lo + PAGE} ORDER BY id",
                )
                out.writelines("\t".join(tsv_field(v) for v in row) + "\n" for row in page["rows"])
    finally:
        p.terminate()
        p.wait()
    con = duckdb.connect(DUCK)
    con.execute(f"CREATE TABLE products ({COLUMNS})")
    con.execute(
        "CREATE TABLE categories (id INT PRIMARY KEY, slug TEXT NOT NULL, name TEXT NOT NULL)"
    )
    con.executemany("INSERT INTO categories VALUES (?, ?, ?)", cats["rows"])
    con.execute(f"COPY products FROM '{tsv}' (DELIMITER '\t', HEADER false, QUOTE '', ESCAPE '')")
    loaded = con.execute("SELECT COUNT(*) FROM products").fetchone()[0]
    if loaded != count:
        raise RuntimeError(f"exported {loaded} of {count} products")
    con.execute("CHECKPOINT")
    con.close()
    shutil.rmtree(work)
    os.remove(tsv)
    print(f"duckdb: {loaded} products, {os.path.getsize(DUCK)} bytes")


def tsv_field(value):
    """A JSON value as a TSV field (booleans as true/false, no tab or newline)."""
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value).replace("\t", " ").replace("\n", " ")


def main(argv):
    if argv[1:] == ["build"]:
        build()
        return 0
    mode = argv[2] if len(argv) > 2 else modes_for(int(os.environ.get("CLOUD_RUN_TASK_INDEX", "0")))
    engine, name = mode.split("-", 1)
    try:
        result = {"rizz": run_rizz, "duck": run_duck, "probe": run_probe}[engine](name)
    except Exception:  # noqa: BLE001 - the result line is the only thing a session reads back
        import traceback

        result = {"error": traceback.format_exc()[-1500:]}
    print(
        json.dumps(
            {
                "bench": mode,
                "run": os.environ.get("BENCH_RUN"),
                "task": os.environ.get("CLOUD_RUN_TASK_INDEX"),
                **result,
            }
        ),
        flush=True,
    )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
