---
id: rfc-021
title: Control-plane authoring, pluggable temporal fact engines, and L7 edge enforcement
status: Draft
author: IPE maintainers
created: 2026-12-10
tags: [control-plane, design, facts, graph, l7]
project_id: ipe
implements: [prd-002, prd-003, prd-004]
doc_uuid: 1f73bcc7-06eb-468f-b986-0fb32079f98a
---

# Summary

This RFC defines four linked capabilities across the control plane and data plane:

1. Place the integration server on the **control plane** with full integration editing, policy authoring, change proposals, dry-run testing, approval, and explicit publication to the data plane.
2. Introduce **pluggable fact collection storage engines** so high-churn observed facts do not affect authoritative key-value facts.
3. Add a **linear temporal adjacency engine** backed by a bounded rolling recency buffer (default 100 edges per subject) with immutable snapshot reads and bounded graph predicates.
4. Connect **L7 / eBPF edge enforcement** by steering traffic to a userspace L7 adapter that embeds `ipe-core` for inline decisions and linear temporal edge capture.

This proposal covers portions of [PRD 002](../prd/prd-002-policy-modeling.md), [PRD 003](../prd/prd-003-evidence-integration.md), and [PRD 004](../prd/prd-004-policy-enforcement.md). A coverage row here records design intent, not proof of passing tests or production readiness.

# Motivation

The current runtime (`crates/ipe-core`, `crates/ipe-server`) evaluates language-2 policies against scoped, expiring key-value facts stored under a single serialized RocksDB key (`crates/ipe-core/src/runtime_facts.rs`). The integration host (`crates/ipe-integration/src/host/`) installs collectors via `PUT` and keeps read-only catalog revisions, but does not provide full editing, policy authoring, change proposals, or publication to `ipe-server`.

Running policy enforcement over Layer 7 traffic (with eBPF steering or TLS `uprobe` observation) introduces two constraints:

- **Kernel limits:** `ipe-core` depends on `std`, JSON schemas, and local snapshots, so it cannot run inside eBPF bytecode. Traffic must steer to a userspace L7 adapter embedding `ipe-core`.
- **Write-path isolation:** L7 traffic produces high-churn temporal relationship observations (`subject --relation--> object`). Writing those observations into the authoritative key-value fact store would risk evicting or starving grants and approvals.

# Detailed Design

## Plane Split

```mermaid
flowchart TB
    subgraph CP[Control Plane: ipe-integration + control API]
        CRUD[Integration & Collector CRUD]
        PROP[Policy Authoring & Change Proposals]
        DRY[Dry-Run Evaluation]
        PUB[Authorized Publish Handoff]
        PROP --> DRY --> PUB
    end

    subgraph DP[Data Plane: ipe-server / embedded ipe-core]
        EVAL[Language-2 Evaluator]
        KV[Engine: kv authoritative facts]
        ADJ[Engine: temporal_adjacency rolling 100-edge buffer]
        EVAL --> KV
        EVAL --> ADJ
    end

    subgraph EDGE[L7 / eBPF Edge]
        EBPF[eBPF tproxy / sockops / Cilium redirect]
        L7[Userspace L7 Adapter embedding ipe-core]
        EBPF --> L7
    end

    PUB -->|Signed PolicyRevision| EVAL
    CRUD -->|RFC 014 Linear Fact Stream| KV
    L7 -->|Inline Snapshot Eval| EVAL
    L7 -->|Linear Temporal Edge Stream| ADJ
```

- **Control plane** owns external credentials, integration CRUD, policy authoring, change proposals, dry-run testing, review approval, and revision publication. It never sits on the request hot path.
- **Data plane** owns immutable snapshot evaluation, pluggable fact engines, linear ingestion, and L7 enforcement. It never performs synchronous control-plane or provider I/O during evaluation.

## Pluggable Collection Engines

Each scoped collection declares its storage engine behind a common snapshot contract:

