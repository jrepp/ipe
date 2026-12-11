# IPE domain model and mappings

This guide maps the current vocabulary to representative code and API fields.
Use the [project vocabulary](vocabulary-guide.md) for definitions and the [ontology audit](../docs-cms/memos/memo-008-ontology-audit.md) for findings and open decisions.
The map is a review aid, not a new storage schema or a claim that all proposed roles are implemented.

## Roles and evidence flow

```mermaid
flowchart LR
    Provider[External source] --> Read[Permitted source read and receipt]
    Read --> IR[Integration record]
    IR --> Review[Review catalog and evidence checks]
    IR -. Proposed authorized publication .-> RF[Runtime fact]
    PD[Active policy revision] --> Eval[Policy evaluation]
    RF --> Eval
    Eval --> Decision[Decision and evaluation status]
    Decision -. Proposed application .-> Gate[Action gate]
    Gate -. Proposed observation .-> Event[Enforcement event]
```

The dashed connections are proposed. The current integration host does not publish runtime facts.
A review catalog, evaluation result, external execution outcome, and actual enforcement event have different meanings.
A source declaration, native receipt, and matched evidence check do not establish that an external requirement was fulfilled.

## Domain-to-implementation map

| Concept | Current representation | Identity, boundary, and interpretation |
| --- | --- | --- |
| Integration installation | Host `Installation` under an integration ID. | Local hosted program, input, operation and output grants, schedule, and fact TTL. It is not a tenant or a separate deployment. [Host code](../crates/ipe-integration/src/host/mod.rs) |
| Source definition | `DefinitionId { namespace, resource, path }` and `Source { definition, revision, pointer }`. | Logical definition identity excludes source revision and content digest. A source reference identifies the revision and source pointer. [Model](../crates/ipe-integration/src/host/model.rs) |
| Operation description | V1 `Entity::Constraint`, projected by v2 `OperationDescription`. | V1 `control: ControlId` is an operation identity, not proof of a control mechanism. V2 uses `operation`, `source`, `record_revision`, `declared_enforcer`, and `requirements`. [Projection](../crates/ipe-integration/src/host/domain.rs) |
| Named operation requirement | V1 `Obligation` wrapper; its `requirement` is a tagged `Requirement` specification. | A named source condition is not automatically a party's duty. Preserve the v1 fields `obligation` and `control` in wire examples. [Model](../crates/ipe-integration/src/host/model.rs) |
| Governance policy, contract, control, handoff, principal, role assignment, contact method | V2 `Entity::Governance { record: GovernanceRecord }` with a nested `type`. | Source-backed descriptions and references. A nested governance `contract` is distinct from the rejected legacy top-level `contract` output kind. None grants authority. [Governance](../crates/ipe-integration/src/host/model.rs) |
| Integration fact | V1 `Entity::Fact` in a host `Record`. | Subject, predicate, value, authority, and optional execution; host record holds observation and expiry. The logical fact key uses subject and predicate inside its installation. It is not a runtime fact. [Model](../crates/ipe-integration/src/host/model.rs) |
| Association | `Entity::Association`. | Subject, predicate, target, context, authority, and resolution. Its logical identity includes all five; expiry belongs to the host record. A candidate is not a resolved link. [Model](../crates/ipe-integration/src/host/model.rs) |
| Evidence and receipt | `Entity::Evidence` is a typed record. Host `Record` also retains `receipts` and `source_evidence`. | Evidence supports a claim. A native receipt establishes a permitted read was recorded, not the correctness of every inferred relationship. [Host](../crates/ipe-integration/src/host/mod.rs) |
| Evidence check and fulfillment | V2 assessment maps V1 check values into `matched`, `not_matched`, or `unknown`; `fulfillment.status` remains `unknown`. | A caller's context selects evidence. It does not itself provide evidence or grant authorization. [Assessments](../crates/ipe-integration/src/host/assessments.rs) |
| Runtime fact | Scoped collection/key plus `FactRecord`. | Value, observation and expiry times, source revision, and local revision. Owner and ingestion mode are collection configuration, not fields of `FactRecord`. [Fact store](../crates/ipe-core/src/runtime_facts.rs) |
| Policy document and revision | `PolicyDocument`, `PolicyRevision`, and its external provenance where present. | Policy document ID and scoped revision identify the published version; the document contains modeled and unsupported sections. Source revision and digest refer to external source material, not the runtime revision. [Policy code](../crates/ipe-core/src/policy_document.rs) |
| Policy authoring, proposals, and replication lifecycle | `AuthoredPolicy`, `ChangeProposal`, `ProposalStatus`, `ReplicationStatus`, `PolicyTargeting`, `ImmutablePolicyRevision`, and `NodeAck`. | Control-plane state that governs review, tag-based targeting, shadow/enforce mode, immutable pull-based replication, and per-node acknowledgment without mutating policy content. [Proposals](../crates/ipe-integration/src/host/proposals.rs) |
| Temporal adjacency facts | `TemporalAdjacencyStore`, `EdgeEvent`, and `AdjacencySnapshot`. | Pluggable linear capture engine with a per-subject rolling recency buffer (default 100 edges) and explicit `truncated` marker, isolated from authoritative `FactStore` collections. [Temporal adjacency](../crates/ipe-core/src/temporal_adjacency.rs) |
| Per-policy evaluation result | `PolicyOutcome` and document `ExecutionStatus`. | `allow`, `deny`, `indeterminate`, or `not_applicable` describe individual evaluation results. [Evaluator](../crates/ipe-core/src/runtime_policy.rs) |
| Aggregate HTTP decision | `decision` and `evaluation_status` in `POST /v1/scopes/{tenant}/{environment}/evaluate`. | `decision` is `allow` or `deny`. `evaluation_status` can be `indeterminate` while `decision` is `deny`. [Server](../crates/ipe-server/src/runtime.rs) |
| External outcome | Host `Entity::Outcome`, keyed by `ExecutionId`. | A provider-reported result for an external execution; it is not an IPE evaluation result or proof that a requirement was fulfilled. [Model](../crates/ipe-integration/src/host/model.rs) |
| Review catalog | Integration host retained candidate/accepted catalog. | Selecting a catalog supports local review. It is not the runtime policy catalog and does not activate enforcement. [Host guide](integration-host.md#review-catalogs-and-operation-explanations) |

## Policy data vs. policy lifecycle

IPE separates **policy data** (immutable content evaluated at runtime) from **policy lifecycle** (mutable control-plane state that controls review, targeting, and replication). Changing lifecycle state never mutates the content or digest of a published policy revision.

| Layer | Owns | Mutability | Code location |
| --- | --- | --- | --- |
| **Policy data (content)** | `PolicyDocument`, typed `PolicyData` parameters (`policy.*`), `PolicySection` (`Modeled` or `Unsupported`), `ExternalPolicy` provenance, and content digest (`sha256`). | Immutable per revision. Any edit creates a new revision with a new digest. | [`policy_document.rs`](../crates/ipe-core/src/policy_document.rs), [`proposals.rs`](../crates/ipe-integration/src/host/proposals.rs) |
| **Authoring and proposal lifecycle** | `ChangeProposal`, `ProposalStatus` (`draft`, `proposed`, `approved`, `rejected`, `published`), `base_revision` CAS check, diff summary, `DryRunReport`, and `ReviewDecision`. | Mutable on the control plane until approved, rejected, or published. Review and dry-run never activate enforcement. | [`proposals.rs`](../crates/ipe-integration/src/host/proposals.rs) |
| **Replication and rollout lifecycle** | `ReplicationStatus` (`draft`, `proposed`, `approved`, `published`, `active`, `superseded`, `revoked`), `PolicyTargeting` (`target_tags`, `sample_rate_bps`, `mode`: `shadow` or `enforce`), `ImmutablePolicyRevision`, and per-node `NodeAck` (`synced`, sampling counts). | Mutable on the control plane; enforcement and sampling nodes pull only `published` or `active` immutable revisions matching their tags. | [`proposals.rs`](../crates/ipe-integration/src/host/proposals.rs), [`host/mod.rs`](../crates/ipe-integration/src/host/mod.rs) |
| **Runtime evidence (facts)** | Scoped expiring `FactRecord` values (`FactStore`) and observed rolling graph edges (`TemporalAdjacencyStore`). | Updated independently of policy revisions; finite TTLs expire without creating a new policy revision. | [`runtime_facts.rs`](../crates/ipe-core/src/runtime_facts.rs), [`temporal_adjacency.rs`](../crates/ipe-core/src/temporal_adjacency.rs) |

### Key invariants

- **Agent test-policy slots stay in shadow mode:** Agents can manage a fixed set of test policies (`PUT /v1/test-policies/{id}`, capped at `16`). The control plane forces `mode: shadow` on every test policy so nodes record and sample outcomes without blocking traffic. Promoting a rule to `enforce` requires a `ChangeProposal` and explicit control-plane approval.
- **Pull-based immutable replication:** Enforcement and sampling points fetch tag-matched immutable revisions (`GET /v1/policies/fetch?tags=...` and `GET /v1/policies/{id}/revisions/{revision}`), verify the `sha256` digest, and acknowledge receipt (`POST /v1/policies/{id}/ack`). Unapproved proposals and `revoked` policies are excluded from fetches.
- **Current crate boundary:** `ipe-core` defines runtime `PolicyDocument` and `PolicyRevision`; `ipe-integration` mirrors the wire document shape in `PolicyDocumentDraft` so the control plane does not depend on RocksDB. Any wire schema change must keep both sides compatible.

## Proposed roles and records

[RFC 018](../docs-cms/rfcs/rfc-018-evidence-system-map.md) defines integration point, modeling activity, evaluation service, enforcement point, evidence dependency, policy exception, and access grant as proposed logical concepts.
An enforcement point applies a result to an action. An evaluator computes a result. Co-location does not make the roles identical.
A declared enforcer is a source claim, not proof of an active enforcement point.
Do not map a proposed role to a current API or imply deployment identity until an implementation design and tests define that mapping.

The sample [product qualification data](../tools/product-ship-mocks/data.json) uses `controls` for checklist conditions.
That is a prototype-specific shape. Do not treat it as the governance `Control` schema or proof of an enforcement mechanism.

## Applying the model

1. State the component, scope, authority, and time basis before using an ambiguous noun.
2. Choose the vocabulary term for prose and the actual schema name for code, payloads, and examples.
3. Record whether a claim is declared, provider-reported, inferred, unknown, or an observed IPE result.
4. Preserve source revision, mapped record revision, runtime revision, and policy revision as distinct values.
5. Review schema and wire compatibility before renaming public fields. Add boundary and failure tests for behavior changes.
6. Label proposals and sample data. Update this map and the vocabulary when an implemented meaning changes.
