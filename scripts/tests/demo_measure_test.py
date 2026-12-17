#!/usr/bin/env python3
"""Tests of scripts/demo-measure.py: the criteria's verdicts from readings, and a run of the
protocol (E3, E4, E5) against a fake demo on 127.0.0.1."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("demo_measure", ROOT / "scripts" / "demo-measure.py")
dm = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = dm
spec.loader.exec_module(dm)

MIB = 1024 * 1024


def rs(*ms):
    return [{"engine_ms": m, "wall_ms": m + 1} for m in ms]


class Criteria(unittest.TestCase):
    def test_engine_time_is_the_sum_of_the_operations(self):
        self.assertEqual(dm.engine_ms({"queries": [{"ms": 1.5}, {"ms": 2.25}]}), 3.75)
        self.assertIsNone(dm.engine_ms({"rows": []}))
        self.assertIsNone(dm.engine_ms(None))

    def test_the_profiles_are_added_up(self):
        body = {
            "queries": [
                {
                    "ms": 3,
                    "profile": {
                        "phases": [["scan", 1.5, 2], ["plan", 0.5, 1]],
                        "counters": {"file_reads": 4},
                    },
                },
                {"ms": 2, "profile": {"phases": [["scan", 1.0, 1]], "counters": {"file_reads": 1}}},
                {"ms": 1},
            ]
        }
        self.assertEqual(
            dm.profile_sum(body),
            {"phases": {"scan": 2.5, "plan": 0.5}, "counters": {"file_reads": 5}},
        )

    def test_e1_needs_ten_starts_a_median_and_a_maximum(self):
        ok = {"starts": [{"open_ms": 2000.0}] * 9 + [{"open_ms": 5900.0}]}
        self.assertEqual(dm.criteria(ok)["E1"][0], "met")
        few = {"starts": [{"open_ms": 2000.0}] * 9}
        self.assertEqual(dm.criteria(few)["E1"][0], "MISSED")
        slow = {"starts": [{"open_ms": 2000.0}] * 9 + [{"open_ms": 6100.0}]}
        self.assertEqual(dm.criteria(slow)["E1"][0], "MISSED")
        median = {"starts": [{"open_ms": 3100.0}] * 10}
        self.assertEqual(dm.criteria(median)["E1"][0], "MISSED")
        # A start whose open time is unknown is not counted.
        self.assertNotIn("E1", dm.criteria({"starts": [{"open_ms": None}]}))

    def test_e2_takes_the_median_of_each_request(self):
        res = {"E2": {"home": rs(100, 400, 200), "analytics": rs(310, 320, 290)}}
        verdict, rows = dm.criteria(res)["E2"]
        self.assertEqual(verdict, "MISSED")
        self.assertEqual([r[3] for r in rows], [200, 310])
        self.assertEqual([r[4] for r in rows], ["met", "MISSED"])

    def test_e3_is_a_ratio_to_the_warm_median(self):
        res = {
            "E4": {"preset-top-cities": rs(10, 10, 10, 10, 10)},
            "E3": {"preset-top-cities": rs(13, 12, 14)},
        }
        verdict, rows = dm.criteria(res)["E3"]
        self.assertEqual((verdict, rows[0][4]), ("met", 1.3))
        res["E3"]["preset-top-cities"] = rs(14, 14, 14)
        self.assertEqual(dm.criteria(res)["E3"][0], "MISSED")
        # Without a warm median there is no verdict.
        del res["E4"]
        self.assertEqual(dm.criteria(res)["E3"][0], "n/a")

    def test_e4_targets_by_kind_and_analytics_has_none(self):
        res = {
            "E4": {
                "home": rs(30, 41, 39, 20, 50),
                "preset-top-cities": rs(*[149] * 5),
                "analytics": rs(*[500] * 5),
            }
        }
        verdict, rows = dm.criteria(res)["E4"]
        self.assertEqual(verdict, "met")
        self.assertEqual([r[5] for r in rows], ["met", "met", "n/a"])
        res["E4"]["home"] = rs(41, 41, 41, 41, 41)
        self.assertEqual(dm.criteria(res)["E4"][0], "MISSED")

    def test_e5_peak_refusals_and_restart(self):
        ok_reqs = [{"status": 200, "ok": True}, {"status": 503, "ok": True}]
        res = {
            "E5": {
                "instance_before": "a",
                "instance_after": "a",
                "peak_rss": 400 * MIB,
                "requests": ok_reqs,
            }
        }
        verdict, rows = dm.criteria(res)["E5"]
        self.assertEqual((verdict, rows[0][:4]), ("met", [2, 1, 1, 0]))
        res["E5"]["peak_rss"] = 481 * MIB
        self.assertEqual(dm.criteria(res)["E5"][0], "MISSED")
        res["E5"]["peak_rss"] = 400 * MIB
        res["E5"]["instance_after"] = "b"
        self.assertEqual(dm.criteria(res)["E5"][0], "MISSED")
        res["E5"]["instance_after"] = "a"
        res["E5"]["requests"] = [*ok_reqs, {"status": 500, "ok": False}]
        self.assertEqual(dm.criteria(res)["E5"][0], "MISSED")

    def test_the_report_compares_with_an_earlier_run(self):
        before = {"E4": {"home": rs(*[30] * 5)}}
        after = {"E4": {"home": rs(*[20] * 5)}}
        text = dm.report(after, before)
        self.assertIn("| E4 | home | 30 | 20 |", text)
        self.assertIn("| E4 | met |", text)

    def test_the_requests_are_named_once_and_the_burst_is_26(self):
        names = [r.name for r in dm.REQUESTS]
        self.assertEqual(len(names), len(set(names)))
        self.assertEqual(len(dm.BURST), 26)
        self.assertEqual({r.kind for r in dm.REQUESTS}, {"storefront", "analytics", "preset"})


class FakeDemo(BaseHTTPRequestHandler):
    """Answers every API request with one operation of 5 ms (the playground's SELECT * with the
    query-memory error); /api/memory with a fixed instance and peak."""

    def log_message(self, *args):
        pass

    def reply(self, status, body):
        data = json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/api/memory":
            self.reply(
                200,
                {
                    "rss_bytes": 100 * MIB,
                    "peak_rss_bytes": 200 * MIB,
                    "instance": "1-2",
                    "cpus": 1,
                    "cgroup": {"current": 300 * MIB, "stat": {"anon": 1}},
                },
            )
        else:
            self.reply(200, {"queries": [{"ms": 5.0}]})

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if body["sql"] == "SELECT * FROM products":
            self.reply(503, {"error": "The query needs more memory than the demo allows"})
        else:
            self.reply(200, {"queries": [{"ms": 5.0}, {"ms": 1.0}]})


class Server(ThreadingHTTPServer):
    request_queue_size = 64  # the burst's 26 connections at once
    daemon_threads = True


class Run(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.srv = Server(("127.0.0.1", 0), FakeDemo)
        cls._thread = threading.Thread(
            target=lambda: cls.srv.serve_forever(poll_interval=0.005),
            daemon=True,
        )
        cls._thread.start()
        cls.base = f"http://127.0.0.1:{cls.srv.server_address[1]}"

    @classmethod
    def tearDownClass(cls):
        cls.srv.shutdown()
        cls.srv.server_close()

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name)

    def run_main(self, *argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            rc = dm.main(list(argv))
        return rc, out.getvalue()

    def test_e3_e4_e5_against_a_running_instance(self):
        path = self.tmp / "r.json"
        with (
            mock.patch.object(dm, "BURSTS", 1),
            mock.patch.object(dm, "E3_READINGS", 1),
            mock.patch.object(dm, "SAMPLE_S", 0.01),
        ):
            rc, text = self.run_main(
                "run",
                "--target",
                "url",
                "--base",
                self.base,
                "--only",
                "E3,E4,E5",
                "--out",
                str(path),
            )
            expected_bursts = dm.BURSTS
        self.assertEqual(rc, 0)
        res = json.loads(path.read_text())
        self.assertEqual(set(res["E4"]), {r.name for r in dm.REQUESTS})
        self.assertEqual([x["engine_ms"] for x in res["E4"]["home"]], [5.0] * 5)
        self.assertEqual([x["engine_ms"] for x in res["E4"]["preset-top-cities"]], [6.0] * 5)
        self.assertEqual(set(res["E3"]), {r.name for r in dm.REQUESTS if r.kind == "preset"})
        self.assertEqual(len(res["E5"]["requests"]), 26 * expected_bursts)
        refused = [r for r in res["E5"]["requests"] if r["status"] == 503]
        self.assertEqual(len(refused), 2 * expected_bursts)
        self.assertTrue(all(r["ok"] for r in res["E5"]["requests"]))
        # The memory is sampled during the bursts; the peak's sample is kept.
        self.assertGreater(len(res["E5"]["samples"]), 0)
        self.assertEqual(res["E5"]["cgroup_peak_sampled"]["cgroup"], 300 * MIB)
        self.assertIn("| 300.0 | met |", text)
        for c in ("E3: ", "E4: ", "E5: "):
            self.assertIn(c, text)
        self.assertIn("| E3 | met |", text)
        self.assertIn("| E5 | met |", text)
        # report prints the same tables from the file.
        rc, again = self.run_main("report", str(path))
        self.assertEqual(rc, 0)
        self.assertIn("| E5 | met |", again)

    def test_fresh_starts_need_a_target_that_makes_them(self):
        with self.assertRaises(SystemExit):
            self.run_main("run", "--target", "url", "--base", self.base, "--only", "E2")

    def test_an_unknown_request_is_refused(self):
        with self.assertRaises(SystemExit):
            self.run_main(
                "run", "--target", "url", "--base", self.base, "--only", "E4", "--requests", "nope"
            )


if __name__ == "__main__":
    unittest.main()
