---
title: 'Kubernetes deployment: Helm chart and operator'
status: Draft
author: Jacob Repp
created: 2026-12-10T23:52:52Z
tags: [deployment, design, rfc]
id: rfc-020
project_id: ipe
doc_uuid: 63d4c8a1-9dd0-4cd7-a292-41789e95061d
---

# Summary

This RFC proposes a supported Kubernetes deployment path for IPE. It covers three
artifacts: a runtime image built from the current server profile, a Helm chart that
replaces the legacy chart in `deploy/helm/ipe`, and a small Kubernetes operator for
runtime state that manifests cannot reconcile. The operator owns policy publication
and activation, explicit collection and database migration, and credential rotation
restarts. The chart owns workload topology: the server, its access proxy, its
configuration, and its optional persistence. This RFC does not propose a deployment
profile for the integration workload, native mTLS or JWT authentication, or a metrics
listener. Those stay separate decisions.

# Motivation

IPE has no supported Kubernetes deployment today. The delivery artifacts that exist
describe a profile that no longer runs:

- The `Dockerfile` exposes the legacy data-plane port 9001 and metrics port 9090,
  health-checks a Unix socket path, and starts the server with a TOML `--config`
  flag. The current server reads `IPE_RUNTIME_CONFIG`, serves scoped HTTP endpoints,
  and exposes no such socket or TOML input.
- `deploy/helm/ipe/values.yaml` configures a service identity, a TCP and Unix data
  plane, a control plane, and memory or RocksDB storage backends. Those surfaces were
  removed with the legacy parser and interpreter.
- `deploy/README.md` states that the charts "have not been migrated to that profile".
- The design register lists "Release and deployment" as an open need
  ([memo-005](../memos/memo-005-workload-structure.md), prioritized work items 1
  and 2).

The current runtime profile ([runtime-data.md](../../docs/runtime-data.md)) has
deployment characteristics that raw manifests handle poorly:

- The listener refuses non-loopback bind addresses. Cluster clients need a
  TLS-terminating proxy in front of the server.
- Credentials are bearer secrets referenced through secret environment variables
  (`token_env`) and loaded once at startup. Rotation requires a restart.
- Collection definitions and bootstrap policies are static for the process lifetime.
  A schema change requires explicit migration to a new collection or database.
- Managed policy documents publish and activate through the policy API. Activation is
  a separate act from publication, and from fact writing.
- The bounded database returns `507` when its capacity is exhausted. Storage sizing
  and persistence are operator decisions.

A platform team that installs the legacy artifacts gets a server that does not start
against the current profile, or a configuration that misrepresents the security model.
The expected outcome of this RFC: one Helm release installs a working runtime, cluster
clients reach it over TLS, credentials move through secret references only, policy
changes follow a review-then-activate path, and upgrades and rollbacks have written,
tested procedures.

# Scope and terms

**Kubernetes operator** means a controller that watches cluster resources and
reconciles runtime state. This RFC never uses "operator" for a person. A person who
runs IPE is a **platform administrator**. (Earlier RFCs, for example
[RFC 012](../../rfcs/012-integration-runtime-and-discovery.md), use "operator" for
the configured-by person. This RFC says "administrator" or "platform team" instead.)

In scope: the runtime server image, the Helm chart, the Kubernetes operator, and the
user configuration surface for both.

Out of scope, each with a reason:

- **Integration workload deployment.** Memo-005 item 2 says to decide separately
  whether the integration host needs a deployable profile. This RFC ships none.
- **Enforcement workload.** The enforcement surface (RFC 017) is not a deployed
  profile yet.
- **Native mTLS or JWT.** The runtime profile uses bearer authentication behind a
  local TLS-terminating proxy. Changing the authentication profile is a server change.
- **Metrics listener.** The current profile does not serve one. Observability here
  means `/health`, `/ready`, and operator status conditions.
- **Backup, restore, and high availability.** The server owns one local database.
  Replicas do not share state. See "State and capacity" below.

