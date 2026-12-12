//! High-level embeddable policy execution engine and shared evaluation pipeline.
//!
//! [`PolicyEngine`] combines scoped key-value facts ([`FactStore`]), temporal
//! adjacency observations ([`TemporalAdjacencyStore`]), compiled language-2
//! policies ([`CompiledPolicy`]), and versioned [`PolicyDocument`] revisions
//! behind one pure-Rust, thread-safe API.
//!
//! By default, [`PolicyEngine::new`] runs completely in memory with no RocksDB
//! or native C++ dependency. Callers can embed it directly inside another
//! process (for example, a lease shim or credential broker), evaluate requests
//! against built-in snapshots or custom [`EvidenceSnapshot`] implementations,
//! issue non-transferable [`ActionPermit`] receipts, and load zero-parse
//! [`PolicyBundle`] artifacts.

use crate::bundle::{BundleError, PolicyBundle};
use crate::clock::{Clock, ClockError, SystemClock};
use crate::evidence::{CompositeSnapshot, EvidenceSnapshot};
use crate::permit::{ActionPermit, PermitError};
use crate::policy_document::{
    DocumentError, DocumentResult, ExecutionStatus, ExternalPolicy, PolicyCatalog, PolicyDocument,
    PolicyRevision,
};
use crate::runtime_facts::{
    CollectionConfig, FactError, FactMutation, FactRecord, FactSnapshot, FactStore, Schema, Scope,
    SnapshotInput,
};
use crate::runtime_policy::{
    CompileEnvironment, CompiledPolicy, EvalBudget, PolicyCompileError, PolicyOutcome,
};
use crate::temporal_adjacency::{
    AdjacencyCollectionConfig, AdjacencyError, AdjacencySnapshot, AppendReceipt, EdgeEvent,
    TemporalAdjacencyStore,
};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
#[cfg(feature = "persistence")]
use std::path::Path;
use std::sync::Arc;
use thiserror::Error;

pub use crate::bundle::MAX_POLICIES_PER_SCOPE;

/// Final enforcement decision returned to an embedding caller.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Deny,
}

/// Detailed evaluation status before fail-closed collapse to [`Decision`].
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationStatus {
    Allow,
    Deny,
    Indeterminate,
}

impl EvaluationStatus {
    /// Returns the canonical lowercase status string used by HTTP and L7 sinks.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Indeterminate => "indeterminate",
        }
    }
}

/// Per-policy evaluation outcome included in [`EngineDecision`].
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct PolicyEvaluation {
    pub policy: String,
    pub status: ExecutionStatus,
    pub reason: Option<String>,
    pub evidence_deadline: Option<i64>,
}

/// Per-document evaluation outcome included in [`EngineDecision`].
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct DocumentEvaluation {
    pub revision: u64,
    pub document_digest: String,
    pub external: Option<ExternalPolicy>,
    pub result: DocumentResult,
}

/// Output of evaluating a slice of compiled standalone policies against one
/// immutable snapshot before completion-clock finalization.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompiledEvalReport {
    pub status: EvaluationStatus,
    pub evidence_deadline: Option<i64>,
    pub policies: Vec<PolicyEvaluation>,
}

/// Complete result of evaluating one request against one immutable snapshot.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EngineDecision {
    /// Fail-closed enforcement decision (`Allow` only when at least one policy
    /// allows, no policy denies or is indeterminate, and evidence has not
    /// expired before completion).
    pub decision: Decision,
    /// Precedence-resolved status (`Deny` > `Indeterminate` > `Allow`).
    pub evaluation_status: EvaluationStatus,
    /// Unix timestamp (seconds) captured when evaluation started.
    pub evaluated_at: i64,
    /// Unix timestamp (seconds) verified before returning an allow decision.
    pub completed_at: i64,
    /// Immutable key-value fact snapshot revision used for this evaluation.
    pub snapshot_revision: u64,
    /// Immutable temporal adjacency snapshot revision used for this evaluation.
    pub adjacency_revision: u64,
    /// Earliest exclusive expiry deadline among consumed facts and edges.
    /// Lease shims can use this as an upper bound on short-lived credentials.
    pub evidence_deadline: Option<i64>,
    pub policies: Vec<PolicyEvaluation>,
    pub policy_documents: Vec<DocumentEvaluation>,
}

impl EngineDecision {
    /// Returns `true` only when the fail-closed decision is [`Decision::Allow`].
    pub fn is_allowed(&self) -> bool {
        self.decision == Decision::Allow
    }

