---
id: ISS-wyys
title: "scripts/fetch-refs.py --help runs the full reference fetch instead of printing usage"
status: done
priority: P3
depends: []
created: 2026-12-15
closed: 2026-12-17
---

# ISS-wyys — scripts/fetch-refs.py --help runs the full reference fetch instead of printing usage

## Goal

`scripts/fetch-refs.py --help` does not print usage: it starts the full fetch or update of
every reference repository, which takes minutes and network. When this closes, `--help` prints
the usage and exits, and the script's test covers it.

## Outcome

`scripts/fetch-refs.py` parses its arguments with `argparse` before fetching: `--help` prints the
usage (the module docstring) and exits 0, and an unknown argument exits 2, both without touching
`refs/`. A test covers both with the fetch replaced by a failing stub. Checks: the script's tests
and `ruff check`.