# Requirements

These local requirements define the deployment slice. No separate PRD is needed yet;
a later PRD may adopt the same IDs. The design register row "Release and
deployment" and memo-005 prioritized work items 1 and 2 motivate them.

| ID | Requirement | Basis |
| --- | --- | --- |
| FR-1 | Ship a supported image and chart for the current runtime profile. | The delivery artifacts describe a removed profile. |
| FR-2 | Cluster clients reach the server without relaxing the loopback bind. | The runtime profile refuses non-loopback binds. |
| FR-3 | Credentials move through secret references; rotation is a restart. | The repository secret invariant; keys load once at startup. |
| FR-4 | Policy documents publish and activate declaratively, with explicit activation. | Mission principle 4; the policy API separates publication from activation. |
| FR-5 | Schema changes require explicit migration; a restart never reinterprets facts. | The runtime migration rule. |
| FR-6 | Probes use `/health` and `/ready`; no metrics-listener dependency. | The profile serves no metrics listener. |
| FR-7 | Persistence and capacity are explicit choices. | The bounded database returns `507` at capacity. |
| FR-8 | Security defaults and least-privilege grants. | Repository invariants; `evaluate` trusts caller attestation. |
| FR-9 | Upgrades and rollbacks have written, tested procedures. | Memo-005 prioritized work item 1. |
| FR-10 | The integration workload profile is decided separately. | Memo-005 prioritized work item 2. |

# Detailed Design

## Current delivery artifacts (verified)

Evidence checked at baseline `main@3e83a10`:

| Artifact | Legacy marker | Current-profile requirement |
| --- | --- | --- |
| `Dockerfile` | `EXPOSE 9001`, `EXPOSE 9090`, socket `HEALTHCHECK`, `CMD ["--config", "/etc/ipe/config.toml"]` | `IPE_RUNTIME_CONFIG` JSON input; `/health` and `/ready` HTTP checks |
| `deploy/helm/ipe/values.yaml` | `service.name: ipe-sidecar`, `dataPlane` (tcp/unix), `controlPlane`, `storage.policyBackend: memory/rocksdb`, metrics `serviceMonitor` | loopback bind, scoped credentials, collections, connectors |
| `deploy/README.md` | "these charts have not been migrated to that profile" | a chart that matches the running profile |

The current profile itself is verified from `docs/runtime-data.md` and the acceptance
fixture `scripts/accept-runtime-data.py`, which writes a real configuration: a
loopback `bind`, `input_schema`, `credentials` with `token_env` and per-credential
grants, `collections` with schema, TTL, and push or pull mode, and scoped `policies`.

## Target image

Rebuild the `Dockerfile` for the current profile before charting it:

1. Keep the multi-stage build and the non-root user (uid 1000, `nogroup`).
2. Start the server with `IPE_RUNTIME_CONFIG` pointing at the mounted configuration.
   Drop the TOML `--config` command.
3. Remove `EXPOSE 9001` and `EXPOSE 9090`. The server port comes from the
   configuration. The chart's proxy publishes the access port.
4. Replace the socket `HEALTHCHECK` with an HTTP check against `/health`, or drop it
   and rely on Kubernetes probes. Docker-only runs keep the HTTP check.
5. Keep the configuration mount read-only. The data directory stays writable only
   when persistence is enabled.

Image publishing is a release decision: registry location, tag scheme aligned with
IPE releases, checksums, and provenance. Memo-005's delivery row names these. This
RFC does not pick a registry (see Unresolved Questions).

## Helm chart (replacement)

The chart replaces `deploy/helm/ipe` with a breaking major version. One release
installs:

1. **Server workload.** A `Deployment` with one pod by default. The pod runs the
   server container and the proxy sidecar. A `StatefulSet` becomes the default only
   when persistence is enabled (see Unresolved Questions).