    /// Issues a non-transferable [`ActionPermit`] bound to `(scope, input)`
    /// when this decision is [`Decision::Allow`] and has not expired.
    pub fn issue_permit(&self, scope: &Scope, input: &Value) -> Result<ActionPermit, PermitError> {
        if self.decision != Decision::Allow {
            return Err(PermitError::NotAllowed);
        }
        if self.evidence_deadline.is_some_and(|end| self.completed_at >= end) {
            return Err(PermitError::Expired);
        }
        let matched_policies = self
            .policies
            .iter()
            .filter(|p| p.status == ExecutionStatus::Allow)
            .map(|p| p.policy.clone())
            .collect();
        Ok(ActionPermit::new(
            scope.clone(),
            input,
            self.snapshot_revision,
            self.adjacency_revision,
            self.completed_at,
            self.evidence_deadline,
            matched_policies,
        ))
    }
}

/// Errors returned by [`PolicyEngine`] configuration, ingestion, and evaluation.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("fact store error: {0}")]
    Fact(#[from] FactError),
    #[error("temporal adjacency error: {0}")]
    Adjacency(#[from] AdjacencyError),
    #[error("policy compile error: {0}")]
    PolicyCompile(#[from] PolicyCompileError),
    #[error("policy document error: {0}")]
    Document(#[from] DocumentError),
    #[error("policy bundle error: {0}")]
    Bundle(#[from] BundleError),
    #[error("trusted clock error: {0}")]
    Clock(#[from] ClockError),
    #[error("invalid evaluation input: {0}")]
    InvalidInput(String),
    #[error("duplicate policy name in scope: {0}")]
    DuplicatePolicy(String),
    #[error("scope {tenant}/{environment} exceeded maximum of {max} policies")]
    PolicyLimitExceeded { tenant: String, environment: String, max: usize },
}

/// Borrowed inputs for [`evaluate_scope`], allowing any adapter (`PolicyEngine`,
/// HTTP runtime, L7 edge) to share the exact same evaluation and precedence
/// pipeline.
pub struct ScopeEvaluationContext<'a> {
    pub input_schema: &'a Schema,
    pub policies: &'a [CompiledPolicy],
    pub policy_revisions: Vec<PolicyRevision>,
    pub compile_environment: &'a CompileEnvironment,
    pub fact_snapshot: &'a FactSnapshot,
    pub adjacency: Option<(&'a Scope, &'a AdjacencySnapshot)>,
    pub input: &'a Value,
    pub now: i64,
    pub completed_at: i64,
    pub budget: EvalBudget,
}

/// Evaluates a slice of standalone compiled policies against any immutable
/// [`EvidenceSnapshot`], resolving precedence (`Deny` > `Indeterminate` >
/// `Allow`, default `Deny`).
pub fn evaluate_compiled_policies(
    policies: &[CompiledPolicy],
    input: &Value,
    evidence: &dyn EvidenceSnapshot,
    now: i64,
    budget: EvalBudget,
) -> CompiledEvalReport {
    let (mut allowed, mut denied, mut indeterminate) = (false, false, false);
    let mut earliest: Option<i64> = None;
    let mut results = Vec::with_capacity(policies.len());

    for policy in policies {
        let result = policy.evaluate_evidence(input, evidence, now, budget);
        if let Some(deadline) = result.evidence_deadline {
            earliest = Some(earliest.map_or(deadline, |old| old.min(deadline)));
        }
        let (status, reason) = match result.outcome {
            PolicyOutcome::Allow => {
                allowed = true;
                (ExecutionStatus::Allow, None)
            },
            PolicyOutcome::Deny => {
                denied = true;
                (ExecutionStatus::Deny, None)
            },
            PolicyOutcome::NotApplicable => (ExecutionStatus::NotApplicable, None),
            PolicyOutcome::Indeterminate(failure) => {
                indeterminate = true;
                (ExecutionStatus::Indeterminate, Some(format!("{failure:?}")))
            },
        };
        results.push(PolicyEvaluation {
            policy: policy.name.clone(),
            status,
            reason,
            evidence_deadline: result.evidence_deadline,
        });
    }

    let status = resolve_precedence(allowed, denied, indeterminate);
    CompiledEvalReport {
        status,
        evidence_deadline: earliest,
        policies: results,
    }
}

/// Applies the completion-clock evidence deadline check and collapses an
/// [`EvaluationStatus`] into the fail-closed `(Decision, EvaluationStatus)`
/// pair.
pub fn finalize_decision(
    status: EvaluationStatus,
    evidence_deadline: Option<i64>,
    completed_at: i64,
) -> (Decision, EvaluationStatus) {
    let expired = evidence_deadline.is_some_and(|end| completed_at >= end);
    let final_status = match status {
        EvaluationStatus::Deny => EvaluationStatus::Deny,
        EvaluationStatus::Indeterminate => EvaluationStatus::Indeterminate,
        EvaluationStatus::Allow if expired => EvaluationStatus::Indeterminate,
        EvaluationStatus::Allow => EvaluationStatus::Allow,
    };
    let decision =
        if final_status == EvaluationStatus::Allow { Decision::Allow } else { Decision::Deny };
    (decision, final_status)
}

/// Evaluates both standalone compiled policies and active [`PolicyRevision`]s
/// for one scope against immutable snapshots with canonical precedence and
/// completion-clock expiry enforcement.
pub fn evaluate_scope(ctx: ScopeEvaluationContext<'_>) -> Result<EngineDecision, EngineError> {
    ctx.input_schema
        .validate_value(ctx.input)
        .map_err(|e| EngineError::InvalidInput(e.to_string()))?;

    let compiled_report = match ctx.adjacency {
        Some((scope, adj)) => {
            let composite = CompositeSnapshot::new(scope, ctx.fact_snapshot, Some(adj));
            evaluate_compiled_policies(ctx.policies, ctx.input, &composite, ctx.now, ctx.budget)
        },
        None => evaluate_compiled_policies(
            ctx.policies,
            ctx.input,
            ctx.fact_snapshot,
            ctx.now,
            ctx.budget,
        ),
    };

    let (mut allowed, mut denied, mut indeterminate) = match compiled_report.status {
        EvaluationStatus::Allow => (true, false, false),
        EvaluationStatus::Deny => (
            false,
            compiled_report.policies.iter().any(|p| p.status == ExecutionStatus::Deny),
            false,
        ),
        EvaluationStatus::Indeterminate => (false, false, true),
    };
    let mut earliest = compiled_report.evidence_deadline;

    let mut document_results = Vec::with_capacity(ctx.policy_revisions.len());
    for revision in ctx.policy_revisions {
        let prepared = revision.prepare(ctx.compile_environment)?;
        let result = prepared.evaluate(ctx.input, ctx.fact_snapshot, ctx.now, ctx.completed_at);
        if let Some(deadline) = result.evidence_deadline {
            earliest = Some(earliest.map_or(deadline, |old| old.min(deadline)));
        }
        match result.status {
            ExecutionStatus::Allow => allowed = true,
            ExecutionStatus::Deny => denied = true,
            ExecutionStatus::Indeterminate => indeterminate = true,
            ExecutionStatus::NotApplicable => {},
        }
        document_results.push(DocumentEvaluation {
            revision: revision.revision,
            document_digest: revision.document_digest,
            external: revision.document.external,
            result,
        });
    }

    let raw_status = resolve_precedence(allowed, denied, indeterminate);
    let (decision, evaluation_status) = finalize_decision(raw_status, earliest, ctx.completed_at);

    Ok(EngineDecision {
        decision,
        evaluation_status,
        evaluated_at: ctx.now,
        completed_at: ctx.completed_at,
        snapshot_revision: ctx.fact_snapshot.revision(),
        adjacency_revision: ctx.adjacency.map_or(0, |(_, snap)| snap.revision()),
        evidence_deadline: earliest,
        policies: compiled_report.policies,
        policy_documents: document_results,
    })
}

fn resolve_precedence(allowed: bool, denied: bool, indeterminate: bool) -> EvaluationStatus {
    if denied {
        EvaluationStatus::Deny
    } else if indeterminate {
        EvaluationStatus::Indeterminate
    } else if allowed {
        EvaluationStatus::Allow
    } else {
        EvaluationStatus::Deny
    }
}

type PolicyMap = BTreeMap<Scope, Arc<Vec<CompiledPolicy>>>;

struct EngineInner {
    input_schema: Schema,
    facts: FactStore,
    adjacency: TemporalAdjacencyStore,
    catalog: PolicyCatalog,
    policies: ArcSwap<PolicyMap>,
    policy_write_lock: Mutex<()>,
    clock: Arc<dyn Clock>,
}

/// Thread-safe, cloneable, embeddable policy execution engine.
#[derive(Clone)]
pub struct PolicyEngine {
    inner: Arc<EngineInner>,
}

impl PolicyEngine {
    /// Creates an in-memory engine backed by [`SystemClock`] with no disk or
    /// RocksDB dependency.
    pub fn new(input_schema: Schema) -> Self {
        Self::with_clock(input_schema, Arc::new(SystemClock))
    }

    /// Creates an in-memory engine using a caller-supplied [`Clock`]
    /// (for example, [`crate::clock::MonotonicWallClock`] or
    /// [`crate::clock::FixedClock`]).
    pub fn with_clock(input_schema: Schema, clock: Arc<dyn Clock>) -> Self {
        Self {
            inner: Arc::new(EngineInner {
                input_schema,
                facts: FactStore::memory(),
                adjacency: TemporalAdjacencyStore::new(),
                catalog: PolicyCatalog::memory(),
                policies: ArcSwap::from_pointee(BTreeMap::new()),
                policy_write_lock: Mutex::new(()),
                clock,
            }),
        }
    }

    /// Opens a durable engine backed by RocksDB for key-value facts and policy
    /// revisions. Temporal adjacency observations remain bounded in memory.
    #[cfg(feature = "persistence")]
    pub fn open(
        input_schema: Schema,
        fact_db_path: impl AsRef<Path>,
        policy_db_path: impl AsRef<Path>,
    ) -> Result<Self, EngineError> {
        let facts = FactStore::open(fact_db_path)?;
        let catalog = PolicyCatalog::open(policy_db_path)?;
        Ok(Self {
            inner: Arc::new(EngineInner {
                input_schema,
                facts,
                adjacency: TemporalAdjacencyStore::new(),
                catalog,
                policies: ArcSwap::from_pointee(BTreeMap::new()),
                policy_write_lock: Mutex::new(()),
                clock: Arc::new(SystemClock),
            }),
        })
    }

    /// Returns the request input schema pinned for this engine.
    pub fn input_schema(&self) -> &Schema {
        &self.inner.input_schema
    }

    /// Registers a scoped key-value fact collection.
    pub fn register_collection(
        &self,
        scope: Scope,
        name: impl Into<String>,
        config: CollectionConfig,
    ) -> Result<(), EngineError> {
        self.inner.facts.register_collection(scope, name, config)?;
        Ok(())
    }

    /// Registers a scoped temporal adjacency collection.
    pub fn register_adjacency_collection(
        &self,
        scope: Scope,
        name: impl Into<String>,
        config: AdjacencyCollectionConfig,
    ) -> Result<(), EngineError> {
        self.inner.adjacency.register_collection(scope, name, config)?;
        Ok(())
    }

    /// Compiles and loads one language-2 policy into `scope`.
    ///
    /// Returns the compiled policy name. Rejects duplicate names within the
    /// same scope or more than [`MAX_POLICIES_PER_SCOPE`] policies.
    pub fn load_policy(&self, scope: Scope, source: &str) -> Result<String, EngineError> {
        let env = self.compile_environment(&scope);
        let compiled = CompiledPolicy::compile(source, &env)?;
        let name = compiled.name.clone();

        let _guard = self.inner.policy_write_lock.lock();
        let current = self.inner.policies.load();
        let mut next = (**current).clone();
        let mut group = next.get(&scope).map(|arc| (**arc).clone()).unwrap_or_default();
        if group.iter().any(|p| p.name == name) {
            return Err(EngineError::DuplicatePolicy(name));
        }
        if group.len() >= MAX_POLICIES_PER_SCOPE {
            return Err(EngineError::PolicyLimitExceeded {
                tenant: scope.tenant,
                environment: scope.environment,
                max: MAX_POLICIES_PER_SCOPE,
            });
        }
        group.push(compiled);
        next.insert(scope, Arc::new(group));
        self.inner.policies.store(Arc::new(next));
        Ok(name)
    }

    /// Atomically compiles and replaces all standalone policies for `scope`.
    ///
    /// If any policy fails to compile or has a duplicate name, the previously
    /// active policies remain untouched.
    pub fn replace_policies<S: AsRef<str>>(
        &self,
        scope: Scope,
        sources: &[S],
    ) -> Result<Vec<String>, EngineError> {
        if sources.len() > MAX_POLICIES_PER_SCOPE {
            return Err(EngineError::PolicyLimitExceeded {
                tenant: scope.tenant,
                environment: scope.environment,
                max: MAX_POLICIES_PER_SCOPE,
            });
        }
        let env = self.compile_environment(&scope);
        let mut compiled = Vec::with_capacity(sources.len());
        let mut names = Vec::with_capacity(sources.len());
        let mut seen = HashSet::with_capacity(sources.len());
        for source in sources {
            let policy = CompiledPolicy::compile(source.as_ref(), &env)?;
            if !seen.insert(policy.name.clone()) {
                return Err(EngineError::DuplicatePolicy(policy.name));
            }
            names.push(policy.name.clone());
            compiled.push(policy);
        }

        let _guard = self.inner.policy_write_lock.lock();
        let current = self.inner.policies.load();
        let mut next = (**current).clone();
        next.insert(scope, Arc::new(compiled));
        self.inner.policies.store(Arc::new(next));
        Ok(names)
    }

    /// Exports the active compiled policies for `scope` as a digest-verified
    /// [`PolicyBundle`] for zero-parse distribution to embedded workers.
    pub fn export_bundle(&self, scope: &Scope) -> Result<PolicyBundle, EngineError> {
        let policies_guard = self.inner.policies.load();
        let policies = policies_guard.get(scope).map(|arc| (**arc).clone()).unwrap_or_default();
        let mut collection_schemas = BTreeMap::new();
        for policy in &policies {
            for (name, schema) in &policy.collection_schemas {
                collection_schemas.insert(name.clone(), schema.clone());
            }
        }
        let bundle = PolicyBundle::build(
            scope.clone(),
            self.inner.input_schema.clone(),
            collection_schemas,
            policies,
        )?;
        Ok(bundle)
    }

    /// Verifies a [`PolicyBundle`], checks schema compatibility with this
    /// engine, and atomically activates its pre-compiled policies with zero
    /// parsing.
    pub fn load_bundle(&self, bundle: PolicyBundle) -> Result<Vec<String>, EngineError> {
        bundle.verify()?;
        if bundle.input_schema != self.inner.input_schema {
            return Err(EngineError::Bundle(BundleError::SchemaMismatch {
                policy: "<bundle>".into(),
                detail: "bundle input schema does not match engine input schema".into(),
            }));
        }
        let snapshot = self.inner.facts.snapshot(bundle.scope.clone());
        for (col, schema) in &bundle.collection_schemas {
            if let Ok(registered) = snapshot.schema(col) {
                if &registered != schema {
                    return Err(EngineError::Bundle(BundleError::SchemaMismatch {
                        policy: "<bundle>".into(),
                        detail: format!(
                            "collection {col:?} schema conflicts with registered store"
                        ),
                    }));
                }
            }
        }
        let names = bundle.policies.iter().map(|p| p.name.clone()).collect();
        let _guard = self.inner.policy_write_lock.lock();
        let current = self.inner.policies.load();
        let mut next = (**current).clone();
        next.insert(bundle.scope, Arc::new(bundle.policies));
        self.inner.policies.store(Arc::new(next));
        Ok(names)
    }

    /// Publishes an immutable [`PolicyDocument`] revision into `scope`.
    pub fn publish_document(
        &self,
        scope: Scope,
        document: PolicyDocument,
        expected_revision: Option<u64>,
        publisher: impl Into<String>,
        now: i64,
    ) -> Result<PolicyRevision, EngineError> {
        let env = self.compile_environment(&scope);
        let revision = self.inner.catalog.publish(
            scope,
            document,
            expected_revision,
            publisher.into(),
            now,
            &env,
        )?;
        Ok(revision)
    }

    /// Atomically commits push-mode key-value fact mutations.
    pub fn commit_facts(
        &self,
        scope: &Scope,
        collection: &str,
        source_id: &str,
        mutations: Vec<FactMutation>,
        now: i64,
    ) -> Result<Vec<Option<FactRecord>>, EngineError> {
        let records = self.inner.facts.commit(scope, collection, source_id, mutations, now)?;
        Ok(records)
    }

    /// Atomically replaces a pull-mode key-value fact collection snapshot.
    pub fn replace_snapshot(
        &self,
        scope: &Scope,
        collection: &str,
        source_id: &str,
        snapshot: SnapshotInput,
        now: i64,
    ) -> Result<Vec<FactRecord>, EngineError> {
        let records =
            self.inner.facts.replace_snapshot(scope, collection, source_id, snapshot, now)?;
        Ok(records)
    }

    /// Appends one linear temporal adjacency edge event.
    pub fn append_edge(&self, event: EdgeEvent) -> Result<AppendReceipt, EngineError> {
        let receipt = self.inner.adjacency.append(event)?;
        Ok(receipt)
    }

    /// Evaluates `input` in `scope` using this engine's configured [`Clock`].
    ///
    /// Captures the clock before evaluation and re-checks it on completion so
    /// evidence that expires mid-evaluation cannot produce an allow decision.
    pub fn evaluate_now(
        &self,
        scope: &Scope,
        input: &Value,
    ) -> Result<EngineDecision, EngineError> {
        let now = self.inner.clock.now()?;
        let mut decision =
            self.evaluate_with_budget(scope, input, now, now, EvalBudget::default())?;
        let completed_at = self.inner.clock.now()?;
        decision.completed_at = completed_at;
        let (final_decision, final_status) =
            finalize_decision(decision.evaluation_status, decision.evidence_deadline, completed_at);
        decision.decision = final_decision;
        decision.evaluation_status = final_status;
        Ok(decision)
    }

    /// Evaluates `input` in `scope` at an explicit deterministic clock `now`
    /// (Unix seconds) using the default [`EvalBudget`].
    pub fn evaluate(
        &self,
        scope: &Scope,
        input: &Value,
        now: i64,
    ) -> Result<EngineDecision, EngineError> {
        self.evaluate_with_budget(scope, input, now, now, EvalBudget::default())
    }

    /// Evaluates `input` in `scope` with explicit start/completion clocks and
    /// evaluation budget against this engine's internal fact and adjacency
    /// snapshots.
    pub fn evaluate_with_budget(
        &self,
        scope: &Scope,
        input: &Value,
        now: i64,
        completed_at: i64,
        budget: EvalBudget,
    ) -> Result<EngineDecision, EngineError> {
        let fact_snapshot = self.inner.facts.snapshot(scope.clone());
        let adj_snapshot = self.inner.adjacency.snapshot();
        let policies_guard = self.inner.policies.load();
        let policies: &[CompiledPolicy] =
            policies_guard.get(scope).map_or(&[], |arc| arc.as_slice());
        let policy_revisions = self.inner.catalog.active(scope);
        let compile_environment = self.compile_environment(scope);

        evaluate_scope(ScopeEvaluationContext {
            input_schema: &self.inner.input_schema,
            policies,
            policy_revisions,
            compile_environment: &compile_environment,
            fact_snapshot: &fact_snapshot,
            adjacency: Some((scope, &adj_snapshot)),
            input,
            now,
            completed_at,
            budget,
        })
    }

    /// Evaluates `scope`'s compiled policies directly against a host-supplied
    /// [`EvidenceSnapshot`] (for example, a live in-memory lease table in
    /// `latchkey`) without copying facts into [`FactStore`].
    pub fn evaluate_with_evidence(
        &self,
        scope: &Scope,
        input: &Value,
        evidence: &dyn EvidenceSnapshot,
        now: i64,
        completed_at: i64,
        budget: EvalBudget,
    ) -> Result<EngineDecision, EngineError> {
        self.inner
            .input_schema
            .validate_value(input)
            .map_err(|e| EngineError::InvalidInput(e.to_string()))?;

        let policies_guard = self.inner.policies.load();
        let policies: &[CompiledPolicy] =
            policies_guard.get(scope).map_or(&[], |arc| arc.as_slice());
        let report = evaluate_compiled_policies(policies, input, evidence, now, budget);
        let (decision, evaluation_status) =
            finalize_decision(report.status, report.evidence_deadline, completed_at);

        Ok(EngineDecision {
            decision,
            evaluation_status,
            evaluated_at: now,
            completed_at,
            snapshot_revision: evidence.revision(),
            adjacency_revision: evidence.adjacency_revision(),
            evidence_deadline: report.evidence_deadline,
            policies: report.policies,
            policy_documents: Vec::new(),
        })
    }

    fn compile_environment(&self, scope: &Scope) -> CompileEnvironment {
        let mut env = CompileEnvironment::new(self.inner.input_schema.clone());
        let snapshot = self.inner.facts.snapshot(scope.clone());
        for (name, config) in snapshot.collections() {
            env = env.collection(name, config.schema);
        }
        env
    }
}

#[cfg(test)]
#[path = "engine_tests.rs"]
mod tests;