| Engine | Use case | Write model | Eviction & bounds |
| --- | --- | --- | --- |
| `kv` | Authoritative facts (grants, approvals, config) | Scoped key-value commits with finite TTL | Non-evicting; bounded by key and byte limits |
| `temporal_adjacency` | Observed graph relationships (L7 calls, delegations, sessions) | Linear append-only edge log (`Assert` / `Revoke`) | Per-subject rolling recency ring buffer capped at `max_edges` (default `100`); oldest-first eviction sets `truncated: true` |

### Temporal Adjacency Semantics

- **Linear capture:** Collectors append immutable edge events `(scope, collection, source_id, seq, observed_at, expires_at, subject, relation, object, kind)`. Duplicate `(source_id, seq)` retries are idempotent; transit never renews `expires_at`.
- **Rolling recency buffer:** Each `(scope, subject)` retains at most `max_edges` (default `100`) active edges ordered by `observed_at`. Re-observing an existing `(relation, object)` refreshes its timestamps in place. Overflow evicts the oldest edge and sets `truncated: true` on that subject's adjacency list.
- **Snapshot isolation:** Updates publish an immutable snapshot via `arc-swap`. Policy evaluation scans the immutable snapshot with zero write-path contention.
- **Bounded graph predicates:** Language-2 policies support:
  - `edge_exists(collection, subject, relation, object)` — 1-hop check over unexpired edges (`now <= expires_at`).
  - `reachable(collection, from, relation, to, max_depth)` — bounded BFS with cycle tracking, explicit `max_depth` and `max_visited` budgets, and expiry filtering.
- **Authority separation:** Observed L7 edges stay in separate collections from authoritative grants. Traffic observation cannot silently create permission.

## Control-Plane Editing, Policy Authoring, and Proposals

Extend the integration host (`crates/ipe-integration/src/host/`) as the control-plane authoring service:

- **Integration CRUD:** `GET/PUT/PATCH/DELETE /v1/integrations/{id}` with immutable config revision history.
- **Policy authoring:** `GET/POST /v1/policies`, `GET/PUT/DELETE /v1/policies/{id}` managing `PolicyDocument`s (preserving `ExternalPolicy` provenance and `Modeled` vs. `Unsupported` sections).
- **Change proposals:**
  - `POST /v1/proposals` — create a proposal with `policy_id`, `base_revision`, candidate `PolicyDocument`, `rationale`, and `author`. Status starts as `Draft` or `Proposed`.
  - `POST /v1/proposals/{id}/dry-run` — evaluate the candidate document against fixture or snapshot facts using `ipe-core` without changing active enforcement.
  - `POST /v1/proposals/{id}/approve` and `POST /v1/proposals/{id}/reject` — record explicit review decisions with reviewer identity and timestamp.
  - `POST /v1/proposals/{id}/publish` — publish an `Approved` proposal to a configured data-plane scope (`POST /v1/scopes/{tenant}/{environment}/policies/{id}/revisions`). Rejects unapproved proposals and preserves active enforcement on stale revision errors.

## L7 / eBPF Edge Adapter

- **Inline enforcement:** eBPF (`tproxy`, `sockops`/`sk_msg`, or Cilium L7 redirect) forwards sockets to a userspace L7 HTTP adapter (compatible with Envoy `ext_authz` HTTP checks and direct proxy checks) that embeds `ipe-core`.
- **Fail-closed mapping:** `allow` returns `200 OK`; `deny` returns `403 Forbidden`; `indeterminate` (missing or expired evidence) returns `403 Forbidden` or `503 Service Unavailable` with decision metadata.
- **Linear edge capture:** On each L7 request, the adapter projects `(caller_identity, relation, target_service)` with `observed_at` and `expires_at` into the local `temporal_adjacency` collection without blocking policy evaluation.

## Requirements Coverage

