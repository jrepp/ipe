//! Pluggable linear temporal adjacency fact engine.
//!
//! Captures high-churn relationship observations (such as L7 traffic edges or
//! delegations) in a linear append-only log and projects them into an immutable,
//! lock-free snapshot of per-subject rolling recency buffers (default cap: 100
//! edges per subject). This store is intentionally isolated from authoritative
//! key-value facts in [`crate::runtime_facts::FactStore`].

use crate::runtime_facts::Scope;
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use petgraph::visit::{Bfs, GraphBase, IntoNeighbors, Visitable};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use thiserror::Error;

pub const DEFAULT_MAX_EDGES: usize = 100;
pub const DEFAULT_MAX_VISITED: usize = 512;
pub const MAX_LOG_ENTRIES: usize = 100_000;
const MAX_ID_BYTES: usize = 512;

const fn default_max_edges() -> usize {
    DEFAULT_MAX_EDGES
}

/// Configuration for one registered temporal adjacency collection.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdjacencyCollectionConfig {
    #[serde(default = "default_max_edges")]
    pub max_edges: usize,
    #[serde(default)]
    pub max_ttl_seconds: Option<i64>,
}

impl Default for AdjacencyCollectionConfig {
    fn default() -> Self {
        Self {
            max_edges: DEFAULT_MAX_EDGES,
            max_ttl_seconds: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EdgeEventKind {
    Assert,
    Revoke,
}

/// Immutable linear event emitted by a pluggable capture source (e.g., L7 proxy
/// or TLS uprobe daemon).
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeEvent {
    pub scope: Scope,
    pub collection: String,
    pub source_id: String,
    pub seq: u64,
    pub observed_at: i64,
    pub expires_at: i64,
    pub subject: String,
    pub relation: String,
    pub object: String,
    pub kind: EdgeEventKind,
}

/// Active edge retained inside a subject's rolling recency buffer.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct TemporalEdge {
    pub relation: String,
    pub object: String,
    pub observed_at: i64,
    pub expires_at: i64,
    pub source_id: String,
}

/// Rolling adjacency slice for one `(scope, collection, subject)`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct SubjectAdjacency {
    pub edges: Vec<TemporalEdge>,
    /// True if at least one older edge was evicted due to `max_edges`.
    pub truncated: bool,
}

/// Result of a 1-hop edge existence check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EdgeLookup {
    pub matched: bool,
    pub truncated: bool,
    pub earliest_deadline: Option<i64>,
}

/// Result of a bounded multi-hop reachability check.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ReachabilityResult {
    pub reachable: bool,
    pub hops: Option<usize>,
    pub visited: usize,
    pub truncated: bool,
    pub budget_exceeded: bool,
    pub earliest_deadline: Option<i64>,
}

/// Result of appending an event to the temporal adjacency store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppendReceipt {
    pub revision: u64,
    pub deduplicated: bool,
    pub evicted: bool,
}

#[derive(Debug, Error, Clone, Eq, PartialEq)]
pub enum AdjacencyError {
    #[error("collection {collection:?} is not registered for scope {tenant}/{environment}")]
    UnknownCollection { tenant: String, environment: String, collection: String },
    #[error("invalid edge event: {0}")]
    InvalidEvent(String),
    #[error("stale sequence {seq} for source {source_id:?} (high-water {current})")]
    StaleSequence { source_id: String, seq: u64, current: u64 },
    #[error("conflicting payload for source {source_id:?} at sequence {seq}")]
    ConflictingSequence { source_id: String, seq: u64 },
}

type CollectionKey = (Scope, String);
type SubjectKey = (Scope, String, String);
type SourceKey = (Scope, String, String);

/// Immutable snapshot of all temporal adjacency collections, published via `ArcSwap`.
#[derive(Clone, Debug, Default)]
pub struct AdjacencySnapshot {
    revision: u64,
    configs: BTreeMap<CollectionKey, AdjacencyCollectionConfig>,
    subjects: BTreeMap<SubjectKey, SubjectAdjacency>,
}

impl AdjacencySnapshot {
    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn has_collection(&self, scope: &Scope, collection: &str) -> bool {
        self.configs.contains_key(&(scope.clone(), collection.to_owned()))
    }

