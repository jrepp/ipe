---
title: Line-rate verification and test plan for control plane, temporal facts, and L7 eBPF edge
author: IPE maintainers
created: 2026-12-10
tags: [control-plane, ebpf, l7, testing]
id: memo-009
project_id: ipe
doc_uuid: c717bd08-e75c-44d1-a80f-8a4b9bd03d8e
---

# Overview and Test Plan Identity

- **Plan ID:** `TP-IPE-LINERATE-V1`
- **Governing Design:** [RFC 020](../rfcs/rfc-020-control-plane-pluggable-facts-l7.md), [Domain Model](../../docs/domain-model.md), [Integration SDK](../../docs/integration-sdk.md)
- **Scope:** Full verification of pluggable temporal adjacency facts, control-plane authoring and replication lifecycle, literate Rust and TypeScript client SDKs, shadow/enforce L7 edge adapters, fixed-buffer fact sinks, and Linux kernel eBPF socket attachment.

This document is organized as a sequential reader. Every test case carries a stable semantic identifier of the form `TP-<DOMAIN>-<AREA>-<NNN>`. Normal-case functional tests execute through the typed Rust and TypeScript client SDKs; raw HTTP and JSON tests are reserved for negative boundary and adversarial checks.

---

# Chapter 1: Core Engine and Pluggable Temporal Fact Storage

## Section 1.1: Temporal Adjacency Ring Buffer and Eviction

### `TP-CORE-ADJ-001` — Rolling Recency Buffer Capacity and Truncation Signal
- **Objective:** Confirm that each `(scope, collection, subject)` retains at most `max_edges` (default `100`) unexpired edges and sets `truncated = true` when oldest-first eviction occurs.
- **Preconditions:** A `TemporalAdjacencyStore` with a registered collection using `DEFAULT_MAX_EDGES = 100`.
- **Procedure:** Append `105` distinct `Assert` edge events for one subject with monotonically increasing `seq` and `observed_at`. Read the immutable `AdjacencySnapshot`.
- **Exit Criteria:** Exactly `100` edges remain; the oldest `5` edges are absent; the newest `100` edges are present in recency order; `SubjectAdjacency.truncated` is `true`.
- **Status:** Implemented in `crates/ipe-core/src/temporal_adjacency.rs`.

### `TP-CORE-ADJ-002` — In-Place Refresh Without Spurious Eviction
- **Objective:** Confirm that re-observing an existing `(relation, object)` refreshes `observed_at` and `expires_at` in place and moves the edge to the most-recent position without evicting another edge or setting `truncated`.
- **Preconditions:** Collection configured with `max_edges = 2` and two distinct active edges.
- **Procedure:** Append a new `Assert` event for the older of the two edges with a later `observed_at` and `expires_at`.
- **Exit Criteria:** Both edges remain present, `truncated` remains `false`, and the refreshed edge reflects the updated deadline.
- **Status:** Implemented in `crates/ipe-core/src/temporal_adjacency.rs`.

### `TP-CORE-ADJ-003` — Idempotent Retries, Stale Sequences, and Conflicting Payloads
- **Objective:** Confirm that linear event delivery obeys RFC 014 replay and freshness rules.
- **Preconditions:** Registered collection with an accepted event at `(source_id, seq = 1)`.
- **Procedure:** Replay the identical event at `seq = 1`; submit a modified payload at `seq = 1`; submit an older sequence after `seq = 2`.
- **Exit Criteria:** Identical retry returns `deduplicated = true` without advancing snapshot revision or extending `expires_at`; conflicting payload returns `AdjacencyError::ConflictingSequence`; stale sequence returns `AdjacencyError::StaleSequence`.
- **Status:** Implemented in `crates/ipe-core/src/temporal_adjacency.rs`.

