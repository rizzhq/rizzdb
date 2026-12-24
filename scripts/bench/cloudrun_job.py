#!/usr/bin/env python3
"""The measurement job on Cloud Run (docs/project/bench-gcp.md, "Cloud Run job"), through the bench
gateway: launches it for a deployed demo image and prints its results.

  cloudrun_job.py launch --run RUN --commit SHA [--job compare] [--tasks N] [--wait]
  cloudrun_job.py results --run RUN [--wait] [--json]
  cloudrun_job.py results --run RUN --lines > r.jsonl   (compare/compare.py report r.jsonl)
  cloudrun_job.py render --demo-image IMAGE --tag TAG   > cloudbuild.yaml   (by hand, gcloud)
  cloudrun_job.py summary < log.json                    (gcloud logging read ... --format=json)
"""

import argparse
import base64
import gzip
import io
import json
import os
import pathlib
import statistics
import sys
import tarfile
import time
import urllib.error
import urllib.request

HERE = pathlib.Path(__file__).resolve().parent / "cloudrun-job"


# The jobs: a directory beside this file with a Dockerfile and one program, and its tasks.
JOBS = {"cloudrun-job": 39, "compare": 45}


def sources(here):
    """The files of a job's image: its Dockerfile and its Python program."""
    return sorted(p.name for p in here.iterdir() if p.name == "Dockerfile" or p.suffix == ".py")


def archive(here=HERE):
    """The job's sources as a tar.gz (the same bytes for the same sources)."""
    raw = io.BytesIO()
    with (
        gzip.GzipFile(fileobj=raw, mode="wb", mtime=0) as zipped,
        tarfile.open(fileobj=zipped, mode="w") as tar,
    ):
        for name in sources(here):
            data = (here / name).read_bytes()
            info = tarfile.TarInfo(name)
            info.size = len(data)
            tar.addfile(info, io.BytesIO(data))
    return raw.getvalue()


def render(demo_image, tag, here=HERE):
    """The Cloud Build config with the job's sources inline."""
    out = (here / "cloudbuild.yaml.tmpl").read_text(encoding="utf-8")
    out = out.replace("__SRC__", base64.b64encode(archive(here)).decode("ascii"))
    return out.replace("__DEMO_IMAGE__", demo_image).replace("__TAG__", tag)


def results(entries):
    """The `{"bench": ...}` lines of log entries (textPayload or jsonPayload), by mode."""
    by_mode = {}
    for entry in entries:
        line = entry.get("jsonPayload")
        if line is None:
            text = entry.get("textPayload", "")
            if not text.startswith('{"bench"'):
                continue
            line = json.loads(text)
        if "bench" in line:
            by_mode.setdefault(line["bench"], []).append(line)
    return by_mode


def figure(line):
    """The first-run figure of one result: (ms, a note)."""
    mode = line["bench"]
    if "error" in line:
        return -1.0, "failed: " + line["error"].strip().splitlines()[-1]
    if "queries" in line:
        times = [statistics.median(q["ms"]) for q in line["queries"] if q.get("ms")]
        return round(sum(times), 1), f"{len(times)} queries (the comparison: `compare.py report`)"
    if mode.startswith("rizz-"):
        reads = line["counters"].get("file_reads", 0)
        return line["engine_ms"], f"{reads} reads, warm {line['warm_engine_ms']}"
    if mode.startswith("duck-"):
        return line["first_ms"], f"open {line['open_ms']}, warm {line['warm_ms']}"
    if mode == "probe-stride":
        widest = line["strides"][0]
        note = "; ".join(
            f"{part['stride'] >> 10}K: {sorted(part['ms'])[len(part['ms']) // 2]}"
            for part in line["strides"]
        )
        return round(sum(widest["ms"]), 1), f"median read ms by distance: {note}"
    if mode == "probe-touch":
        note = "; ".join(
            f"{part['per_file']} per file ({part['reads']}): {part['ms']}" for part in line["touch"]
        )
        return line["touch"][0]["ms"], f"ms by regions touched: {note}"
    first = line["first"]
    note = f"{first['reads']} reads in {first['files']} files, max {first['max_ms']}"
    for extra in ("again", "one_read"):
        if extra in line:
            note += f", {extra} {line[extra]['ms']}"
    return first["ms"], note