2. **Proxy sidecar.** The server refuses non-loopback binds, so cluster clients
   cannot reach it directly. The sidecar shares the pod network namespace, listens on
   the pod IP at the service port, terminates TLS, and forwards to
   `127.0.0.1:<server-port>`. The design does not relax the server bind. The proxy
   must not log the `Authorization` header (see Architectural concerns).
3. **Service.** `ClusterIP` targeting the proxy port. Local access uses
   `kubectl port-forward`. `LoadBalancer` and `Ingress` exposure stay out of the
   default (see Unresolved Questions).
4. **Credential references.** The chart maps each credential's `token_env` name to a
   key in an existing secret. It renders environment references, never secret values.
   An optional create mode generates secrets for demos and is labeled as such.
5. **Configuration.** Values render the runtime configuration JSON into a ConfigMap:
   scopes, collections, input schema, bootstrap policies, and connectors. The
   ConfigMap mounts read-only. `IPE_RUNTIME_CONFIG` points at it.
6. **Probes.** Liveness reads `/health`. Readiness reads `/ready`. Both endpoints
   need no credentials.
7. **Persistence.** Optional persistent volume claim for `database_path`, attached
   through `volumeClaimTemplates` when a `StatefulSet` is used. The default is an
   `emptyDir`, which loses facts on restart. The chart states this in `NOTES.txt`.
8. **NetworkPolicy.** Default-deny ingress except the proxy port. Egress allows DNS
   and the pull-connector targets named in values.
9. **Security defaults.** Carry over the hardened context from the legacy chart:
   drop all capabilities, read-only root filesystem, run as non-root uid 1000, and
   `fsGroup` for writable volumes.
10. **Removed legacy keys.** `dataPlane`, `controlPlane`, `storage` backends, the
    metrics listener, the metrics-port `ServiceMonitor`, and the sidecar service
    identity are deleted, not reinterpreted. An optional `ServiceMonitor` may scrape
    `/health` only.

## Kubernetes operator

Helm owns topology: what runs. The operator owns runtime state: what is active
inside a running server. Policy activation, migration, and rotation are ordered,
validated actions against a live API. They are not manifest state, so a chart cannot
express them.

All custom resources are namespaced. One namespace serves one server release.

### IpePolicySet

Declarative policy documents with an explicit activation step.

- `spec.serverRef` names the release. `spec.scope` carries `{tenant, environment}`.
- `spec.documents` hold policy sources inline or by ConfigMap reference.
- `spec.activation` is `manual` (default) or `automatic`.
- Reconcile order: validate each document through the candidate-testing path (which
  requires `inspect` and `evaluate` grants), publish the revision, then activate only
  when `spec.activation` permits. A validation failure publishes and activates
  nothing.
- `status` reports, per document: published revision, active revision, and conditions
  (validated, published, activated, failed).

Manual activation keeps a human in the loop: the administrator inspects the published
revision, then sets activation. This matches the mission principle that discovering
or writing a policy does not authorize enforcement. `automatic` requires an explicit
opt-in, and the operator's management credential holds `manage_policies` independently
of fact-writing grants.

### IpeMigration

Explicit collection or database migration. The runtime forbids silent reinterpretation
of facts after a schema change, so migration is a request, never a side effect.

- `spec.serverRef`, `spec.kind` (`collection` or `database`), `spec.from`, `spec.to`.
- `spec.dryRun` defaults to true. The operator plans first and reports the plan in
  `status`. Apply runs the documented migration procedure as a Job and records the
  result. The old collection stays intact until the administrator removes it.

### Credential rotation

The server loads keys once at startup, so rotation means a restart.

- The operator watches the secrets that credentials reference. On a change it triggers
  a rolling restart of the server workload and records the rotated generation in
  `status`.
- This behavior can be enabled or disabled per release. When disabled, the chart's
  `NOTES.txt` documents the manual equivalent (`kubectl rollout restart`).

### RBAC and credentials