### `TP-CORE-ADJ-004` — Explicit Revocation and Scope Isolation
- **Objective:** Confirm that `EdgeEventKind::Revoke` removes an active edge and that edges in one `(tenant, environment)` scope are never visible in another scope.
- **Preconditions:** Active edges in `acme/prod` and `acme/staging`.
- **Procedure:** Append a `Revoke` event in `acme/prod` and query both scopes.
- **Exit Criteria:** The revoked edge is absent in `acme/prod`; `acme/staging` is unaffected; cross-scope reads return empty slices.
- **Status:** Implemented in `crates/ipe-core/src/temporal_adjacency.rs`.

## Section 1.2: Bounded Graph Predicates in Language-2 Policies

### `TP-CORE-POL-001` — Direct and Transitive Predicates Under Expiry and Cycles
- **Objective:** Confirm that `edge_exists` and `reachable` evaluate deterministically against immutable snapshots, terminate on cycles, enforce `max_depth` and `max_visited` budgets, and respect exclusive expiry (`expires_at > now`).
- **Preconditions:** Compiled language-2 policy referencing `edge_exists` and `reachable` evaluated against a cyclic graph `a -> b -> c -> a` and `c -> d`.
- **Procedure:** Evaluate at `now < expires_at` with depth `3` (match), depth `2` (deny), missing target (deny, no infinite loop), and `now == expires_at` (deny). Evaluate without an adjacency snapshot attached.
- **Exit Criteria:** Valid path returns `Allow` with `evidence_deadline` equal to the minimum `expires_at` along the matched path; missing adjacency snapshot fails closed with `Indeterminate(MissingFact)`; exceeded visit budget returns `Indeterminate(BudgetExceeded)`.
- **Status:** Implemented in `crates/ipe-core/src/runtime_policy.rs`.

---

# Chapter 2: Control-Plane Lifecycle, Authoring, and Literate SDKs

## Section 2.1: Integration Management and Policy Authoring

### `TP-CP-CRUD-001` — Full Integration Lifecycle via Typed Rust SDK
- **Objective:** Confirm that operators can install, partially edit, inspect, and delete integrations without corrupting durable state.
- **Preconditions:** Running `ipe-integration` control-plane host accessed via `ipe_integration::client::ControlPlaneClient`.
- **Procedure:** Call `upsert_integration`, `patch_integration` with `IntegrationPatch`, `get_integration`, and `delete_integration`.
- **Exit Criteria:** Partial edits preserve untouched fields; deletion removes the integration and subsequent reads return `404 Not Found`.
- **Status:** Implemented in `crates/ipe-integration/src/host/proposal_tests.rs`.

### `TP-CP-PROP-001` — Proposal State Machine, Dry-Run Isolation, and Controlled Publish
- **Objective:** Confirm that authoring, dry-run testing, approval, and publication remain strictly separated and that unapproved proposals cannot publish.
- **Preconditions:** Control-plane host and loopback data-plane receiver accessed via `ControlPlaneClient`.
- **Procedure:** Author `PolicyDocument` v1 via `PolicyDocumentBuilder`; reject stale `base_revision` (`409`); create valid proposal; execute `dry_run_proposal`; attempt `publish_proposal` before approval; approve and publish; attempt to delete the published policy.
- **Exit Criteria:** Dry-run executes `/policies/test` with zero `/revisions` calls; unapproved publish returns `409 Conflict`; approved publish records `PublishReceipt` and transitions proposal to `published`; deleting a published policy returns `409 Conflict`.
- **Status:** Implemented in `crates/ipe-integration/src/host/proposal_tests.rs`.

## Section 2.2: Fixed Test-Policy Slots and Pull-Based Replication

### `TP-CP-REPL-001` — Agent Test-Policy Slots, Tag Filtering, Node Ack, and Revocation
- **Objective:** Confirm that agents manage a bounded set of `shadow` test policies (`MAX_TEST_POLICIES = 16`), that nodes pull only tag-matched published/active revisions, and that node acks drive `Published -> Active` replication state.
- **Preconditions:** Control-plane host accessed via `ControlPlaneClient`.
- **Procedure:** Call `upsert_test_policy` requesting `mode: enforce` (verify forced downgrade to `shadow`); add a non-matching `env=dev` test policy; submit an unapproved proposal; call `fetch_policies_for_tags` for `env=prod,tier=edge`; approve and release the proposal; fetch exact immutable revision and call `ack_policy`; call `revoke_policy` and fetch again.
- **Exit Criteria:** Unapproved proposals and non-matching tags are excluded from fetch; `ack_policy` with matching digest sets `synced = true` and transitions `replication_status` to `active`; `revoke_policy` excludes the policy from subsequent fetches.
- **Status:** Implemented in `crates/ipe-integration/src/host/proposal_tests.rs`; 17th test-slot cap overflow test planned.

