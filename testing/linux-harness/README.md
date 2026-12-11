# Unified Linux Test Harness (`TP-IPE-LINERATE-V1`)

Runs the live Linux verification harness for policy authoring, replication
lifecycle, negative security boundaries, L7 shadow sampling + fixed-buffer
`FactSink` overflow isolation, control-plane restart durability, and Linux
kernel eBPF `cgroup/connect4` capture against the real `ipe-integration`
control-plane container.

## Covered Test IDs

- `TP-CP-CRUD-001` — Integration CRUD (`PUT`/`PATCH`/`GET`/`DELETE`)
- `TP-CP-PROP-001` — Policy authoring, stale `base_revision` CAS, dry-run, approval, release
- `TP-CP-REPL-001` — 16 test-policy slot cap, forced shadow mode, tag-matched fetch, ack (`Published -> Active`), revocation
- `TP-SEC-NEG-001` — Auth, duplicate JSON keys, unknown fields, forged ack digest
- `TP-L7-SHADOW-001` — Shadow/record mode L7 checks + NDJSON sink scrape
- `TP-FAULT-SINK-001` — Sink ring-buffer overflow isolation under scraper outage
- `TP-EBPF-E2E-001` — Linux kernel eBPF `cgroup/connect4` live connection capture
- `TP-FAULT-RESTART-001` — Control-plane container restart durability

## Run

```sh
./testing/linux-harness/run.sh
```