| Source requirement | Acceptance criterion | Disposition | Design section | Verification |
| --- | --- | --- | --- | --- |
| prd-002::FR-1 | prd-002::AC-1 | Covered | Control-Plane Editing, Policy Authoring, and Proposals | Proposal authoring tests verifying `ExternalPolicy` provenance and `Unsupported` sections are retained. |
| prd-002::FR-2 | prd-002::AC-2 | Covered | Control-Plane Editing, Policy Authoring, and Proposals | Dry-run API tests verifying evaluation output with no active policy mutation. |
| prd-002::FR-3 | prd-002::AC-3 | Covered | Control-Plane Editing, Policy Authoring, and Proposals | Approval and publish tests rejecting unapproved proposals and stale revisions. |
| prd-003::FR-1 | prd-003::AC-1 | Covered | Plane Split; Control-Plane Editing, Policy Authoring, and Proposals | Existing bounded collector and credential tests; integration CRUD retains explicit operation grants. |
| prd-003::FR-2 | prd-003::AC-2 | Covered | Pluggable Collection Engines | Unit tests verifying `observed_at`, `expires_at`, and idempotent retries do not renew expiry. |
| prd-003::FR-3 | prd-003::AC-3 | Deferred | Pluggable Collection Engines | Deferred to RFC 014 live stream synchronization; linear envelope ordering is defined here. |
| prd-004::FR-1 | prd-004::AC-1 | Covered | Pluggable Collection Engines; L7 / eBPF Edge Adapter | Snapshot isolation, expiry, and bounded graph traversal tests with no provider I/O. |
| prd-004::FR-2 | prd-004::AC-2 | Covered | L7 / eBPF Edge Adapter | L7 adapter integration tests verifying `allow`, `deny`, and fail-closed `indeterminate` behavior. |
| prd-004::FR-3 | prd-004::AC-3 | Covered | Control-Plane Editing, Policy Authoring, and Proposals; L7 / eBPF Edge Adapter | Publish handoff and L7 response metadata report active policy revision and evidence basis. |

## Technical Acceptance Criteria

### Technical contract for temporal adjacency bounds

- Source: Proposed decision in this RFC; prd-004::FR-1.
- Given a `temporal_adjacency` collection with `max_edges = 100`, when 105 distinct edges are appended for one subject, then the subject retains the 100 most recent unexpired edges and marks `truncated = true`.
- On failure: Invalid scope, empty identifiers, or out-of-order conflicting sequence returns a typed error without mutating the published snapshot.
- Verification: Unit tests in `crates/ipe-core`.

### Technical contract for control-plane proposals

- Source: prd-002::FR-2, prd-002::FR-3.
- Given a proposal in `Draft` or `Proposed` state, when `POST /v1/proposals/{id}/publish` is called, then the control plane returns `409 Conflict` and sends no request to the data plane.
- Given an `Approved` proposal, when `POST /v1/proposals/{id}/publish` is called, then the control plane publishes the exact candidate revision to the target scope and transitions the proposal to `Published`.
- Verification: HTTP integration tests in `crates/ipe-integration`.

## Verification Plan

1. Validate structured documentation with `make docs-cms-check`.
2. Verify `temporal_adjacency` linear log, rolling 100-edge eviction, expiry, cycle protection, and `edge_exists`/`reachable` policy predicates via unit tests in `crates/ipe-core`.
3. Verify integration CRUD, policy authoring, dry-run, approval, and publish handoff via HTTP tests in `crates/ipe-integration`.
4. Verify inline L7 enforcement and linear edge capture via integration tests in `crates/ipe-server`.

## Evidence and Review

- Current behavior verified from `crates/ipe-core/src/runtime_facts.rs`, `crates/ipe-core/src/policy_document.rs`, `crates/ipe-integration/src/host/mod.rs`, and `crates/ipe-server/src/runtime.rs` at commit `09f4406`.
- Live kernel eBPF program loading requires Linux `CAP_BPF` and is outside macOS/CI unit tests; userspace L7 adapter verification uses loopback HTTP traffic matching the post-redirect interface.
