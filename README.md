# Idempotent Predicate Engine (IPE)

**Evidence-backed policy decisions**

Connect external evidence to explicit policy checks. See the rule, the source, and the reason for each decision.

[![Build](https://img.shields.io/github/actions/workflow/status/jrepp/ipe/ci.yml?branch=main)](https://github.com/jrepp/ipe/actions)
[![Clippy](https://img.shields.io/github/actions/workflow/status/jrepp/ipe/ci.yml?branch=main&label=clippy)](https://github.com/jrepp/ipe/actions/workflows/ci.yml)
[![codecov](https://codecov.io/gh/jrepp/ipe/branch/main/graph/badge.svg)](https://codecov.io/gh/jrepp/ipe)
[![dependency status](https://deps.rs/repo/github/jrepp/ipe/status.svg)](https://deps.rs/repo/github/jrepp/ipe)
[![License](https://img.shields.io/badge/license-MPLv2-blue.svg)](https://www.mozilla.org/en-US/MPL/2.0/)

Start with the [project map](docs-cms/PROJECTS.md) for product principles, project routes, and PRDs.
See [design documentation](docs-cms/README.md) for new requirements, proposals, and decisions.
See the [documentation index](docs/documentation-index.md) for existing guides.

## Latest measured results

Quick-pass Criterion benchmarks (`crates/ipe-core/benches/v2_evaluation.rs`, Apple Silicon, single-threaded, in-memory snapshot) and Linux `6.15.6-200.fc42.aarch64` container harness runs (`./testing/linux-harness/run.sh`, tracked under [TP-IPE-LINERATE-V1](docs-cms/memos/memo-009-line-rate-test-plan.md)):

- **1-hop temporal adjacency policy evaluation (`edge_exists` over full 100-edge rolling buffer):** `434 ns` median (`437 ns` mean, `2.29M` evals/s).
- **3-hop cyclic graph reachability policy evaluation (`reachable` over 100-edge fan-out with cycle):** `12.10 µs` median (`12.17 µs` mean, `81.8K` evals/s).
- **Linux eBPF + control-plane harness (`./testing/linux-harness/run.sh`):** 8/8 suites passed — integration CRUD, proposal approval and release, 16-slot shadow test-policy cap, tag-matched immutable fetch, node ack (`published -> active`), negative security boundaries, L7 shadow sink overflow isolation, control-plane restart durability, and kernel `cgroup/connect4` BPF map capture.

These measurements cover local microbenchmarks and single-pod container fixtures; they do not establish multi-node production capacity.

## Overview

The experimental [runtime data workflow](docs/runtime-data.md) provides scoped,
authenticated fact writes, an HTTPS pull connector, mandatory TTL, and typed
language-2 policies. Its [external acceptance suite](acceptance/runtime-data/README.md)
exercises the real server with several data shapes. This profile has explicit
deployment and feature limits; the legacy APIs and architecture described below
are not a production-readiness guarantee.

The separate [Integration Workload discovery slice](docs/integration-discovery.md)
provides CLI and MCP access to bounded ServiceNow metadata discovery. Its local
deployment demo uses a lightweight HTTPS stand-in and needs no real provider account.

The local [integration host](docs/integration-host.md) runs installed JavaScript on a schedule.
Its GitHub example captures external requirements, expiring status facts, and execution outcomes for agent and human review.

IPE is a Rust authorization runtime. The version-2 runtime service (`ipe-server`) evaluates language-2 policy documents against TTL-bounded runtime facts and returns an allow or deny decision and an evaluation status per scoped tenant/environment. An indeterminate evaluation results in a deny decision. Facts persist in RocksDB with atomic multi-key commits and a configured HTTPS pull connector; policy documents publish as immutable, activatable revisions with typed `policy.*` parameters and external provenance. Every decision reads one immutable snapshot and rechecks its earliest evidence deadline before allowing — missing or expired evidence is indeterminate, and consumers must treat indeterminate as denial.

**Quick facts:** scoped multi-tenant API | mandatory fact TTL | versioned policy documents | bounded storage with explicit limits

See [MISSION.md](MISSION.md) for the product mission and [docs/runtime-data.md](docs/runtime-data.md) for the implemented workflow.

### Key Capabilities

- **Declarative Policy Language**: Language-2 rules describe intent, with triggers, fact bindings, and requirements
- **Policy Documents**: Immutable revisions with atomic activation, content digests, and unsupported-section handling
- **Runtime Facts with TTL**: Push commits and HTTPS pull snapshots; every observation expires, and freshness clauses can tighten deadlines
- **Fail-Closed Evaluation**: Deny overrides indeterminate overrides allow; no applicable policy denies
- **Scoped HTTP API**: Bearer-authenticated routes with independent `write`, `evaluate`, `inspect`, and `manage_policies` grants

### Use Cases

- Access control: "production deployments require 2 senior engineer approvals"
- Workflow validation: "tickets must have priority assigned before closing"
- Change gates: "a merge needs approvals from distinct reviewers on this commit"
- Dynamic configuration: Change rules without redeploying services

---

## Architecture

```mermaid
graph TB
    subgraph "Policy Layer"
        SRC[Bootstrap policy source<br/>language 2]
        DOC[Policy documents<br/>sections + policy data]
        CAT[Policy catalog<br/>immutable revisions]
        DOC --> CAT
    end

    subgraph "Fact Layer"
        PUSH[Push commit<br/>authenticated writers]
        PULL[Pull connector<br/>HTTPS snapshot source]
        FS[Fact store<br/>RocksDB, TTL-bounded]
        PUSH --> FS
        PULL --> FS
    end

    subgraph "Evaluation"
        IN[Caller input<br/>schema-validated]
        SNAP[Scope snapshot<br/>one per evaluation]
        EV[Evaluator<br/>budgets + evidence deadlines]
        FS --> SNAP
        SNAP --> EV
        IN --> EV
        CAT --> EV
        SRC --> EV
    end

    subgraph "Output"
        D[Decision: Allow / Deny<br/>Status may be Indeterminate]
        EV --> D
    end

    style IN fill:#e1f5ff
    style FS fill:#fff4e1
    style CAT fill:#f0f0f0
    style D fill:#e8f5e9
```

The runtime pipeline:

1. **Publish**: Policy documents append immutable revisions; bootstrap policies load at startup
2. **Ingest**: Writers commit fact mutations; connectors pull complete snapshot generations
3. **Snapshot**: Each evaluation captures one immutable scope snapshot plus the active revisions
4. **Evaluate**: Language-2 rules run against input and snapshot within instruction/visit budgets
5. **Decide**: Deny overrides indeterminate overrides allow; the earliest evidence deadline is rechecked before any allow

## Features

### Runtime
- Typed, schema-validated facts with mandatory TTL and freshness clauses
- Atomic multi-key commits with revision-conflict and replay detection
- Policy documents with immutable revisions, digests, and external provenance
- Fail-closed combination: deny over indeterminate over allow
- Bounded RocksDB-backed storage with explicit capacity limits

### Developer Experience
- Natural language intent strings for documentation
- Language-2 syntax with typed `policy.*` parameters and aggregate queries
- Candidate testing API that evaluates unpublished documents against current facts
- Git-friendly text format for bootstrap policy sources

### Deployable
- Single runtime service binding to loopback; pair with a local TLS proxy for remote access
- Bearer credentials with independent, least-privilege grants per scope
- External HTTP acceptance suite exercising the real server end to end

## Quick Start

### Example Policy

```text
language 2
policy Approved: "Two different senior approvers"
  triggers when input.action.operation == "Deploy"
  facts
    approvals = data.approvals[input.resource.id] fresh within 5m
  requires
    approvals.value.active == true
    and count_distinct(
      a.principal_id for a in approvals.value.approvers
      where a.role == "senior"
    ) >= 2
```

`input` is caller-attested request data; `data` names fact collections; `policy` names typed parameters fixed inside one policy revision.

### Running the Runtime

```bash
# Build and run the v2 runtime service with a bootstrap configuration
cargo build --locked -p ipe-server
IPE_RUNTIME_CONFIG=runtime.json ./target/debug/ipe-server

# Or run the external acceptance workflow, which starts the real server itself
cargo build --locked -p ipe-server
python3 scripts/accept-runtime-data.py

# Run the test suite
cargo test --all-features
```

The bootstrap JSON declares the database path, loopback bind address, input schema, scoped collections, policy sources, credentials, and connectors. See [docs/runtime-data.md](docs/runtime-data.md) for the complete request shapes and limits.

## Documentation

Start with the [documentation map](docs-cms/wiki/pages/documentation-map.md) for workload guides, design records, and development procedures.
See the [historical archive](docs/archive/index.md) for earlier engine plans and reports.

## Repository and development

The [repository map](docs/repository-guide.md) connects product projects to code, guides, and checks.
Follow [QUICKSTART.md](QUICKSTART.md) for prerequisites, builds, acceptance checks, and documentation previews.
Make owns contributor commands; Just provides aliases.
The legacy parser, bytecode interpreter, and JIT were removed. Placeholder crates do not provide those features.

## Roadmap

The [project map](docs-cms/PROJECTS.md) organizes current product work across modeling, integration, enforcement, evidence operations, and site delivery.
Each project links to a PRD with acceptance criteria and open decisions.
The [runtime guide](docs/runtime-data.md) records current implementation limits.
The previous [roadmap](ROADMAP.md) is historical.

## Performance

No performance targets are claimed for the v2 runtime yet; performance under production load has not been characterized. Run the test suite and the acceptance workflows to validate behavior:

```bash
cargo test --all-features
make policy-acceptance
```

Archived microbenchmarks of the removed legacy interpreter remain on the [performance page](docs/performance.html) for reference only.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for guidelines.

## License

Licensed under the Mozilla Public License Version 2.0 ([LICENSE](https://www.mozilla.org/en-US/MPL/2.0/) or https://www.mozilla.org/en-US/MPL/2.0/).

## Acknowledgments

- Inspired by Cedar, Rego/OPA, and other policy languages
- Built with Rust for safety and performance

---

**Status:** Early-stage runtime; explicit deployment limits apply
**Version:** 0.1.0

Policy documents now separate immutable typed `policy.*` parameters from expiring
`data.*` evidence, with named sections and external-source provenance. Run
`make policy-acceptance` for PR-landing scenarios and the HTTPS import workflow.
See [policy data and provenance](docs/runtime-data.md#separate-policy-data-from-runtime-evidence)
for the management API, agent trust boundary, and experimental limits.
