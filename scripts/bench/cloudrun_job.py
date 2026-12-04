#!/usr/bin/env python3
"""The measurement job on Cloud Run (docs/bench-gcp.md, "Cloud Run job"): renders its Cloud
Build config and reads its results from the job's log.

  cloudrun_job.py render --demo-image IMAGE --tag TAG   > cloudbuild.yaml
  cloudrun_job.py summary < log.json                    (gcloud logging read ... --format=json)
"""
import argparse
import base64
import gzip
import io
import json
import pathlib
import statistics
import sys
import tarfile

HERE = pathlib.Path(__file__).resolve().parent / "cloudrun-job"


SOURCES = ("bench.py", "Dockerfile")


def archive(here=HERE):
    """The job's sources as a tar.gz (the same bytes for the same sources)."""
    raw = io.BytesIO()
    with gzip.GzipFile(fileobj=raw, mode="wb", mtime=0) as zipped, \
            tarfile.open(fileobj=zipped, mode="w") as tar:
        for name in SOURCES:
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
    if mode.startswith("rizz-"):
        reads = line["counters"].get("file_reads", 0)
        return line["engine_ms"], f"{reads} reads, warm {line['warm_engine_ms']}"
    if mode.startswith("duck-"):
        return line["first_ms"], f"open {line['open_ms']}, warm {line['warm_ms']}"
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


def main(argv):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("render")
    r.add_argument("--demo-image", required=True)
    r.add_argument("--tag", required=True)
    sub.add_parser("summary")
    args = parser.parse_args(argv)
    if args.cmd == "render":
        sys.stdout.write(render(args.demo_image, args.tag))
    else:
        print(summary(json.load(sys.stdin)))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