The operator ServiceAccount needs get, list, and watch on referenced secrets, patch
on the server workload (restart), create on Jobs (migration), and status write on the
custom resources. Its access to the server API uses one management credential held in
a secret. That credential carries `inspect`, `evaluate`, and `manage_policies` in its
scope, and never a fact-writing grant. Fact writing stays with the workload
credentials. The RBAC manifest follows least privilege: no cluster scope, no wildcard
verbs.

### Implementation language

Open question. The repository is Rust, and `kube-rs` can build the operator. The
Kubernetes ecosystem tooling (kubebuilder, operator-sdk, envtest) centers on Go. The
operator is a separate delivery artifact with its own build and test chain, so its
language should follow operational tooling, not the repository language. This RFC
recommends a short spike and a recorded decision before implementation starts.

## Architectural concerns

1. **Loopback bind versus cluster access.** The sidecar proxy is the direct
   consequence of the loopback-only listener. The proxy adds a hop and a component
   that must be configured correctly: a TLS serving certificate, no `Authorization`
   logging, and bounded request bodies. A future server profile with native
   non-loopback and mTLS would remove or shrink the proxy.
2. **Secret handling.** Credentials travel as environment references to secret keys.
   Secret values never appear in arguments, URLs, pod specs, logs, or reports. This
   follows the repository invariant. Rotation is a restart, manual or operator-driven.
3. **Static configuration lifetime.** Collections, bootstrap policies, and schemas are
   static per process. A configuration change means a new rollout. The operator must
   not rewrite live state silently. A schema change means an explicit `IpeMigration`.
4. **Policy separation.** Bootstrap policies are static configuration. Managed policy
   documents publish and activate through the API. Publication is not activation, and
   activation authority is a separate grant (`manage_policies`). External policy
   discovery never triggers activation.
5. **Identity and grants.** Each credential carries a `{tenant, environment}` scope
   and independent grants. The `evaluate` grant trusts a workload to attest all input
   fields, including principal identity. The chart must not grant `evaluate` to
   writer credentials by default, and must not give it to untrusted end users.
6. **State and capacity.** The bounded database returns `507` at capacity. Persistence
   is an explicit choice: `emptyDir` loses facts on restart; a volume claim keeps
   them. Backups are out of scope. One replica is the safe default because replicas
   do not share one local database; the legacy chart's "increase replicas for HA"
   example does not apply to the current profile.
7. **Observability.** Liveness and readiness use `/health` and `/ready`. The profile
   serves no metrics listener, so the chart does not configure a metrics port. The
   operator surfaces reconciliation state as Kubernetes status conditions. Metrics and
   tracing belong to a future profile.
8. **Multi-tenancy topology.** One server per environment is the recommended default.
   Tenants are scopes within a server, and credentials bind a scope. A per-tenant
   server is an isolation choice for teams that need it. The topology decision does
   not block the chart.
9. **Supply chain.** The image build stays pinned (Rust toolchain, Debian base).
   Published images carry checksums and provenance. The chart passes lint and template
   tests. The operator is tested against a real API server before release.
10. **Upgrades and rollbacks.** Image, configuration, and policy revisions are
    separate axes. A server upgrade is a rollout with state kept in the database. A
    policy rollback activates a previous revision through the API or the operator. A
    chart rollback does not roll back facts.
11. **Resource limits.** The server enforces a 1 MiB JSON limit and bounded work.
    The chart sizes the server and proxy containers, and the proxy forwards bounded
    bodies. Connection handling stays the server's responsibility.

## User configuration elements

### Chart values

The replacement chart exposes these groups. Names are proposals; the chart is the
source of truth once built.

