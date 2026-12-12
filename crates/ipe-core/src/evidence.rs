//! Read-only evidence snapshot abstraction for pluggable fact and graph stores.
//!
//! Implementing [`EvidenceSnapshot`] allows an embedding host (for example, a
//! lease shim holding live in-memory lease records) to expose its own immutable
//! state directly to [`crate::runtime_policy::CompiledPolicy`] and
//! [`crate::engine::PolicyEngine`] without copying or serializing facts into
//! [`crate::runtime_facts::FactStore`].

use crate::runtime_facts::{FactRecord, FactSnapshot, ResolveError, Schema, Scope};
use crate::temporal_adjacency::{AdjacencySnapshot, EdgeLookup, ReachabilityResult};

/// Immutable, synchronous, read-only view of scoped key-value facts and
/// temporal adjacency edges for one policy evaluation.
///
/// Implementations must not perform blocking network or control-plane I/O
/// during evaluation.
pub trait EvidenceSnapshot: Send + Sync {
    /// Monotonic revision of the key-value fact view.
    fn revision(&self) -> u64;

    /// Monotonic revision of the temporal adjacency view (`0` if absent).
    fn adjacency_revision(&self) -> u64 {
        0
    }

    /// Returns the registered schema for `collection`, or `None` if unknown.
    fn collection_schema(&self, collection: &str) -> Option<Schema>;

    /// Resolves one scoped key-value fact at clock `now`, enforcing expiry and
    /// optional freshness (`max_age_seconds`).
    fn get_fact(
        &self,
        collection: &str,
        key: &str,
        now: i64,
        max_age_seconds: Option<u64>,
    ) -> Result<FactRecord, ResolveError>;

    /// Returns `true` if `collection` is registered in the adjacency view.
    fn has_adjacency_collection(&self, _collection: &str) -> bool {
        false
    }

    /// Evaluates a 1-hop temporal edge check (`None` if adjacency is unavailable).
    fn edge_exists(
        &self,
        _collection: &str,
        _subject: &str,
        _relation: &str,
        _object: &str,
        _now: i64,
    ) -> Option<EdgeLookup> {
        None
    }

    /// Evaluates a bounded multi-hop reachability check (`None` if unavailable).
    #[allow(clippy::too_many_arguments)]
    fn reachable(
        &self,
        _collection: &str,
        _from: &str,
        _relation: &str,
        _to: &str,
        _max_depth: usize,
        _max_visited: usize,
        _now: i64,
    ) -> Option<ReachabilityResult> {
        None
    }
}

impl EvidenceSnapshot for FactSnapshot {
    fn revision(&self) -> u64 {
        FactSnapshot::revision(self)
    }

    fn collection_schema(&self, collection: &str) -> Option<Schema> {
        FactSnapshot::schema(self, collection).ok()
    }

    fn get_fact(
        &self,
        collection: &str,
        key: &str,
        now: i64,
        max_age_seconds: Option<u64>,
    ) -> Result<FactRecord, ResolveError> {
        FactSnapshot::get(self, collection, key, now, max_age_seconds)
    }
}

/// Combines a scoped [`FactSnapshot`] with an optional [`AdjacencySnapshot`]
/// into one [`EvidenceSnapshot`].
pub struct CompositeSnapshot<'a> {
    pub scope: &'a Scope,
    pub facts: &'a FactSnapshot,
    pub adjacency: Option<&'a AdjacencySnapshot>,
}

impl<'a> CompositeSnapshot<'a> {
    pub fn new(
        scope: &'a Scope,
        facts: &'a FactSnapshot,
        adjacency: Option<&'a AdjacencySnapshot>,
    ) -> Self {
        Self { scope, facts, adjacency }
    }
}

impl EvidenceSnapshot for CompositeSnapshot<'_> {
    fn revision(&self) -> u64 {
        self.facts.revision()
    }

    fn adjacency_revision(&self) -> u64 {
        self.adjacency.map_or(0, AdjacencySnapshot::revision)
    }

    fn collection_schema(&self, collection: &str) -> Option<Schema> {
        self.facts.schema(collection).ok()
    }

    fn get_fact(
        &self,
        collection: &str,
        key: &str,
        now: i64,
        max_age_seconds: Option<u64>,
    ) -> Result<FactRecord, ResolveError> {
        self.facts.get(collection, key, now, max_age_seconds)
    }

    fn has_adjacency_collection(&self, collection: &str) -> bool {
        self.adjacency.is_some_and(|adj| adj.has_collection(self.scope, collection))
    }

    fn edge_exists(
        &self,
        collection: &str,
        subject: &str,
        relation: &str,
        object: &str,
        now: i64,
    ) -> Option<EdgeLookup> {
        let adj = self.adjacency?;
        if !adj.has_collection(self.scope, collection) {
            return None;
        }
        Some(adj.edge_exists(self.scope, collection, subject, relation, object, now))
    }

    fn reachable(
        &self,
        collection: &str,
        from: &str,
        relation: &str,
        to: &str,
        max_depth: usize,
        max_visited: usize,
        now: i64,
    ) -> Option<ReachabilityResult> {
        let adj = self.adjacency?;
        if !adj.has_collection(self.scope, collection) {
            return None;
        }
        Some(adj.reachable(self.scope, collection, from, relation, to, max_depth, max_visited, now))
    }
}