### `TP-CP-SDK-001` — TypeScript Client SDK Wire Compatibility and Strict Typing
- **Objective:** Confirm that `PolicyDocumentBuilder`, `PolicyTargetingBuilder`, `ControlPlaneClient`, and `FactSinkClient` typecheck under strict TypeScript and speak the live wire protocol.
- **Preconditions:** Node.js >= 22.18 and `testing/integration/control-plane-sdk.ts`.
- **Procedure:** Run `node --test control-plane-sdk.test.ts` and `npm run check` (`tsc --noEmit`).
- **Exit Criteria:** All builder and HTTP protocol tests pass with zero TypeScript compiler errors.
- **Status:** Unit and HTTP tests implemented; `tsc --noEmit` requires `npm ci` in `testing/integration`.

## Section 2.3: Negative and Adversarial Boundary Tests

### `TP-SEC-NEG-001` — Strict JSON, Auth, Size Limits, and SSRF Rejection
- **Objective:** Confirm that malformed or adversarial inputs fail closed before mutating state or performing outbound requests.
- **Preconditions:** Running control-plane host.
- **Procedure:** Send raw HTTP requests containing duplicate JSON keys, unknown fields, bodies exceeding `160 KiB`, missing/invalid bearer tokens, non-loopback `http://` dry-run/publish target URLs, and forged digests in `/ack`.
- **Exit Criteria:** Duplicate keys and unknown fields return `400`; missing/invalid auth returns `401`; unsafe target URLs return `400` with zero outbound network calls; forged ack digest marks `synced: false` without activating replication.
- **Status:** Partially covered by existing host tests; dedicated negative suite for proposals and acks planned.

---

# Chapter 3: L7 Edge Adapter, Shadow Mode, and Fact Sink

## Section 3.1: Shadow vs. Enforce Behavior and Web-Standard Scraping

### `TP-L7-SHADOW-001` — Record-Only Shadow Mode and Fixed-Buffer Fact Sink
- **Objective:** Confirm that default `enforce: false` mode never blocks traffic (`200 OK`), records rolling L7 edges, evicts oldest sink events cleanly at capacity, and exposes NDJSON and Prometheus scrape endpoints.
- **Preconditions:** `L7EdgeAdapter` configured with `enforce = false` and `max_sink_events = 2`, exercised via `L7EdgeClient`.
- **Procedure:** Send three L7 checks (`svc:api -> svc:billing`, `svc:api -> svc:auth`, `svc:api -> svc:billing`); scrape `/v1/l7/sink` (NDJSON), `/metrics` (Prometheus), and `/v1/l7/adjacency/svc:api`.
- **Exit Criteria:** All three checks return HTTP `200` with accurate `x-ipe-decision` headers (`deny`, `allow`, `allow`); NDJSON contains the two most recent events (`seq = 2, 3`); Prometheus reports `ipe_l7_requests_total 3`, `ipe_l7_sink_buffer_len 2`, and `ipe_l7_sink_dropped_total 1`; adjacency slice contains both targets.
- **Status:** Implemented in `crates/ipe-server/src/l7_edge.rs`.