| Group | Keys (default) | Purpose |
| --- | --- | --- |
| `image` | `repository`, `tag` (chart appVersion), `pullPolicy`, `pullSecrets` | Runtime image |
| `runtime.config` | inline object: `bind` (loopback), `database_path`, `input_schema`, `collections`, `policies`, `connectors` | Rendered to the configuration ConfigMap |
| `runtime.existingConfigMap` | name (none) | Use a configuration ConfigMap owned elsewhere |
| `runtime.port` | `8080` | Server loopback port |
| `credentials` | list of `{name, existingSecret, secretKey, grants}` | Maps each `token_env` to a secret key; `grants` records `source_id`, `write_collections`, `evaluate`, `inspect`, `manage_policies` for review |
| `credentials.create` | `false` | Demo-only secret generation, labeled in `NOTES.txt` |
| `proxy` | `enabled` (true), `image`, `port`, `tls.existingSecret`, `resources` | TLS-terminating sidecar |
| `service` | `type: ClusterIP`, `port`, `annotations` | Access point |
| `persistence` | `enabled: false`, `storageClass`, `size`, `accessModes` | Database volume |
| `probes` | tunables for `/health` and `/ready` | Liveness and readiness |
| `resources` | server and proxy requests/limits | Sizing |
| `serviceAccount` | `create: true`, `name`, `annotations` | Workload identity |
| `securityContext`, `podSecurityContext` | hardened defaults | Non-root, read-only root filesystem, dropped capabilities |
| `networkPolicy` | `enabled`, egress targets | Ingress default-deny; egress allow list |
| `operator` | `enabled: false`, `rbac.create`, `watchNamespace` | Install the operator with the release |
| `serviceMonitor` | `enabled: false`, `/health` path only | Optional health scraping |

Removed with the major version: `config.service`, `config.memory`, `config.dataPlane`,
`config.controlPlane`, `config.storage`, `config.observability`, `metrics`, and the
legacy `replicaCount` HA example. A values file for the old chart fails lint with a
clear error instead of installing a broken profile.

### Operator custom resources

`IpePolicySet`:

| Field | Meaning |
| --- | --- |
| `spec.serverRef` | Target release in this namespace |
| `spec.scope.tenant`, `spec.scope.environment` | Credential scope for publication and activation |
| `spec.documents[].source` or `spec.documents[].configMapKeyRef` | Policy document content |
| `spec.activation` | `manual` (default) or `automatic` |
| `status.documents[]` | Published revision, active revision, conditions |

`IpeMigration`:

| Field | Meaning |
| --- | --- |
| `spec.serverRef` | Target release |
| `spec.kind` | `collection` or `database` |
| `spec.from`, `spec.to` | Migration endpoints |
| `spec.dryRun` | `true` by default; plan reported before apply |
| `status` | Plan, applied revision, failure reason |

## Requirements Coverage

No PRD owns this design yet. The requirements below are stated here with their
rationale. A later PRD may adopt the same IDs. The register row "Release and
deployment" and memo-005 prioritized work items 1 and 2 motivate FR-1 through FR-3
and FR-9.

| Source requirement | Acceptance criterion | Disposition | Design section | Verification |
| --- | --- | --- | --- | --- |
| FR-1: ship a supported image and chart for the current runtime profile | Image starts from `IPE_RUNTIME_CONFIG`; chart install reaches `/ready` | Covered | Target image; Helm chart | kind acceptance (AC-1) |
| FR-2: cluster clients reach the server without relaxing the loopback bind | TLS request through the service succeeds; direct pod-IP request is refused | Covered | Chart item 2; concern 1 | kind acceptance (AC-2) |
| FR-3: credentials move through secret references; rotation is a restart | No secret value in rendered manifests; rotated token works, old token fails | Covered | Chart item 4; operator rotation; concern 2 | manifest scan + kind acceptance (AC-3) |
| FR-4: policy documents publish and activate declaratively, with explicit activation | Published revision waits for activation; invalid document activates nothing | Covered | `IpePolicySet`; concern 4 | envtest/kind (AC-4) |
| FR-5: schema changes require explicit migration; restart never reinterprets facts | Dry-run plan precedes apply; old collection intact | Covered | `IpeMigration`; concern 3 | kind acceptance (AC-5) |
| FR-6: probes use `/health` and `/ready`; no metrics-listener dependency | Pods become ready; no metrics port configured | Covered | Chart items 6, 10; concern 7 | kind acceptance (AC-6) |
| FR-7: persistence and capacity are explicit choices | Facts survive restart with a volume claim; `emptyDir` loss is stated | Covered | Chart item 7; concern 6 | kind acceptance (AC-7) |
| FR-8: security defaults and least-privilege grants | Hardened context at runtime; default grants exclude `evaluate` for writers | Covered | Chart items 8, 9; concerns 5, 8 | runtime inspection + template tests (AC-8) |
| FR-9: upgrades and rollbacks have written, tested procedures | Image upgrade and policy rollback exercised once each | Covered | Concern 10; Adoption strategy | kind acceptance (AC-9) |
| FR-10: integration workload profile decided separately | No integration deployment artifact ships; deferral recorded | Deferred by design | Scope | this RFC's scope section |