    /// Return all unexpired edges for a subject at clock `now`, preserving the
    /// `truncated` marker.
    pub fn subject_edges(
        &self,
        scope: &Scope,
        collection: &str,
        subject: &str,
        now: i64,
    ) -> SubjectAdjacency {
        let key = (scope.clone(), collection.to_owned(), subject.to_owned());
        match self.subjects.get(&key) {
            Some(adj) => SubjectAdjacency {
                edges: adj.edges.iter().filter(|edge| edge.expires_at > now).cloned().collect(),
                truncated: adj.truncated,
            },
            None => SubjectAdjacency::default(),
        }
    }

    /// 1-hop check over unexpired edges (`expires_at > now`).
    pub fn edge_exists(
        &self,
        scope: &Scope,
        collection: &str,
        subject: &str,
        relation: &str,
        object: &str,
        now: i64,
    ) -> EdgeLookup {
        let key = (scope.clone(), collection.to_owned(), subject.to_owned());
        let Some(adj) = self.subjects.get(&key) else {
            return EdgeLookup {
                matched: false,
                truncated: false,
                earliest_deadline: None,
            };
        };
        for edge in adj.edges.iter().rev() {
            if edge.expires_at > now && edge.relation == relation && edge.object == object {
                return EdgeLookup {
                    matched: true,
                    truncated: adj.truncated,
                    earliest_deadline: Some(edge.expires_at),
                };
            }
        }
        EdgeLookup {
            matched: false,
            truncated: adj.truncated,
            earliest_deadline: None,
        }
    }

    /// Bounded multi-hop BFS over unexpired edges with cycle tracking and explicit
    /// depth/node budgets.
    #[allow(clippy::too_many_arguments)]
    pub fn reachable(
        &self,
        scope: &Scope,
        collection: &str,
        from: &str,
        relation: &str,
        to: &str,
        max_depth: usize,
        max_visited: usize,
        now: i64,
    ) -> ReachabilityResult {
        if from == to {
            return ReachabilityResult {
                reachable: true,
                hops: Some(0),
                visited: 1,
                truncated: false,
                budget_exceeded: false,
                earliest_deadline: None,
            };
        }
        if max_depth == 0 || max_visited == 0 {
            return ReachabilityResult {
                reachable: false,
                hops: None,
                visited: 0,
                truncated: false,
                budget_exceeded: false,
                earliest_deadline: None,
            };
        }

        struct SnapshotGraph<'a> {
            snapshot: &'a AdjacencySnapshot,
            scope: &'a Scope,
            collection: &'a str,
            relation: &'a str,
            now: i64,
            max_depth: usize,
            max_visited: usize,
            meta: RefCell<HashMap<&'a str, (usize, Option<i64>)>>,
            truncated: RefCell<bool>,
            budget_exceeded: RefCell<bool>,
        }

        impl<'a> GraphBase for SnapshotGraph<'a> {
            type NodeId = &'a str;
            type EdgeId = ();
        }

        impl<'a> Visitable for SnapshotGraph<'a> {
            type Map = HashSet<&'a str>;
            fn visit_map(&self) -> Self::Map {
                HashSet::new()
            }
            fn reset_map(&self, map: &mut Self::Map) {
                map.clear();
            }
        }

        impl<'a> IntoNeighbors for &SnapshotGraph<'a> {
            type Neighbors = std::vec::IntoIter<&'a str>;
            fn neighbors(self, current: Self::NodeId) -> Self::Neighbors {
                let (depth, path_deadline) =
                    self.meta.borrow().get(current).copied().unwrap_or((0, None));
                if depth >= self.max_depth || *self.budget_exceeded.borrow() {
                    return Vec::new().into_iter();
                }
                let key = (self.scope.clone(), self.collection.to_owned(), current.to_owned());
                let Some(adj) = self.snapshot.subjects.get(&key) else {
                    return Vec::new().into_iter();
                };
                *self.truncated.borrow_mut() |= adj.truncated;

                let mut next = Vec::new();
                let mut meta = self.meta.borrow_mut();
                for edge in adj.edges.iter().rev() {
                    if edge.expires_at <= self.now || edge.relation != self.relation {
                        continue;
                    }
                    let next_deadline = Some(
                        path_deadline.map_or(edge.expires_at, |prior| prior.min(edge.expires_at)),
                    );
                    let target: &'a str = edge.object.as_str();
                    if !meta.contains_key(target) {
                        if meta.len() >= self.max_visited {
                            *self.budget_exceeded.borrow_mut() = true;
                            break;
                        }
                        meta.insert(target, (depth + 1, next_deadline));
                        next.push(target);
                    }
                }
                next.into_iter()
            }
        }