### `TP-L7-ENFORCE-001` — Inline Enforcement and Fail-Closed Indeterminate Mapping
- **Objective:** Confirm that `enforce: true` blocks denied requests (`403 Forbidden`), permits allowed requests (`200 OK`), and fails closed (`503 Service Unavailable`) when required evidence is missing or expired.
- **Preconditions:** `L7EdgeAdapter` with `enforce = true`, exercised via `L7EdgeClient`.
- **Procedure:** Issue pre-auth billing check (deny), auth check (allow + edge capture), post-auth billing check (allow), and a check against a policy referencing an unregistered/expired collection (indeterminate).
- **Exit Criteria:** Status codes match `403`, `200`, `200`, and `503` respectively.
- **Status:** Implemented in `crates/ipe-server/src/l7_edge.rs`.

---

# Chapter 4: Concurrency, Memory Safety, and Line-Rate Performance

## Section 4.1: Concurrency and Memory Ceilings

### `TP-CONC-SNAP-001` — Lock-Free Snapshot Evaluation Under Write Storm
- **Objective:** Verify zero reader stalls, deadlocks, or torn reads when policy evaluation runs concurrently with high-rate temporal edge ingestion.
- **Preconditions:** Multi-threaded harness with 16 evaluator threads and 4 writer threads appending 100,000 edges/sec to `TemporalAdjacencyStore`.
- **Procedure:** Run for 60 seconds while recording reader p99 latency and verifying every read sees a consistent snapshot revision.
- **Exit Criteria:** Zero panics or deadlocks; reader p99 remains within 2x of idle baseline; RSS remains bounded after warm-up.
- **Status:** Multi-threaded consistency test implemented in `crates/ipe-core/src/temporal_adjacency.rs`; sustained 100k/s latency profile planned.

### `TP-CONC-SAN-001` — AddressSanitizer and ThreadSanitizer Verification
- **Objective:** Detect data races, memory leaks, or undefined behavior across Rust and native C/RocksDB boundaries.
- **Preconditions:** Nightly Rust toolchain with ASan and TSan enabled (matching repository CI sanitizer configuration).
- **Procedure:** Run `ipe-core`, `ipe-server`, and `ipe-integration` test suites under ASan and TSan.
- **Exit Criteria:** Zero sanitizer findings.
- **Status:** Planned (CI sanitizer workflow exists for baseline crates; include new modules).

### `TP-CONC-SOAK-001` — 30-Minute Memory Ceiling Soak
- **Objective:** Confirm long-running memory stability under sustained rolling eviction in both `TemporalAdjacencyStore` and `FactSink`.
- **Preconditions:** Edge adapter configured with `max_edges = 100`, `MAX_LOG_ENTRIES = 100_000`, `max_sink_events = 1024`.
- **Procedure:** Stream 10,000,000 synthetic L7 requests across 1,000 subjects over 30 minutes with continuous NDJSON and Prometheus scraping.
- **Exit Criteria:** Process RSS stabilizes with less than 50 MiB growth after the first 2 minutes; zero dropped HTTP requests.
- **Status:** Planned.

## Section 4.2: Line-Rate Latency and Throughput Budgets

### `TP-PERF-CORE-001` — Criterion Microbenchmarks for Graph Predicates
- **Objective:** Measure pure evaluation latency of `edge_exists` and `reachable` with zero I/O.
- **Preconditions:** Criterion benchmark harness in `crates/ipe-core/benches/v2_evaluation.rs`.
- **Procedure:** Benchmark 1-hop `edge_exists` over a full 100-edge subject buffer and 3-hop `reachable` over a 1,000-node cyclic graph.
- **Exit Criteria:** 1-hop p99 under 5 microseconds; 3-hop p99 under 50 microseconds.
- **Status:** Implemented in `crates/ipe-core/benches/v2_evaluation.rs` (`v2_evaluate_edge_exists_100/1hop_100edges`: 434 ns median / 2.29M evals/s; `v2_evaluate_reachable_3hop/3hop_cyclic`: 12.10 µs median / 81.8K evals/s on Apple Silicon quick pass).