## API Changes

- No change to the IPE runtime HTTP API. This design does not touch server behavior.
- New cluster APIs: the `IpePolicySet` and `IpeMigration` custom resources, operator
  RBAC, and the chart's replacement values surface.
- The chart values break against the legacy chart. The replacement is a major version.

## Data Model Changes

- Server data model: none.
- Cluster objects: custom resources, user-managed secrets, generated ConfigMaps, and
  an optional persistent volume claim.

## Migration Strategy

- Replace `deploy/helm/ipe` in place with the breaking major version. Delete legacy
  keys instead of mapping them. Record the replacement in release notes.
- Rebuild the `Dockerfile` for the current profile before the first charted release.
  Do not re-tag legacy images as current.
- Update `deploy/README.md` in the chart change, because it documents the legacy flow.
- Existing legacy deployments run an unsupported profile. Document the removal path:
  export policy content before deletion. The current server does not read legacy TOML.

## Technical Acceptance Criteria

### AC-1: supported install

Requirement: FR-1

- Source: memo-005 item 2.
- Given a local cluster (kind or k3d) and the chart with a fixture configuration
  shaped like `scripts/accept-runtime-data.py`, when the release installs, then the
  pod becomes ready and a scoped fact commit plus evaluation succeed through the
  service.
- On failure: an invalid configuration prevents readiness, and the pod event or
  status explains why. No partial listener starts.
- Verification: kind acceptance script; image build check.

### AC-2: proxy path

Requirement: FR-2

- Source: the runtime-data.md loopback rule.
- Given the installed release, when a TLS client requests through the ClusterIP
  service, then the request succeeds. When a client connects to the server container
  on the pod IP directly, then the server refuses it, because the bind is loopback.
- On failure: proxy misconfiguration fails the check loudly; the design never falls
  back to a non-loopback bind.
- Verification: kind acceptance with curl through the service and against the pod IP.

### AC-3: credential handoff and rotation

Requirement: FR-3

- Source: the repository secret invariant.
- Given rendered manifests, when they are inspected, then no secret value appears in
  arguments, environment literals, or URLs; only references do. Given a rotated
  secret, when the operator restarts the workload, then the new token succeeds and
  the old token receives `401`.
- On failure: rotation without restart leaves the old token valid; the operator must
  not report success before the rollout completes.
- Verification: manifest scan test; kind acceptance with two tokens.

### AC-4: policy activation

Requirement: FR-4

- Source: mission principle 4.
- Given an `IpePolicySet` with `activation: manual`, when it is applied, then the
  revision publishes and the status shows published-but-not-active. When the
  administrator sets activation, then the active revision updates. Given an invalid
  document, when it is applied, then validation fails and nothing publishes or
  activates.
- Verification: envtest or kind reconciliation test; candidate-testing path exercised
  before activation.

### AC-5: explicit migration

Requirement: FR-5

- Source: the runtime-data.md migration rule.
- Given a schema change, when `IpeMigration` runs with `dryRun: true`, then the plan
  reports without changing data. When applied, then the target collection receives
  migrated facts and the source collection stays intact. A plain restart after a
  schema change in configuration does not reinterpret existing facts.
- Verification: kind acceptance with a seeded collection.

### AC-6: probes without metrics

