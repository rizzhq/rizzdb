#!/usr/bin/env python3
"""Self-test of the Cloud Run measurement job's helper (`scripts/bench/cloudrun_job.py`) and
of the pure parts of its program (`scripts/bench/cloudrun-job/bench.py`).

Run by `scripts/check-scripts.py`; alone: `python3 scripts/tests/cloudrun_job_test.py [-v]`.
"""

from __future__ import annotations

import base64
import importlib.util
import io
import json
import pathlib
import re
import sys
import tarfile
import unittest

BENCH_DIR = pathlib.Path(__file__).resolve().parent.parent / "bench"


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


job = load("cloudrun_job", BENCH_DIR / "cloudrun_job.py")
bench = load("cloudrun_job_bench", BENCH_DIR / "cloudrun-job" / "bench.py")


class Render(unittest.TestCase):
    def test_sources_are_inline_and_placeholders_gone(self):
        out = job.render("region/repo/demo:abc", "region/repo/probe:abc")
        self.assertNotIn("__", out)
        self.assertIn("--build-arg DEMO_IMAGE=region/repo/demo:abc -t region/repo/probe:abc", out)
        self.assertIn("images:\n  - region/repo/probe:abc", out)
        src = re.search(r"- SRC=(\S+)", out).group(1)
        here = BENCH_DIR / "cloudrun-job"
        with tarfile.open(fileobj=io.BytesIO(base64.b64decode(src)), mode="r:gz") as tar:
            for name in ("bench.py", "Dockerfile"):
                self.assertEqual(tar.extractfile(name).read(), (here / name).read_bytes())
        self.assertEqual(out, job.render("region/repo/demo:abc", "region/repo/probe:abc"))


class Gateway(unittest.TestCase):
    def test_launch_body_carries_the_sources(self):
        body = job.launch_body("r1", "a" * 40, 30)
        self.assertEqual((body["run"], body["commit"], body["tasks"]), ("r1", "a" * 40, 30))
        self.assertEqual(base64.b64decode(body["src"]), job.archive())

    def test_wait_polls_until_done(self):
        answers = [(200, {"done": False, "results": []}), (200, {"done": True, "results": [1]})]
        slept = []
        got = job.wait_for("r1", call=lambda path: answers.pop(0), sleep=slept.append)
        self.assertEqual((got, slept, answers), ({"done": True, "results": [1]}, [15], []))
        self.assertRaises(SystemExit, job.wait_for, "r1", call=lambda path: (404, {}))


class Summary(unittest.TestCase):
    def test_median_per_mode_from_text_and_json_payloads(self):
        def rizz(ms):
            return {
                "bench": "rizz-stats",
                "engine_ms": ms,
                "warm_engine_ms": 40.0,
                "counters": {"file_reads": 826},
            }

        entries = [
            {"textPayload": json.dumps(rizz(300.0))},
            {"jsonPayload": rizz(200.0)},
            {"textPayload": json.dumps(rizz(250.0))},
            {"textPayload": "rizzdb-demo-shop listening"},
            {
                "jsonPayload": {
                    "bench": "duck-stats",
                    "first_ms": 30.0,
                    "open_ms": 60.0,
                    "warm_ms": 8.0,
                }
            },
            {
                "jsonPayload": {
                    "bench": "probe-scatter",
                    "first": {"ms": 500.0, "reads": 800, "files": 100, "max_ms": 9.0},
                    "again": {"ms": 2.0},
                }
            },
        ]
        stride = {
            "bench": "probe-stride",
            "strides": [
                {"stride": 4 << 20, "ms": [20.0, 1.0, 18.0]},
                {"stride": 16 << 10, "ms": [20.0, 0.1, 0.1]},
            ],
        }
        self.assertEqual(
            job.figure(stride), (39.0, "median read ms by distance: 4096K: 18.0; 16K: 0.1")
        )
        failed = {"bench": "probe-touch", "error": "Traceback\n  x\nOSError: no\n"}
        self.assertEqual(job.figure(failed), (-1.0, "failed: OSError: no"))
        table = job.summary(entries).splitlines()
        self.assertEqual(table[2], "| duck-stats | 30.0 | 30.0 | open 60.0, warm 8.0 |")
        self.assertEqual(
            table[3],
            "| probe-scatter | 500.0 | 500.0 | 800 reads in 100 files, max 9.0, again 2.0 |",
        )
        self.assertEqual(
            table[4], "| rizz-stats | 200.0, 250.0, 300.0 | 250.0 | 826 reads, warm 40.0 |"
        )


