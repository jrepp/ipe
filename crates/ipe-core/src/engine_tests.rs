use super::*;
use crate::runtime_facts::{FieldSchema, IngestionMode};
use crate::temporal_adjacency::EdgeEventKind;
use serde_json::json;

fn lease_input_schema() -> Schema {
    Schema::Record {
        fields: BTreeMap::from([
            ("caller".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("target_role".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("action".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("ttl_seconds".into(), FieldSchema { schema: Schema::Int, optional: false }),
        ]),
    }
}

fn lease_grants_config() -> CollectionConfig {
    CollectionConfig {
        schema: Schema::Record {
            fields: BTreeMap::from([
                ("approved".into(), FieldSchema { schema: Schema::Bool, optional: false }),
                ("max_ttl_seconds".into(), FieldSchema { schema: Schema::Int, optional: false }),
            ]),
        },
        mode: IngestionMode::Push,
        max_ttl_seconds: 3600,
        max_observation_age_seconds: 600,
        source_id: "magellan-approvals".into(),
    }
}

const LEASE_POLICY: &str = r#"
language 2
policy magellan_lease_gate: "Gate short-lived principal or role acquisition from Magellan"
triggers when input.action == "acquire_role"
facts
  grant = data.role_grants[input.caller] fresh within 300s
requires
  grant.value.approved == true and input.ttl_seconds <= grant.value.max_ttl_seconds
"#;

#[test]
fn latchkey_magellan_lease_gate_allows_valid_grant_and_returns_evidence_deadline() {
    let scope = Scope::new("acme", "prod");
    let engine = PolicyEngine::new(lease_input_schema());
    engine
        .register_collection(scope.clone(), "role_grants", lease_grants_config())
        .unwrap();
    assert_eq!(engine.load_policy(scope.clone(), LEASE_POLICY).unwrap(), "magellan_lease_gate");

    engine
        .commit_facts(
            &scope,
            "role_grants",
            "magellan-approvals",
            vec![FactMutation {
                key: "svc:latchkey-worker".into(),
                value: Some(json!({"approved": true, "max_ttl_seconds": 600})),
                source_revision: 1,
                expected_revision: None,
                observed_at: 1_000,
                ttl_seconds: Some(300),
            }],
            1_000,
        )
        .unwrap();

    let input = json!({
        "caller": "svc:latchkey-worker",
        "target_role": "role:magellan-reader",
        "action": "acquire_role",
        "ttl_seconds": 120
    });
    let decision = engine.evaluate(&scope, &input, 1_050).unwrap();
    assert!(decision.is_allowed());
    assert_eq!(decision.evaluation_status, EvaluationStatus::Allow);
    assert_eq!(decision.evidence_deadline, Some(1_300));
    assert_eq!(decision.policies.len(), 1);
    assert_eq!(decision.policies[0].status, ExecutionStatus::Allow);

    // Requesting a TTL beyond the grant's max_ttl_seconds is denied.
    let over_ttl = json!({
        "caller": "svc:latchkey-worker",
        "target_role": "role:magellan-reader",
        "action": "acquire_role",
        "ttl_seconds": 900
    });
    let denied = engine.evaluate(&scope, &over_ttl, 1_050).unwrap();
    assert!(!denied.is_allowed());
    assert_eq!(denied.evaluation_status, EvaluationStatus::Deny);

    // Once the fact expires, evaluation fails closed as indeterminate/deny.
    let expired = engine.evaluate(&scope, &input, 1_300).unwrap();
    assert!(!expired.is_allowed());
    assert_eq!(expired.evaluation_status, EvaluationStatus::Indeterminate);

    // Completion clock past evidence deadline prevents an allow.
    let late = engine
        .evaluate_with_budget(&scope, &input, 1_299, 1_300, EvalBudget::default())
        .unwrap();
    assert!(!late.is_allowed());
    assert_eq!(late.evaluation_status, EvaluationStatus::Indeterminate);
}

#[test]
fn scope_isolation_and_default_deny_when_no_policy_matches() {
    let prod = Scope::new("acme", "prod");
    let staging = Scope::new("acme", "staging");
    let engine = PolicyEngine::new(lease_input_schema());
    engine
        .register_collection(prod.clone(), "role_grants", lease_grants_config())
        .unwrap();
    engine.load_policy(prod.clone(), LEASE_POLICY).unwrap();

    let input = json!({
        "caller": "svc:latchkey-worker",
        "target_role": "role:magellan-reader",
        "action": "acquire_role",
        "ttl_seconds": 60
    });
    // Different scope has no policies -> fail-closed Deny.
    let decision = engine.evaluate(&staging, &input, 1_000).unwrap();
    assert!(!decision.is_allowed());
    assert_eq!(decision.decision, Decision::Deny);
}

#[test]
fn temporal_adjacency_edges_and_atomic_policy_hot_reload() {
    let scope = Scope::new("acme", "prod");
    let engine = PolicyEngine::new(lease_input_schema());
    engine
        .register_adjacency_collection(
            scope.clone(),
            "delegations",
            AdjacencyCollectionConfig::default(),
        )
        .unwrap();

    let graph_policy = r#"
language 2
policy delegation_chain: "Require active delegation edge to target role"
triggers when input.action == "acquire_role"
requires reachable("delegations", input.caller, "can_assume", input.target_role, 2)
"#;
    engine.load_policy(scope.clone(), graph_policy).unwrap();

    let input = json!({
        "caller": "svc:latchkey",
        "target_role": "role:db-ro",
        "action": "acquire_role",
        "ttl_seconds": 60
    });
    // No edge yet -> denied.
    assert!(!engine.evaluate(&scope, &input, 500).unwrap().is_allowed());

    // Append delegation edge.
    engine
        .append_edge(EdgeEvent {
            scope: scope.clone(),
            collection: "delegations".into(),
            source_id: "latchkey-observer".into(),
            seq: 1,
            observed_at: 500,
            expires_at: 620,
            subject: "svc:latchkey".into(),
            relation: "can_assume".into(),
            object: "role:db-ro".into(),
            kind: EdgeEventKind::Assert,
        })
        .unwrap();

    let allowed = engine.evaluate(&scope, &input, 510).unwrap();
    assert!(allowed.is_allowed());
    assert_eq!(allowed.evidence_deadline, Some(620));

    // Atomic reload with a broken policy preserves active policies.
    let bad = engine.replace_policies(scope.clone(), &["not valid policy syntax"]);
    assert!(bad.is_err());
    assert!(engine.evaluate(&scope, &input, 510).unwrap().is_allowed());

    // Atomic reload with a stricter policy takes effect immediately.
    let stricter = r#"
language 2
policy delegation_chain: "Deny all"
triggers when input.action == "acquire_role"
requires false
"#;
    engine.replace_policies(scope.clone(), &[stricter]).unwrap();
    assert!(!engine.evaluate(&scope, &input, 510).unwrap().is_allowed());
}

#[test]
fn action_permit_binds_scope_input_and_deadline_for_lease_gates() {
    let scope = Scope::new("acme", "prod");
    let other_scope = Scope::new("acme", "staging");
    let engine = PolicyEngine::new(lease_input_schema());
    engine
        .register_collection(scope.clone(), "role_grants", lease_grants_config())
        .unwrap();
    engine.load_policy(scope.clone(), LEASE_POLICY).unwrap();
    engine
        .commit_facts(
            &scope,
            "role_grants",
            "magellan-approvals",
            vec![FactMutation {
                key: "svc:latchkey".into(),
                value: Some(json!({"approved": true, "max_ttl_seconds": 300})),
                source_revision: 1,
                expected_revision: None,
                observed_at: 2_000,
                ttl_seconds: Some(120),
            }],
            2_000,
        )
        .unwrap();

    let input = json!({
        "caller": "svc:latchkey",
        "target_role": "role:magellan-reader",
        "action": "acquire_role",
        "ttl_seconds": 60
    });
    let decision = engine.evaluate(&scope, &input, 2_020).unwrap();
    let permit = decision.issue_permit(&scope, &input).unwrap();

    assert_eq!(permit.valid_until, Some(2_120));
    assert_eq!(permit.remaining_ttl(2_050), Some(70));
    assert_eq!(permit.remaining_ttl(2_200), Some(0));
    assert!(permit.verify_for(&scope, &input, 2_050).is_ok());

    // Non-transferable across scopes, modified inputs, or past expiry.
    assert_eq!(permit.verify_for(&other_scope, &input, 2_050), Err(PermitError::ScopeMismatch));
    let tampered = json!({
        "caller": "svc:latchkey",
        "target_role": "role:magellan-admin",
        "action": "acquire_role",
        "ttl_seconds": 60
    });
    assert_eq!(permit.verify_for(&scope, &tampered, 2_050), Err(PermitError::InputMismatch));
    assert_eq!(permit.verify_for(&scope, &input, 2_120), Err(PermitError::Expired));

    // Cannot issue a permit from a denied decision.
    let denied = engine
        .evaluate(
            &scope,
            &json!({
                "caller": "svc:latchkey",
                "target_role": "role:magellan-reader",
                "action": "acquire_role",
                "ttl_seconds": 999
            }),
            2_020,
        )
        .unwrap();
    assert_eq!(denied.issue_permit(&scope, &input), Err(PermitError::NotAllowed));
}

#[test]
fn custom_evidence_snapshot_evaluates_host_state_without_fact_store_copy() {
    use crate::evidence::EvidenceSnapshot;
    use crate::runtime_facts::ResolveError;

    struct HostLeaseTable {
        schema: Schema,
    }
    impl EvidenceSnapshot for HostLeaseTable {
        fn revision(&self) -> u64 {
            42
        }
        fn collection_schema(&self, collection: &str) -> Option<Schema> {
            (collection == "role_grants").then(|| self.schema.clone())
        }
        fn get_fact(
            &self,
            collection: &str,
            key: &str,
            now: i64,
            _max_age_seconds: Option<u64>,
        ) -> Result<FactRecord, ResolveError> {
            if collection == "role_grants" && key == "svc:latchkey" {
                let expires_at = 5_000;
                if now >= expires_at {
                    return Err(ResolveError::Expired);
                }
                Ok(FactRecord {
                    value: json!({"approved": true, "max_ttl_seconds": 180}),
                    observed_at: 4_900,
                    expires_at,
                    source_revision: 7,
                    revision: 42,
                })
            } else {
                Err(ResolveError::Missing)
            }
        }
    }

    let scope = Scope::new("acme", "prod");
    let engine = PolicyEngine::new(lease_input_schema());
    let grant_cfg = lease_grants_config();
    let host_table = HostLeaseTable { schema: grant_cfg.schema.clone() };
    engine.register_collection(scope.clone(), "role_grants", grant_cfg).unwrap();
    engine.load_policy(scope.clone(), LEASE_POLICY).unwrap();

    // Notice FactStore is empty, yet evaluate_with_evidence resolves directly from HostLeaseTable.
    let input = json!({
        "caller": "svc:latchkey",
        "target_role": "role:magellan-reader",
        "action": "acquire_role",
        "ttl_seconds": 90
    });
    let decision = engine
        .evaluate_with_evidence(&scope, &input, &host_table, 4_950, 4_950, EvalBudget::default())
        .unwrap();
    assert!(decision.is_allowed());
    assert_eq!(decision.snapshot_revision, 42);
    assert_eq!(decision.evidence_deadline, Some(5_000));
}

#[test]
fn policy_bundle_exports_verifies_rejects_tampering_and_loads_zero_parse() {
    use crate::clock::FixedClock;

    let scope = Scope::new("acme", "prod");
    let compiler = PolicyEngine::new(lease_input_schema());
    compiler
        .register_collection(scope.clone(), "role_grants", lease_grants_config())
        .unwrap();
    compiler.load_policy(scope.clone(), LEASE_POLICY).unwrap();

    let mut bundle = compiler.export_bundle(&scope).unwrap();
    assert!(bundle.verify().is_ok());

    // Tampered bundle is rejected before activation.
    let orig_digest = bundle.bundle_digest.clone();
    bundle.bundle_digest = "0".repeat(64);
    assert_eq!(bundle.verify(), Err(BundleError::DigestMismatch));
    bundle.bundle_digest = orig_digest;

    // Load verified bundle into a fresh worker with a FixedClock (zero parsing).
    let worker = PolicyEngine::with_clock(lease_input_schema(), Arc::new(FixedClock(1_050)));
    worker
        .register_collection(scope.clone(), "role_grants", lease_grants_config())
        .unwrap();
    let loaded = worker.load_bundle(bundle).unwrap();
    assert_eq!(loaded, vec!["magellan_lease_gate"]);

    worker
        .commit_facts(
            &scope,
            "role_grants",
            "magellan-approvals",
            vec![FactMutation {
                key: "svc:latchkey".into(),
                value: Some(json!({"approved": true, "max_ttl_seconds": 300})),
                source_revision: 1,
                expected_revision: None,
                observed_at: 1_000,
                ttl_seconds: Some(200),
            }],
            1_000,
        )
        .unwrap();

    let decision = worker
        .evaluate_now(
            &scope,
            &json!({
                "caller": "svc:latchkey",
                "target_role": "role:magellan-reader",
                "action": "acquire_role",
                "ttl_seconds": 60
            }),
        )
        .unwrap();
    assert!(decision.is_allowed());
    assert_eq!(decision.evaluated_at, 1_050);
    assert_eq!(decision.evidence_deadline, Some(1_200));
}
