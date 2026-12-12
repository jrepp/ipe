//! Non-transferable, time-bounded action permits issued from allow decisions.
//!
//! An [`ActionPermit`] binds an allow decision to the exact `(scope, input)`
//! evaluated, the snapshot revisions consumed, and the earliest exclusive
//! `valid_until` deadline. A lease shim (such as `latchkey`) can verify the
//! permit at the action gate and cap short-lived credential TTLs using
//! [`ActionPermit::remaining_ttl`].

use crate::runtime_facts::Scope;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use thiserror::Error;

/// Failure returned when issuing or verifying an [`ActionPermit`].
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum PermitError {
    #[error("cannot issue permit from a non-allow decision")]
    NotAllowed,
    #[error("permit evidence deadline has already expired")]
    Expired,
    #[error("permit scope does not match the gated action")]
    ScopeMismatch,
    #[error("permit input digest does not match the gated action")]
    InputMismatch,
}

/// Non-transferable decision receipt bound to one `(scope, input)` and validity
/// ceiling.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ActionPermit {
    pub scope: Scope,
    /// SHA-256 hex digest of the canonicalized evaluated JSON input.
    pub input_digest: String,
    pub snapshot_revision: u64,
    pub adjacency_revision: u64,
    pub issued_at: i64,
    /// Exclusive Unix timestamp ceiling (`None` when no expiring facts were used).
    pub valid_until: Option<i64>,
    pub matched_policies: Vec<String>,
}

impl ActionPermit {
    /// Constructs a permit bound to `(scope, input)` after an allow decision
    /// has already been verified.
    pub(crate) fn new(
        scope: Scope,
        input: &Value,
        snapshot_revision: u64,
        adjacency_revision: u64,
        issued_at: i64,
        valid_until: Option<i64>,
        matched_policies: Vec<String>,
    ) -> Self {
        Self {
            scope,
            input_digest: canonical_json_digest(input),
            snapshot_revision,
            adjacency_revision,
            issued_at,
            valid_until,
            matched_policies,
        }
    }

    /// Verifies that this permit applies to `(scope, input)` and has not
    /// expired at `now` (Unix seconds).
    pub fn verify_for(&self, scope: &Scope, input: &Value, now: i64) -> Result<(), PermitError> {
        if &self.scope != scope {
            return Err(PermitError::ScopeMismatch);
        }
        if self.valid_until.is_some_and(|end| now >= end) {
            return Err(PermitError::Expired);
        }
        if self.input_digest != canonical_json_digest(input) {
            return Err(PermitError::InputMismatch);
        }
        Ok(())
    }

    /// Returns the remaining validity in seconds at `now`, or `None` if no
    /// expiring evidence constrained this permit. Returns `Some(0)` once expired.
    pub fn remaining_ttl(&self, now: i64) -> Option<i64> {
        self.valid_until.map(|end| end.saturating_sub(now).max(0))
    }
}

/// Computes a deterministic SHA-256 hex digest of any JSON [`Value`] by sorting
/// object keys recursively.
pub fn canonical_json_digest(value: &Value) -> String {
    let mut hasher = Sha256::new();
    hash_canonical(value, &mut hasher);
    format!("{:x}", hasher.finalize())
}

fn hash_canonical(value: &Value, hasher: &mut Sha256) {
    match value {
        Value::Null => hasher.update(b"null"),
        Value::Bool(b) => hasher.update(if *b { b"true".as_slice() } else { b"false".as_slice() }),
        Value::Number(n) => hasher.update(n.to_string().as_bytes()),
        Value::String(s) => {
            hasher.update(b"\"");
            hasher.update((s.len() as u64).to_le_bytes());
            hasher.update(s.as_bytes());
            hasher.update(b"\"");
        },
        Value::Array(items) => {
            hasher.update(b"[");
            for item in items {
                hash_canonical(item, hasher);
                hasher.update(b",");
            }
            hasher.update(b"]");
        },
        Value::Object(map) => {
            hasher.update(b"{");
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            for key in keys {
                hasher.update((key.len() as u64).to_le_bytes());
                hasher.update(key.as_bytes());
                hasher.update(b":");
                if let Some(val) = map.get(key) {
                    hash_canonical(val, hasher);
                }
                hasher.update(b",");
            }
            hasher.update(b"}");
        },
    }
}