Requirement: FR-6

- Source: the current profile has no metrics listener.
- Given the installed release, when probes run, then `/health` and `/ready` answer
  without credentials and the pod reports ready. No template references a metrics
  port.
- Verification: kind acceptance; chart template test.

### AC-7: persistence choice

Requirement: FR-7

- Source: the bounded database.
- Given `persistence.enabled`, when the pod restarts, then facts survive. Given the
  `emptyDir` default, `NOTES.txt` states that restart loses facts. A `507` response
  is documented and surfaced in operator or chart notes.
- Verification: kind acceptance restart test.

### AC-8: security defaults

Requirement: FR-8

- Source: the repository invariants.
- Given the installed release, when the runtime is inspected, then the container runs
  as non-root with a read-only root filesystem and dropped capabilities, and the
  NetworkPolicy denies ingress except the proxy port. Default credential mappings do
  not grant `evaluate` to writer credentials.
- Verification: runtime inspection in kind acceptance; chart template test for grant
  mapping.

### AC-9: upgrade and rollback

Requirement: FR-9

- Source: memo-005 item 1.
- Given a running release, when the image tag upgrades, then state survives and the
  service recovers. When a policy rollback activates a previous revision, then the
  active revision changes and the status reflects it.
- Verification: kind acceptance exercising both procedures once.

### AC-10: integration workload deferral

Requirement: FR-10

- Source: memo-005 item 2.
- Given this RFC, when scope is reviewed, then no integration deployment artifact is
  proposed and the deferral reason is recorded.
- Verification: scope section of this RFC.

## Verification Plan

- **Image.** Build the rebuilt image, run it locally with a fixture configuration,
  and confirm `/ready` and one scoped commit. Detects: a Dockerfile that still
  targets the legacy profile.
- **Chart.** `helm lint` plus template unit tests for the secret-reference mapping,
  probe paths, proxy sidecar presence, and the absence of legacy keys. Detects:
  rendered manifests that leak secret values or keep removed surfaces.
- **Kind acceptance.** One script installs the release, then exercises AC-1 through
  AC-9 in order. Detects: topology mistakes (loopback reach, probe wiring,
  persistence) that template tests cannot see.
- **Operator.** Unit tests for each reconciliation path with a fake client, plus one
  end-to-end CRD flow on kind. Detects: activation without validation, migration
  without a plan, rotation reported before the rollout completes.
- **Security.** Manifest scan for literal secrets and a proxy log check for the
  `Authorization` header. Detects: credential leakage paths.
- Each check names the incorrect behavior it detects above. No performance target is
  claimed; none is measured yet. Leave that explicit until a workload exists.
- Shared Definition of Done: repository lint, pre-commit, and peer review apply to
  each implementation PR and are not repeated per criterion.

Implementation steps as reviewable outcomes, each with its own verification:

1. Rebuilt image plus Dockerfile change (image check).
2. Replacement chart plus `deploy/README.md` update (lint, templates, kind AC-1, 2,
   6, 8).
3. Acceptance script covering AC-1 through AC-9 (scripted evidence).
4. Operator with `IpePolicySet` and rotation (unit plus kind AC-3, 4).
5. `IpeMigration` (unit plus kind AC-5).

Steps 1 and 2 unblock a usable deployment. Steps 4 and 5 add reconciliation and can
follow. Step 3 gates claims about the deployment, not the other steps.

## Evidence and Review

- **Verified current behavior.** Legacy markers in `Dockerfile`,
  `deploy/helm/ipe/values.yaml`, and `deploy/README.md`; the current profile's
  configuration shape, grants, loopback rule, policy API split, and `507` behavior,
  from `docs/runtime-data.md` and `scripts/accept-runtime-data.py`. All checked at
  baseline `main@3e83a10`.
- **Proposed, not built.** The rebuilt image, the replacement chart, the operator,
  the custom resources, and the acceptance script.
