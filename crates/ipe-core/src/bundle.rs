//! Portable, digest-verified compiled policy bundles.
//!
//! A [`PolicyBundle`] packages a scope's pinned `input_schema`, referenced
//! `collection_schemas`, and pre-compiled [`CompiledPolicy`] artifacts with a
//! SHA-256 content digest. Control planes can compile once and ship a bundle to
//! embedded data-plane processes (`latchkey`, `magellan`, IPC workers) for
//! zero-parse atomic activation.

use crate::runtime_facts::{Schema, Scope};
use crate::runtime_policy::{CompiledPolicy, LANGUAGE_VERSION};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use thiserror::Error;

/// Maximum number of standalone compiled policies allowed per scope.
pub const MAX_POLICIES_PER_SCOPE: usize = 100;

/// Current wire format version for [`PolicyBundle`].
pub const BUNDLE_FORMAT_VERSION: u32 = 1;

/// Failure returned when building or verifying a [`PolicyBundle`].
#[derive(Clone, Debug, Eq, PartialEq, Error)]
pub enum BundleError {
    #[error("unsupported policy bundle format version {0}")]
    UnsupportedFormat(u32),
    #[error("policy bundle digest verification failed")]
    DigestMismatch,
    #[error("policy bundle exceeds maximum of {max} policies")]
    PolicyLimitExceeded { max: usize },
    #[error("duplicate policy name in bundle: {0}")]
    DuplicatePolicy(String),
    #[error("policy {policy} has mismatched schema pin: {detail}")]
    SchemaMismatch { policy: String, detail: String },
    #[error("policy {policy} uses unsupported language version {version}")]
    UnsupportedLanguage { policy: String, version: u32 },
    #[error("bundle serialization error: {0}")]
    Serialization(String),
}

/// Digest-verified compiled policy artifact for one scope.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyBundle {
    pub format_version: u32,
    pub scope: Scope,
    pub input_schema: Schema,
    pub collection_schemas: BTreeMap<String, Schema>,
    pub policies: Vec<CompiledPolicy>,
    pub bundle_digest: String,
}

#[derive(Serialize)]
struct DigestPayload<'a> {
    format_version: u32,
    scope: &'a Scope,
    input_schema: &'a Schema,
    collection_schemas: &'a BTreeMap<String, Schema>,
    policies: &'a [CompiledPolicy],
}

impl PolicyBundle {
    /// Constructs and seals a [`PolicyBundle`] from pre-compiled policies.
    pub fn build(
        scope: Scope,
        input_schema: Schema,
        collection_schemas: BTreeMap<String, Schema>,
        policies: Vec<CompiledPolicy>,
    ) -> Result<Self, BundleError> {
        validate_contents(&input_schema, &collection_schemas, &policies)?;
        let digest = compute_digest(
            BUNDLE_FORMAT_VERSION,
            &scope,
            &input_schema,
            &collection_schemas,
            &policies,
        )?;
        Ok(Self {
            format_version: BUNDLE_FORMAT_VERSION,
            scope,
            input_schema,
            collection_schemas,
            policies,
            bundle_digest: digest,
        })
    }

    /// Verifies format version, SHA-256 content digest, language versions, and
    /// schema pins before activating the bundle in an embedded engine.
    pub fn verify(&self) -> Result<(), BundleError> {
        if self.format_version != BUNDLE_FORMAT_VERSION {
            return Err(BundleError::UnsupportedFormat(self.format_version));
        }
        validate_contents(&self.input_schema, &self.collection_schemas, &self.policies)?;
        let expected = compute_digest(
            self.format_version,
            &self.scope,
            &self.input_schema,
            &self.collection_schemas,
            &self.policies,
        )?;
        if self.bundle_digest != expected {
            return Err(BundleError::DigestMismatch);
        }
        Ok(())
    }
}

fn validate_contents(
    input_schema: &Schema,
    collection_schemas: &BTreeMap<String, Schema>,
    policies: &[CompiledPolicy],
) -> Result<(), BundleError> {
    if policies.len() > MAX_POLICIES_PER_SCOPE {
        return Err(BundleError::PolicyLimitExceeded { max: MAX_POLICIES_PER_SCOPE });
    }
    let mut seen = HashSet::with_capacity(policies.len());
    for policy in policies {
        if policy.language_version != LANGUAGE_VERSION {
            return Err(BundleError::UnsupportedLanguage {
                policy: policy.name.clone(),
                version: policy.language_version,
            });
        }
        if !seen.insert(policy.name.as_str()) {
            return Err(BundleError::DuplicatePolicy(policy.name.clone()));
        }
        if &policy.input_schema != input_schema {
            return Err(BundleError::SchemaMismatch {
                policy: policy.name.clone(),
                detail: "input schema does not match bundle input schema".into(),
            });
        }
        for (col, schema) in &policy.collection_schemas {
            if collection_schemas.get(col) != Some(schema) {
                return Err(BundleError::SchemaMismatch {
                    policy: policy.name.clone(),
                    detail: format!("collection {col:?} schema does not match bundle"),
                });
            }
        }
    }
    Ok(())
}

fn compute_digest(
    format_version: u32,
    scope: &Scope,
    input_schema: &Schema,
    collection_schemas: &BTreeMap<String, Schema>,
    policies: &[CompiledPolicy],
) -> Result<String, BundleError> {
    let payload = DigestPayload {
        format_version,
        scope,
        input_schema,
        collection_schemas,
        policies,
    };
    let bytes =
        serde_json::to_vec(&payload).map_err(|e| BundleError::Serialization(e.to_string()))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}