### `TP-PERF-L7-001` — L7 Adapter Throughput and Tail Latency Under Load
- **Objective:** Validate line-rate HTTP throughput and tail latency of `ipe-server` L7 checks with concurrent sink scraping.
- **Preconditions:** Release-compiled `ipe-server` L7 edge running on Linux with `oha` or `wrk` load generator.
- **Procedure:** Drive 10,000 to 50,000 requests/sec sustained for 5 minutes while scraping `/metrics` and `/v1/l7/sink` every second.
- **Exit Criteria:** Added latency p50 under 200 microseconds, p99 under 1 millisecond, p99.9 under 5 milliseconds; 0 non-expected errors.
- **Status:** Planned.

### `TP-PERF-EBPF-001` — Kernel eBPF Hook CPU and Connection Overhead
- **Objective:** Quantify kernel overhead added by the attached eBPF socket hook.
- **Preconditions:** Privileged Linux container with `bpftool prog profile` and `oha`.
- **Procedure:** Measure loopback/veth TCP connect throughput and CPU utilization with `cgroup/connect4` detached versus attached.
- **Exit Criteria:** Added CPU utilization under 2%; added connect latency under 5 microseconds.
- **Status:** Planned.

---

# Chapter 5: Linux Kernel eBPF Portability and Multi-Container End-to-End

## Section 5.1: Kernel Matrix and Container Self-Tests

### `TP-EBPF-SELF-001` — Standalone eBPF + L7 Container Self-Test
- **Objective:** Prove that `l7_socket_probe.bpf.c` compiles to BPF ELF, passes the Linux kernel verifier, attaches to `cgroup/connect4`, and records live loopback L7 connections in its BPF hash map.
- **Preconditions:** Podman or Docker on Linux with `CAP_BPF` / `--privileged`.
- **Procedure:** Execute `./testing/ebpf-l7/run.sh`.
- **Exit Criteria:** Verifier accepts program; L7 checks return `403`, `200`, `200`; `bpftool map dump` reports >= 3 captured connections on port `18080`; pins detach cleanly on exit.
- **Status:** Implemented and verified on Linux `6.15.6-200.fc42.aarch64`.

### `TP-EBPF-E2E-001` — Two-Container Control-Plane and eBPF Edge Pod E2E
- **Objective:** Verify end-to-end interaction between a real `ipe-integration --host` control-plane container and a privileged eBPF L7 shadow/sampling edge container over shared loopback.
- **Preconditions:** Podman pod (`./testing/control-plane-e2e/run.sh`).
- **Procedure:** Start Container 1 (`ipe-integration`) and Container 2 (`ipe-ebpf-edge-e2e`). Verify test-policy shadow downgrade, tag filtering, NDJSON + Prometheus sink scraping, proposal approval and release, immutable pull + ack (`Published -> Active`), and kernel BPF map capture on ports `18080` and `9100`.
- **Exit Criteria:** All 8 stages pass and kernel BPF map confirms live captures on both ports.
- **Status:** Implemented and verified on Linux `6.15.6-200.fc42.aarch64`. Next increment: replace the Python L7 handler inside Container 2 with the compiled Rust `ipe-server` L7 binary.

### `TP-EBPF-MAT-001` — Multi-Kernel and Multi-Architecture Matrix
- **Objective:** Confirm BPF portability across supported production kernels and CPU architectures.
- **Preconditions:** Linux runners on kernels 6.1 LTS, 6.6 LTS, and 6.15+ for both `x86_64` and `aarch64`.
- **Procedure:** Execute `TP-EBPF-SELF-001` and `TP-EBPF-E2E-001` across the matrix.
- **Exit Criteria:** Clean load, attach, capture, and detach on every target kernel/arch.
- **Status:** Verified on Linux 6.15.6 `aarch64`; remaining matrix targets planned.

### `TP-EBPF-FAN-001` — Multi-Node Tag Routing and Sampling Convergence
- **Objective:** Confirm that multiple edge nodes with distinct tags receive only matching policies and sample accurately.
- **Preconditions:** One control-plane container and three edge containers tagged `env=prod,tier=edge`, `env=prod,tier=internal`, and `env=dev`, with policies at `sample_rate_bps` = `1000`, `2500`, and `10000`.
- **Procedure:** Send 10,000 requests per node and inspect per-node acks on the control plane.
- **Exit Criteria:** Each node pulls only matching policies; observed sample counts converge within +/- 2% of configured basis points; per-node `synced` status tracks independently.
- **Status:** Planned.