class Bench(unittest.TestCase):
    def test_a_comparison_line_is_summed_over_its_queries(self):
        line = {
            "bench": "duckdb/scan",
            "queries": [{"name": "a", "ms": [3.0, 1.0, 2.0]}, {"name": "b", "error": "no"}],
        }
        ms, note = job.figure(line)
        self.assertEqual(ms, 2.0)
        self.assertIn("1 queries", note)

    def test_each_mode_runs_repeats_times(self):
        n = len(bench.MODES) * bench.REPEATS
        modes = [bench.modes_for(i) for i in range(n)]
        for mode in bench.MODES:
            self.assertEqual(modes.count(mode), bench.REPEATS)
        self.assertRaises(ValueError, bench.modes_for, n)
        # Every probe the program knows is a mode (a probe left out never runs).
        for kind in ("scatter", "contig", "stream", "stride", "touch"):
            self.assertIn(f"probe-{kind}", bench.MODES)
        self.assertEqual(n, job.JOBS["cloudrun-job"])

    def test_the_comparison_job_has_its_sources_and_its_tasks(self):
        compare = load("compare_for_job", BENCH_DIR / "compare" / "compare.py")
        self.assertEqual(len(compare.task_modes()), job.JOBS["compare"])
        here = BENCH_DIR / "compare"
        self.assertEqual(job.sources(here), ["Dockerfile", "compare.py"])
        with tarfile.open(fileobj=io.BytesIO(job.archive(here)), mode="r:gz") as tar:
            self.assertEqual(tar.getnames(), ["Dockerfile", "compare.py"])
        body = job.launch_body("r1", "a" * 40, 45, here)
        self.assertEqual(base64.b64decode(body["src"]), job.archive(here))

    def test_scatter_plan_spreads_reads_over_the_files_bytes(self):
        files = [("a", 1000), ("b", 3000)]
        plan = bench.scatter_plan(files, 8, 100)
        self.assertEqual(
            plan,
            [
                ("a", 0),
                ("a", 500),
                ("b", 0),
                ("b", 500),
                ("b", 1000),
                ("b", 1500),
                ("b", 2000),
                ("b", 2500),
            ],
        )
        # A read never runs past its file's end.
        self.assertEqual(bench.scatter_plan([("a", 150)], 2, 100), [("a", 0), ("a", 50)])

    def test_stride_plans_give_each_distance_a_file_and_stay_inside_it(self):
        files = [("big", 1000), ("small", 250)]
        plans = bench.stride_plans(files, strides=(10, 100), reads=4, chunk=50)
        self.assertEqual(plans, [(100, "big", [0, 100, 200, 300]), (10, "small", [0, 10, 20, 30])])
        self.assertEqual(
            bench.stride_plans([("a", 120)], strides=(100,), reads=4, chunk=50), [(100, "a", [0])]
        )

    def test_touch_plans_take_other_files_for_each_count(self):
        files = [(name, 3000) for name in "abcd"]
        plans = bench.touch_plans(files, counts=(1, 2), per=2, step=1000, chunk=100)
        self.assertEqual(
            plans, [(1, [("a", 0), ("b", 0)]), (2, [("c", 0), ("c", 1000), ("d", 0), ("d", 1000)])]
        )

    def test_profile_sums_the_queries(self):
        answer = {
            "queries": [
                {
                    "ms": 1.5,
                    "profile": {"counters": {"file_reads": 2}, "phases": [["scan", 1.0, 1]]},
                },
                {
                    "ms": 2.0,
                    "profile": {"counters": {"file_reads": 3}, "phases": [["scan", 0.5, 2]]},
                },
                {"ms": 0.25},
            ]
        }
        self.assertEqual(
            bench.profile_of(answer),
            {"engine_ms": 3.75, "counters": {"file_reads": 5}, "phases": {"scan": 1.5}},
        )

    def test_tsv_fields(self):
        self.assertEqual(
            [bench.tsv_field(v) for v in (True, False, 7, "a\tb\nc")],
            ["true", "false", "7", "a b c"],
        )


if __name__ == "__main__":
    unittest.main()