def summary(entries):
    """A Markdown table: per mode the readings, their median and the notes of the median run."""
    rows = ["| mode | readings (ms) | median | notes |", "| --- | --- | --- | --- |"]
    for mode, lines in sorted(results(entries).items()):
        figures = sorted(figure(line) for line in lines)
        readings = ", ".join(str(ms) for ms, _ in figures)
        median = statistics.median_low(ms for ms, _ in figures)
        note = next(n for ms, n in figures if ms == median)
        rows.append(f"| {mode} | {readings} | {median} | {note} |")
    return "\n".join(rows)


DEFAULT_GW = "https://nexdb-bench-gw-nayc2yyo6a-uc.a.run.app"


def gateway_call(path, body=None, opener=urllib.request.urlopen):
    """One request to the gateway (the session's proxy adds the key); returns (status, JSON)."""
    url = (os.environ.get("RIZZDB_BENCH_GW") or DEFAULT_GW) + path
    data = None if body is None else json.dumps(body).encode("utf-8")
    req = urllib.request.Request(url, data=data, headers={"Content-Type": "application/json"})
    key = os.environ.get("RIZZDB_BENCH_KEY")
    if key:
        req.add_header("X-Bench-Key", key)
    try:
        with opener(req, timeout=120) as resp:
            return resp.status, json.loads(resp.read())
    except urllib.error.HTTPError as e:
        text = e.read().decode("utf-8", "replace")
        try:
            return e.code, json.loads(text)
        except ValueError:
            return e.code, {"error": text[:300]}


def launch_body(run, commit, tasks, here=HERE):
    """The body of `POST /jobs`."""
    return {
        "run": run,
        "commit": commit,
        "tasks": tasks,
        "src": base64.b64encode(archive(here)).decode("ascii"),
    }


def wait_for(run, call=gateway_call, sleep=time.sleep, tries=120):
    """Polls `GET /jobs/RUN` every 15 s until it is done; returns the last answer."""
    answer = {}
    for _ in range(tries):
        status, answer = call(f"/jobs/{run}")
        if status != 200:
            raise SystemExit(f"cloudrun_job: GET /jobs/{run}: HTTP {status} {answer}")
        if answer.get("done"):
            break
        print(
            f"build {answer.get('build')}, execution {answer.get('execution')}, "
            f"{len(answer.get('results', []))} results",
            file=sys.stderr,
        )
        sleep(15)
    return answer


def report(answer, as_json, as_lines=False):
    if as_lines:
        for line in answer["results"]:
            print(json.dumps(line))
        return
    if as_json:
        print(json.dumps(answer, indent=1))
        return
    print(
        f"run {answer['run']} (demo image {answer['commit'][:7]}): build {answer['build']}, "
        f"execution {answer['execution']}, {len(answer['results'])} of {answer['tasks']} results\n"
    )
    print(summary([{"jsonPayload": line} for line in answer["results"]]))


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    launch = sub.add_parser("launch")
    launch.add_argument("--run", required=True)
    launch.add_argument("--commit", required=True, help="40 hex: a deployed demo image")
    launch.add_argument(
        "--job",
        choices=sorted(JOBS),
        default="cloudrun-job",
        help="cloudrun-job: first requests of the demo; compare: the engine comparison",
    )
    launch.add_argument("--tasks", type=int, help="default: the job's modes times its repeats")
    res = sub.add_parser("results")
    res.add_argument("--run", required=True)
    for p in (launch, res):
        p.add_argument("--wait", action="store_true")
        p.add_argument("--json", action="store_true")
    res.add_argument("--lines", action="store_true", help="the result lines as JSON lines")
    r = sub.add_parser("render")
    r.add_argument("--demo-image", required=True)
    r.add_argument("--tag", required=True)
    sub.add_parser("summary")
    args = parser.parse_args(argv)
    if args.cmd == "render":
        sys.stdout.write(render(args.demo_image, args.tag))
    elif args.cmd == "summary":
        print(summary(json.load(sys.stdin)))
    else:
        if args.cmd == "launch":
            tasks = args.tasks or JOBS[args.job]
            status, answer = gateway_call(
                "/jobs", launch_body(args.run, args.commit, tasks, HERE.parent / args.job)
            )
            if status != 202:
                raise SystemExit(f"cloudrun_job: POST /jobs: HTTP {status} {answer}")
            print(f"launched: {answer}", file=sys.stderr)
            if not args.wait:
                return 0
        if args.wait:
            answer = wait_for(args.run)
        else:
            status, answer = gateway_call(f"/jobs/{args.run}")
            if status != 200:
                raise SystemExit(f"cloudrun_job: GET /jobs/{args.run}: HTTP {status} {answer}")
        report(answer, args.json, getattr(args, "lines", False))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
