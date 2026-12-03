---
id: ISS-0025
title: "Demo live on Cloud Run with CD from GitHub Actions"
status: done
depends: [ISS-0024]
---

# ISS-0025 — Demo live on Cloud Run with CD from GitHub Actions

## Outcome

The demo runs on Cloud Run (`rizzdb-demo-shop`, `europe-west1`, project
`jsedlacek-nexdb-bench`); the workflow `Deploy demo` builds, smoke-tests and deploys every
commit of `main` that passed `CI` (Workload Identity Federation, no key in GitHub;
[deploy-demo-shop.md](../deploy-demo-shop.md#continuous-deployment-github-actions)).

## Specs

[deploy-demo-shop.md](../deploy-demo-shop.md)