        let mut initial_meta = HashMap::new();
        initial_meta.insert(from, (0, None));
        let graph = SnapshotGraph {
            snapshot: self,
            scope,
            collection,
            relation,
            now,
            max_depth,
            max_visited,
            meta: RefCell::new(initial_meta),
            truncated: RefCell::new(false),
            budget_exceeded: RefCell::new(false),
        };

        let mut bfs = Bfs::new(&graph, from);
        while let Some(node) = bfs.next(&graph) {
            if node == to {
                let (hops, earliest_deadline) =
                    graph.meta.borrow().get(node).copied().unwrap_or((0, None));
                return ReachabilityResult {
                    reachable: true,
                    hops: Some(hops),
                    visited: bfs.discovered.len().saturating_sub(1).max(1),
                    truncated: *graph.truncated.borrow(),
                    budget_exceeded: false,
                    earliest_deadline,
                };
            }
            if *graph.budget_exceeded.borrow() {
                return ReachabilityResult {
                    reachable: false,
                    hops: None,
                    visited: graph.meta.borrow().len(),
                    truncated: *graph.truncated.borrow(),
                    budget_exceeded: true,
                    earliest_deadline: None,
                };
            }
        }

        let visited = graph.meta.borrow().len();
        let truncated = *graph.truncated.borrow();
        let budget_exceeded = *graph.budget_exceeded.borrow();
        ReachabilityResult {
            reachable: false,
            hops: None,
            visited,
            truncated,
            budget_exceeded,
            earliest_deadline: None,
        }
    }
}

#[derive(Default)]
struct WriterState {
    revision: u64,
    configs: BTreeMap<CollectionKey, AdjacencyCollectionConfig>,
    subjects: BTreeMap<SubjectKey, SubjectAdjacency>,
    /// Tracks the last accepted `(seq, event)` per `(scope, collection, source_id)`
    /// for idempotent retry detection and stale-sequence rejection.
    sources: BTreeMap<SourceKey, (u64, EdgeEvent)>,
    /// Bounded linear append-only log for audit/replay.
    log: VecDeque<EdgeEvent>,
}

/// Thread-safe linear temporal adjacency store with lock-free snapshot reads.
pub struct TemporalAdjacencyStore {
    writer: Mutex<WriterState>,
    published: ArcSwap<AdjacencySnapshot>,
}

impl Default for TemporalAdjacencyStore {
    fn default() -> Self {
        Self::new()
    }
}

impl TemporalAdjacencyStore {
    pub fn new() -> Self {
        Self {
            writer: Mutex::new(WriterState::default()),
            published: ArcSwap::from_pointee(AdjacencySnapshot::default()),
        }
    }

    pub fn register_collection(
        &self,
        scope: Scope,
        collection: impl Into<String>,
        config: AdjacencyCollectionConfig,
    ) -> Result<(), AdjacencyError> {
        let collection = collection.into();
        validate_id("tenant", &scope.tenant)?;
        validate_id("environment", &scope.environment)?;
        validate_id("collection", &collection)?;
        if config.max_edges == 0 {
            return Err(AdjacencyError::InvalidEvent("max_edges must be greater than zero".into()));
        }
        if let Some(ttl) = config.max_ttl_seconds {
            if ttl <= 0 {
                return Err(AdjacencyError::InvalidEvent(
                    "max_ttl_seconds must be positive".into(),
                ));
            }
        }
        let mut guard = self.writer.lock();
        guard.configs.insert((scope, collection), config);
        guard.revision = guard.revision.saturating_add(1);
        self.publish(&guard);
        Ok(())
    }

