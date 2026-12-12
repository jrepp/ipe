//! Example: embedding `ipe_core::engine::PolicyEngine` in-process (pure Rust,
//! no RocksDB dependency) as a policy gate in front of a short-lived principal
//! or role broker (for example, `latchkey` gating leases from `magellan`).
//!
//! Run with:
//! `cargo run -p ipe-core --example embed_lease_gate`

use ipe_core::engine::PolicyEngine;
use ipe_core::runtime_facts::{
    CollectionConfig, FactMutation, FieldSchema, IngestionMode, Schema, Scope,
};
use serde_json::json;
use std::collections::BTreeMap;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let scope = Scope::new("acme", "prod");

    let input_schema = Schema::Record {
        fields: BTreeMap::from([
            ("caller".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("target_role".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("action".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("ttl_seconds".into(), FieldSchema { schema: Schema::Int, optional: false }),
        ]),
    };

    let engine = PolicyEngine::new(input_schema);

    engine.register_collection(
        scope.clone(),
        "role_grants",
        CollectionConfig {
            schema: Schema::Record {
                fields: BTreeMap::from([
                    ("approved".into(), FieldSchema { schema: Schema::Bool, optional: false }),
                    (
                        "max_ttl_seconds".into(),
                        FieldSchema { schema: Schema::Int, optional: false },
                    ),
                ]),
            },
            mode: IngestionMode::Push,
            max_ttl_seconds: 3600,
            max_observation_age_seconds: 600,
            source_id: "magellan-approvals".into(),
        },
    )?;

    engine.load_policy(
        scope.clone(),
        r#"
language 2
policy magellan_lease_gate: "Gate short-lived principal or role acquisition"
triggers when input.action == "acquire_role"
facts
  grant = data.role_grants[input.caller] fresh within 300s
requires
  grant.value.approved == true and input.ttl_seconds <= grant.value.max_ttl_seconds
"#,
    )?;

    let now = 1_700_000_000;
    engine.commit_facts(
        &scope,
        "role_grants",
        "magellan-approvals",
        vec![FactMutation {
            key: "svc:latchkey".into(),
            value: Some(json!({ "approved": true, "max_ttl_seconds": 300 })),
            source_revision: 1,
            expected_revision: None,
            observed_at: now,
            ttl_seconds: Some(120),
        }],
        now,
    )?;

    let request = json!({
        "caller": "svc:latchkey",
        "target_role": "role:magellan-reader",
        "action": "acquire_role",
        "ttl_seconds": 60
    });
    let allowed = engine.evaluate(&scope, &request, now + 10)?;
    let permit = allowed.issue_permit(&scope, &request)?;
    permit.verify_for(&scope, &request, now + 15)?;
    println!(
        "valid request: allowed={} status={:?} evidence_deadline={:?} remaining_ttl={:?}",
        allowed.is_allowed(),
        allowed.evaluation_status,
        allowed.evidence_deadline,
        permit.remaining_ttl(now + 15)
    );

    let denied = engine.evaluate(
        &scope,
        &json!({
            "caller": "svc:latchkey",
            "target_role": "role:magellan-reader",
            "action": "acquire_role",
            "ttl_seconds": 900
        }),
        now + 10,
    )?;
    println!(
        "over-ttl request: allowed={} status={:?}",
        denied.is_allowed(),
        denied.evaluation_status
    );

    Ok(())
}