- **Assumptions.** Single-cluster scope; a sidecar proxy is acceptable to platform
  teams; bearer tokens over in-cluster TLS are acceptable for this profile, as
  runtime-data.md states; one replica per database.
- **Evidence limitations.** No cluster run exists yet. Kind acceptance is planned,
  not performed. No load or capacity numbers are measured.
- **Reconsideration triggers.** A server profile with native non-loopback and mTLS
  would remove the proxy. A decision that the operator language must match the
  repository would change the delivery artifact. Evidence that platform teams want
  operator-owned topology would reopen the Helm/operator split.

# Drawbacks

- The proxy adds a hop and a component that must be secured correctly. A misconfigured
  proxy can leak tokens through logs or serve stale certificates.
- The operator adds a delivery artifact: build, RBAC, versioning, and review surface.
  Some of its behavior could start as documented CLI procedures.
- The chart replacement is breaking for anyone using the legacy examples, although
  those never produced a working current-profile deployment.
- The loopback constraint forces the sidecar pattern, which is less familiar than a
  chart that exposes the server port directly.

# Alternatives

## Alternative 1: Helm only, no operator

Document rotation as `kubectl rollout restart`, policy activation as a CLI job, and
migration as a manual Job. Simpler delivery and one artifact. Cost: no reconciliation,
no status conditions, and weaker GitOps for policy. Impact of not doing the operator:
acceptable for a first supported release. The chart alone satisfies FR-1, FR-2,
FR-6, FR-7, and FR-8. FR-3, FR-4, and FR-5 stay manual procedures.

## Alternative 2: operator-owned workload

Express the whole deployment as custom resources, with no values surface. Fully
declarative lifecycle. Cost: a larger implementation, two sources of truth for
topology, and more RBAC. Impact: delays the first supported deployment.

## Alternative 3: Kustomize base and overlays

No chart semantics or defaults system. Workable for internal use. Cost: weaker fit
for distribution and user customization. Impact: pushes configuration burden onto
every adopter.

## Alternative 4: no Kubernetes support

Keep the local profile only. Avoids the delivery surface entirely. Impact: blocks
platform-team adoption and leaves the register row open.

# Adoption Strategy

- Implement in the order listed in the Verification Plan: image, chart, acceptance,
  operator, migration.
- Update `deploy/README.md` with the chart change; it documents the legacy flow today.
- Move the design register row "Release and deployment" from Open to Draft with this
  RFC linked, then to a later state only when the artifacts ship.
- No documentation migration beyond `deploy/README.md` and the register. The runtime
  guides stay authoritative for server behavior.
- Announce the chart replacement in release notes. Legacy users have no supported
  upgrade path; the removal path is documented in Migration Strategy.

# Unresolved Questions

| Question | Owner | Blocking impact | Resolution or next step |
| --- | --- | --- | --- |
| Operator language: `kube-rs` or kubebuilder Go | Platform team | Blocks the operator PR only | Spike, then record the decision |
| `StatefulSet` versus `Deployment` default | Platform team | Affects AC-7 | Decide with the persistence design |
| Proxy implementation and image (envoy, nginx, or stunnel sidecar) | Platform team | Blocks the chart | Spike against AC-2 |
| Multi-tenancy topology: one server per environment versus per tenant | Product | Non-blocking for the chart | Decide before multi-tenant guidance ships |
| Credential create mode for demos | Chart maintainer | Non-blocking | Decide with chart values |
| Image registry, tags, checksums, provenance | Release owner | Blocks the first published image | Decide with the release baseline (memo-005 item 1) |
| Whether a `/health`-only ServiceMonitor is worth shipping | Observability owner | Non-blocking | Decide with the chart |

# Future Possibilities

- An enforcement workload deployment profile, once the RFC 017 surface exists.
- A deployable integration workload profile, after the memo-005 item 2 decision.
- A native non-loopback and mTLS or JWT server profile, which would remove or shrink
  the proxy.
- A metrics and tracing profile, which would replace the health-only scrape.
- Backup, restore, and high-availability designs for the bounded database.