    /// Append one linear edge event, update the subject's rolling recency buffer,
    /// and publish a fresh immutable snapshot.
    pub fn append(&self, mut event: EdgeEvent) -> Result<AppendReceipt, AdjacencyError> {
        validate_event(&event)?;

        let mut guard = self.writer.lock();
        let col_key = (event.scope.clone(), event.collection.clone());
        let config = guard.configs.get(&col_key).cloned().ok_or_else(|| {
            AdjacencyError::UnknownCollection {
                tenant: event.scope.tenant.clone(),
                environment: event.scope.environment.clone(),
                collection: event.collection.clone(),
            }
        })?;

        // Enforce collection TTL ceiling without ever extending expires_at.
        if let Some(max_ttl) = config.max_ttl_seconds {
            let ceiling = event.observed_at.saturating_add(max_ttl);
            if event.expires_at > ceiling {
                event.expires_at = ceiling;
            }
        }

        let source_key = (event.scope.clone(), event.collection.clone(), event.source_id.clone());
        if let Some((last_seq, last_event)) = guard.sources.get(&source_key) {
            if event.seq == *last_seq {
                if *last_event == event {
                    return Ok(AppendReceipt {
                        revision: guard.revision,
                        deduplicated: true,
                        evicted: false,
                    });
                }
                return Err(AdjacencyError::ConflictingSequence {
                    source_id: event.source_id,
                    seq: event.seq,
                });
            }
            if event.seq < *last_seq {
                return Err(AdjacencyError::StaleSequence {
                    source_id: event.source_id,
                    seq: event.seq,
                    current: *last_seq,
                });
            }
        }

        let subject_key = (event.scope.clone(), event.collection.clone(), event.subject.clone());
        let adj = guard.subjects.entry(subject_key).or_default();
        let mut evicted = false;

        match event.kind {
            EdgeEventKind::Assert => {
                // Refresh in place if this (relation, object) is already present,
                // moving it to the most-recent tail of the buffer.
                if let Some(pos) = adj
                    .edges
                    .iter()
                    .position(|e| e.relation == event.relation && e.object == event.object)
                {
                    adj.edges.remove(pos);
                } else if adj.edges.len() >= config.max_edges {
                    adj.edges.remove(0);
                    adj.truncated = true;
                    evicted = true;
                }
                adj.edges.push(TemporalEdge {
                    relation: event.relation.clone(),
                    object: event.object.clone(),
                    observed_at: event.observed_at,
                    expires_at: event.expires_at,
                    source_id: event.source_id.clone(),
                });
            },
            EdgeEventKind::Revoke => {
                adj.edges
                    .retain(|e| !(e.relation == event.relation && e.object == event.object));
            },
        }

        guard.sources.insert(source_key, (event.seq, event.clone()));
        if guard.log.len() >= MAX_LOG_ENTRIES {
            guard.log.pop_front();
        }
        guard.log.push_back(event);
        guard.revision = guard.revision.saturating_add(1);
        let revision = guard.revision;
        self.publish(&guard);

        Ok(AppendReceipt { revision, deduplicated: false, evicted })
    }

    /// Lock-free immutable snapshot for policy evaluation or inspection.
    pub fn snapshot(&self) -> Arc<AdjacencySnapshot> {
        self.published.load_full()
    }

    fn publish(&self, guard: &WriterState) {
        self.published.store(Arc::new(AdjacencySnapshot {
            revision: guard.revision,
            configs: guard.configs.clone(),
            subjects: guard.subjects.clone(),
        }));
    }
}

fn validate_id(field: &str, value: &str) -> Result<(), AdjacencyError> {
    if value.is_empty() || value.len() > MAX_ID_BYTES {
        return Err(AdjacencyError::InvalidEvent(format!(
            "{field} must be non-empty and at most {MAX_ID_BYTES} bytes"
        )));
    }
    Ok(())
}