---

# Chapter 6: Fault Injection, Recovery, and Staged Production Rollout

## Section 6.1: Fault Injection and Resilience

### `TP-FAULT-CP-001` — Control-Plane Outage Continuity
- **Objective:** Confirm that data-plane L7 edge nodes continue operating uninterrupted when the control plane is unreachable.
- **Preconditions:** Running 2-container pod under continuous L7 load.
- **Procedure:** Stop Container 1 (`ipe-integration`) while driving traffic through Container 2.
- **Exit Criteria:** Edge node continues evaluating its last active immutable snapshot with zero request failures; when fact TTLs expire, decisions fail closed (`indeterminate`).
- **Status:** Planned.

### `TP-FAULT-DIGEST-001` — Tampered Policy Revision Rejection
- **Objective:** Confirm that an edge node rejects a policy payload whose `sha256` digest does not match the advertised revision digest.
- **Preconditions:** Mock or fault-injected control-plane proxy returning a modified document body with the original digest.
- **Procedure:** Trigger node policy fetch.
- **Exit Criteria:** Node rejects the tampered revision, retains its prior active revision, and reports `synced: false`.
- **Status:** Planned.

### `TP-FAULT-SINK-001` — Scraper Outage Backpressure Isolation
- **Objective:** Confirm that a stalled or absent NDJSON/Prometheus scraper never blocks or slows L7 request processing.
- **Preconditions:** Edge node with `max_sink_events = 1024`.
- **Procedure:** Stop all scrapes and send 20,000 L7 requests.
- **Exit Criteria:** Request latency stays within baseline; `ipe_l7_sink_dropped_total` equals `18976`; resuming scrapes immediately returns the latest `1024` events.
- **Status:** Planned.

### `TP-FAULT-RESTART-001` — Control-Plane Restart Persistence
- **Objective:** Confirm that restarting `ipe-integration` preserves all authored policies, test-policy slots, proposals, immutable revisions, and node acks.
- **Preconditions:** Control-plane container with active proposals and synced nodes.
- **Procedure:** Restart Container 1 and query `/v1/policies`, `/v1/proposals`, and `/v1/policies/fetch`.
- **Exit Criteria:** All state loaded from durable `state.json` matches pre-restart state exactly.
- **Status:** Planned.

## Section 6.2: Staged Rollout Gates for Real Workloads

### `TP-ROLLOUT-001` — Stage 0: Low-Rate Shadow Sampling (1% to 10%)
- **Objective:** Validate zero production impact on real traffic.
- **Procedure:** Deploy edge nodes with `enforce = false`, `sample_rate_bps = 1000`, and scrape `/metrics` + `/v1/l7/sink` into production observability.
- **Exit Criteria:** Added latency < 1 ms p99; CPU overhead < 2%; zero application errors attributable to the edge adapter over 24 hours.

### `TP-ROLLOUT-002` — Stage 1: Full Shadow Sampling on Canary Tag (100%)
- **Objective:** Validate policy accuracy against full real traffic before enforcement.
- **Procedure:** Raise `sample_rate_bps = 10000` on `tier=canary` nodes; audit every shadow `deny` and `indeterminate` event in `/v1/l7/sink`.
- **Exit Criteria:** Zero unexpected shadow denials or missing-fact indeterminates over 48 hours.

### `TP-ROLLOUT-003` — Stage 2: Canary Enforcement and Instant Revocation Drill
- **Objective:** Confirm safe transition to inline enforcement and rapid rollback.
- **Procedure:** Promote policy via `ChangeProposal -> Approve -> Release` with `mode = enforce` targeting `tier=canary`; execute a live revocation drill (`POST /v1/policies/{id}/revoke`) and measure time-to-clear across canary nodes.
- **Exit Criteria:** Canary nodes enforce cleanly with zero false-positive blocks; revocation clears enforcement within one poll interval.
