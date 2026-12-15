---
id: ISS-wyys
title: "scripts/fetch-refs.py --help runs the full reference fetch instead of printing usage"
status: planned
priority: P3
depends: []
created: 2026-12-15
---

# ISS-wyys — scripts/fetch-refs.py --help runs the full reference fetch instead of printing usage

## Goal

`scripts/fetch-refs.py --help` does not print usage: it starts the full fetch or update of
every reference repository, which takes minutes and network. When this closes, `--help` prints
the usage and exits, and the script's test covers it.