fn validate_event(event: &EdgeEvent) -> Result<(), AdjacencyError> {
    validate_id("tenant", &event.scope.tenant)?;
    validate_id("environment", &event.scope.environment)?;
    validate_id("collection", &event.collection)?;
    validate_id("source_id", &event.source_id)?;
    validate_id("subject", &event.subject)?;
    validate_id("relation", &event.relation)?;
    validate_id("object", &event.object)?;
    if event.kind == EdgeEventKind::Assert && event.expires_at <= event.observed_at {
        return Err(AdjacencyError::InvalidEvent(
            "expires_at must be greater than observed_at for assert events".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_scope() -> Scope {
        Scope::new("acme", "prod")
    }

    fn assert_event(
        seq: u64,
        subject: &str,
        relation: &str,
        object: &str,
        now: i64,
        ttl: i64,
    ) -> EdgeEvent {
        EdgeEvent {
            scope: test_scope(),
            collection: "l7_calls".into(),
            source_id: "edge-1".into(),
            seq,
            observed_at: now,
            expires_at: now + ttl,
            subject: subject.into(),
            relation: relation.into(),
            object: object.into(),
            kind: EdgeEventKind::Assert,
        }
    }

    #[test]
    fn rolling_recency_buffer_caps_at_100_and_marks_truncated() {
        let store = TemporalAdjacencyStore::new();
        store
            .register_collection(test_scope(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();

        for i in 1..=105u64 {
            let receipt = store
                .append(assert_event(
                    i,
                    "svc:gateway",
                    "calls",
                    &format!("svc:target-{i}"),
                    1000 + i as i64,
                    600,
                ))
                .unwrap();
            assert_eq!(receipt.evicted, i > 100);
        }

        let snap = store.snapshot();
        let adj = snap.subject_edges(&test_scope(), "l7_calls", "svc:gateway", 1105);
        assert_eq!(adj.edges.len(), DEFAULT_MAX_EDGES);
        assert!(adj.truncated);
        assert_eq!(adj.edges[0].object, "svc:target-6");
        assert_eq!(adj.edges[99].object, "svc:target-105");
        assert!(
            !snap
                .edge_exists(
                    &test_scope(),
                    "l7_calls",
                    "svc:gateway",
                    "calls",
                    "svc:target-1",
                    1105
                )
                .matched
        );
        assert!(
            snap.edge_exists(
                &test_scope(),
                "l7_calls",
                "svc:gateway",
                "calls",
                "svc:target-105",
                1105
            )
            .matched
        );
    }

    #[test]
    fn reobserving_existing_edge_refreshes_in_place_without_eviction() {
        let store = TemporalAdjacencyStore::new();
        store
            .register_collection(
                test_scope(),
                "l7_calls",
                AdjacencyCollectionConfig { max_edges: 2, max_ttl_seconds: None },
            )
            .unwrap();

        store.append(assert_event(1, "svc:a", "calls", "svc:b", 100, 50)).unwrap();
        store.append(assert_event(2, "svc:a", "calls", "svc:c", 110, 50)).unwrap();
        let receipt = store.append(assert_event(3, "svc:a", "calls", "svc:b", 120, 100)).unwrap();
        assert!(!receipt.evicted);

        let snap = store.snapshot();
        let adj = snap.subject_edges(&test_scope(), "l7_calls", "svc:a", 120);
        assert_eq!(adj.edges.len(), 2);
        assert!(!adj.truncated);
        assert_eq!(adj.edges[1].object, "svc:b");
        assert_eq!(adj.edges[1].expires_at, 220);
    }

    #[test]
    fn idempotent_retry_does_not_renew_expiry_and_rejects_conflicts() {
        let store = TemporalAdjacencyStore::new();
        store
            .register_collection(test_scope(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();

        let ev = assert_event(1, "svc:a", "calls", "svc:b", 100, 60);
        let first = store.append(ev.clone()).unwrap();
        assert!(!first.deduplicated);

        let retry = store.append(ev.clone()).unwrap();
        assert!(retry.deduplicated);
        assert_eq!(retry.revision, first.revision);

        let mut conflicting = ev;
        conflicting.object = "svc:evil".into();
        assert!(matches!(
            store.append(conflicting),
            Err(AdjacencyError::ConflictingSequence { seq: 1, .. })
        ));
    }

    #[test]
    fn reachable_respects_expiry_cycles_and_depth_budget() {
        let store = TemporalAdjacencyStore::new();
        store
            .register_collection(test_scope(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();

        // Cycle: a -> b -> c -> a, plus c -> d
        store.append(assert_event(1, "svc:a", "calls", "svc:b", 100, 50)).unwrap();
        store.append(assert_event(2, "svc:b", "calls", "svc:c", 100, 50)).unwrap();
        store.append(assert_event(3, "svc:c", "calls", "svc:a", 100, 50)).unwrap();
        store.append(assert_event(4, "svc:c", "calls", "svc:d", 100, 50)).unwrap();

        let snap = store.snapshot();
        let ok = snap.reachable(&test_scope(), "l7_calls", "svc:a", "calls", "svc:d", 3, 16, 120);
        assert!(ok.reachable);
        assert_eq!(ok.hops, Some(3));
        assert_eq!(ok.earliest_deadline, Some(150));

        // Depth budget of 2 cannot reach 3-hop target.
        let too_shallow =
            snap.reachable(&test_scope(), "l7_calls", "svc:a", "calls", "svc:d", 2, 16, 120);
        assert!(!too_shallow.reachable);

        // Missing target terminates cleanly despite cycle.
        let missing =
            snap.reachable(&test_scope(), "l7_calls", "svc:a", "calls", "svc:missing", 5, 16, 120);
        assert!(!missing.reachable);
        assert!(!missing.budget_exceeded);

        // After expiry at t=150, edges are no longer valid.
        let expired =
            snap.reachable(&test_scope(), "l7_calls", "svc:a", "calls", "svc:d", 5, 16, 150);
        assert!(!expired.reachable);
    }

    #[test]
    fn revoke_removes_edge_from_subject_buffer() {
        let store = TemporalAdjacencyStore::new();
        store
            .register_collection(test_scope(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();

        store
            .append(assert_event(1, "svc:a", "delegates_to", "agent:1", 100, 300))
            .unwrap();
        store
            .append(EdgeEvent {
                seq: 2,
                kind: EdgeEventKind::Revoke,
                ..assert_event(2, "svc:a", "delegates_to", "agent:1", 120, 0)
            })
            .unwrap();

        let snap = store.snapshot();
        assert!(
            !snap
                .edge_exists(&test_scope(), "l7_calls", "svc:a", "delegates_to", "agent:1", 130)
                .matched
        );
    }

    #[test]
    fn scope_isolation_prevents_cross_tenant_or_environment_edge_reads() {
        let store = TemporalAdjacencyStore::new();
        let prod = Scope::new("acme", "prod");
        let staging = Scope::new("acme", "staging");
        store
            .register_collection(prod.clone(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();
        store
            .register_collection(staging.clone(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();

        store
            .append(EdgeEvent {
                scope: prod.clone(),
                collection: "l7_calls".into(),
                source_id: "edge-1".into(),
                seq: 1,
                observed_at: 100,
                expires_at: 300,
                subject: "svc:api".into(),
                relation: "calls".into(),
                object: "svc:auth".into(),
                kind: EdgeEventKind::Assert,
            })
            .unwrap();

        let snap = store.snapshot();
        assert!(snap.edge_exists(&prod, "l7_calls", "svc:api", "calls", "svc:auth", 150).matched);
        assert!(
            !snap
                .edge_exists(&staging, "l7_calls", "svc:api", "calls", "svc:auth", 150)
                .matched
        );
    }

    #[test]
    fn concurrent_readers_and_writers_preserve_lock_free_snapshot_consistency() {
        let store = Arc::new(TemporalAdjacencyStore::new());
        store
            .register_collection(test_scope(), "l7_calls", AdjacencyCollectionConfig::default())
            .unwrap();

        let writer_iters: u64 = if cfg!(miri) { 10 } else { 250 };
        let reader_iters: usize = if cfg!(miri) { 20 } else { 500 };

        let mut handles = Vec::new();
        for w in 0..4u64 {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for seq in 1..=writer_iters {
                    s.append(EdgeEvent {
                        scope: test_scope(),
                        collection: "l7_calls".into(),
                        source_id: format!("writer-{w}"),
                        seq,
                        observed_at: 1000 + seq as i64,
                        expires_at: 2000 + seq as i64,
                        subject: format!("svc:w{w}"),
                        relation: "calls".into(),
                        object: format!("svc:target-{}", seq % 150),
                        kind: EdgeEventKind::Assert,
                    })
                    .unwrap();
                }
            }));
        }

        for _ in 0..8 {
            let s = Arc::clone(&store);
            handles.push(std::thread::spawn(move || {
                for _ in 0..reader_iters {
                    let snap = s.snapshot();
                    let adj = snap.subject_edges(&test_scope(), "l7_calls", "svc:w0", 1200);
                    assert!(adj.edges.len() <= DEFAULT_MAX_EDGES);
                    let _ = snap.reachable(
                        &test_scope(),
                        "l7_calls",
                        "svc:w0",
                        "calls",
                        "svc:target-10",
                        2,
                        64,
                        1200,
                    );
                }
            }));
        }

        for h in handles {
            h.join().unwrap();
        }
        assert!(store.snapshot().revision() >= 4 * writer_iters);
    }
}
