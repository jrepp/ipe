use super::*;
use crate::client::{
    ClientError, ControlPlaneClient, DryRunTarget, ExternalPolicyProvenance, IntegrationPackage,
    IntegrationPatch, NodeAckRequest, PolicyDocument, PolicyDocumentBuilder, PolicyMode,
    PolicyTargeting, ProposalRequest, ProposalStatus, PublishTarget, ReplicationStatus,
};
use std::sync::atomic::AtomicUsize;

const SIMPLE_PROGRAM: &str = r#"
function step(context,responses,state) {
  return ipe.complete({ok:true});
}
"#;

async fn spawn_control_plane(dir: &Path) -> (ControlPlaneClient, tokio::task::JoinHandle<()>) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let token = "control-plane-test-token-0123456789abcdef";
    let token_env = format!(
        "IPE_CP_TEST_TOKEN_{}_{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    );
    std::env::set_var(&token_env, token);
    let config: Config = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "api_token_env": token_env,
        "state_dir": dir.join("state"),
        "connections": [{"id": "fixture", "origin": "http://127.0.0.1:9/"}],
        "operations": [{"name": "sample", "connection": "fixture", "path": "/sample", "parameters": {}, "decoder": "json", "fields": ["status"]}]
    }))
    .unwrap();
    let host = Host::new(config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, host.router()).await.unwrap();
    });
    let sdk = ControlPlaneClient::new(format!("http://{addr}"), token).unwrap();
    (sdk, task)
}

fn sample_policy_doc(id: &str, title: &str) -> PolicyDocument {
    PolicyDocumentBuilder::new(id, title)
        .external_provenance(ExternalPolicyProvenance {
            system: "github".into(),
            locator: "org/repo#main".into(),
            source_revision: "abc123".into(),
            source_digest: "sha256:deadbeef".into(),
            observed_at: 1000,
            valid_until: 2000,
        })
        .modeled_section(
            "sec_l7",
            "Require L7 edge",
            "language 2\npolicy L7: \"l7\"\ntriggers when true\nrequires true\n",
            Some("/rules/0"),
        )
        .unsupported_section(
            "sec_manual",
            "Manual audit review",
            "Human signoff cannot be evaluated automatically",
            Some("/rules/1"),
        )
        .build()
}

#[tokio::test]
async fn integration_full_crud_patch_and_delete() {
    let dir = tempfile::tempdir().unwrap();
    let (sdk, server) = spawn_control_plane(dir.path()).await;

    sdk.upsert_integration(
        "edge_sensor",
        &IntegrationPackage {
            source: SIMPLE_PROGRAM.into(),
            operations: vec!["sample".into()],
            input: json!({"env": "staging"}),
            interval_seconds: 60,
            enabled: false,
            fact_ttl_seconds: 120,
            output_kinds: vec!["fact".into()],
        },
    )
    .await
    .unwrap();

    sdk.patch_integration(
        "edge_sensor",
        &IntegrationPatch::new().interval_seconds(30).enabled(true),
    )
    .await
    .unwrap();

    let installed = sdk.get_integration("edge_sensor").await.unwrap();
    assert_eq!(installed["package"]["interval_seconds"], 30);
    assert_eq!(installed["package"]["enabled"], true);
    assert_eq!(installed["package"]["fact_ttl_seconds"], 120);

    sdk.delete_integration("edge_sensor").await.unwrap();

    let missing = sdk.get_integration("edge_sensor").await.unwrap_err();
    assert!(matches!(
        missing,
        ClientError::Api {
            status: reqwest::StatusCode::NOT_FOUND,
            ..
        }
    ));

    server.abort();
}

#[tokio::test]
async fn policy_authoring_proposal_dry_run_approval_and_publish_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let (sdk, cp_server) = spawn_control_plane(dir.path()).await;

    let publish_hits = Arc::new(AtomicUsize::new(0));
    let test_hits = Arc::new(AtomicUsize::new(0));
    let p_hits = publish_hits.clone();
    let t_hits = test_hits.clone();
    let dp_app = Router::new()
        .route(
            "/v1/scopes/acme/prod/policies/test",
            post(move |Json(body): Json<Value>| {
                let t_hits = t_hits.clone();
                async move {
                    t_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"outcome": "allow", "policy_id": body["document"]["id"]}))
                }
            }),
        )
        .route(
            "/v1/scopes/acme/prod/policies/l7_guard/revisions",
            post(move |Json(body): Json<Value>| {
                let p_hits = p_hits.clone();
                async move {
                    p_hits.fetch_add(1, Ordering::SeqCst);
                    Json(json!({"revision": 7, "policy_id": body["document"]["id"]}))
                }
            }),
        );
    let dp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dp_addr = dp_listener.local_addr().unwrap();
    let dp_url = format!("http://{dp_addr}");
    let dp_server = tokio::spawn(async move {
        axum::serve(dp_listener, dp_app).await.unwrap();
    });

    // 1. Author initial policy draft through typed SDK
    let authored = sdk.upsert_policy(&sample_policy_doc("l7_guard", "L7 Guard v1")).await.unwrap();
    assert_eq!(authored.revision, 1);

    // 2. Stale base_revision proposal is rejected with 409 Conflict
    let stale_err = sdk
        .propose_change(&ProposalRequest {
            policy_id: "l7_guard".into(),
            base_revision: 99,
            author: "alice".into(),
            rationale: "stale test".into(),
            candidate: sample_policy_doc("l7_guard", "L7 Guard v2"),
            submit: true,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        stale_err,
        ClientError::Api {
            status: reqwest::StatusCode::CONFLICT,
            ..
        }
    ));

    // 3. Create valid proposal with base_revision = 1
    let proposal = sdk
        .propose_change(&ProposalRequest {
            policy_id: "l7_guard".into(),
            base_revision: 1,
            author: "alice".into(),
            rationale: "Tighten L7 rules".into(),
            candidate: sample_policy_doc("l7_guard", "L7 Guard v2"),
            submit: true,
        })
        .await
        .unwrap();
    assert_eq!(proposal.diff_summary["title_changed"], true);
    assert_eq!(proposal.diff_summary["unsupported_sections"], json!(["sec_manual"]));

    // 4. Dry-run against data plane (must not publish)
    let after_dry = sdk
        .dry_run_proposal(
            &proposal.id,
            Some(&DryRunTarget {
                data_plane_url: dp_url.clone(),
                tenant: "acme".into(),
                environment: "prod".into(),
                input: json!({"caller": "svc:api"}),
            }),
        )
        .await
        .unwrap();
    assert!(after_dry.dry_run.unwrap().ok);
    assert_eq!(test_hits.load(Ordering::SeqCst), 1);
    assert_eq!(publish_hits.load(Ordering::SeqCst), 0);

    // 5. Unapproved proposal cannot publish
    let blocked = sdk
        .publish_proposal(
            &proposal.id,
            &PublishTarget {
                data_plane_url: dp_url.clone(),
                tenant: "acme".into(),
                environment: "prod".into(),
                expected_revision: None,
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(
        blocked,
        ClientError::Api {
            status: reqwest::StatusCode::CONFLICT,
            ..
        }
    ));
    assert_eq!(publish_hits.load(Ordering::SeqCst), 0);

    // 6. Approve and publish to data plane
    sdk.approve_proposal(&proposal.id, "bob", "LGTM").await.unwrap();
    let published = sdk
        .publish_proposal(
            &proposal.id,
            &PublishTarget {
                data_plane_url: dp_url,
                tenant: "acme".into(),
                environment: "prod".into(),
                expected_revision: Some(6),
            },
        )
        .await
        .unwrap();
    assert_eq!(published.status, ProposalStatus::Published);
    assert_eq!(published.publish_receipt.unwrap().data_plane_revision, Some(7));
    assert_eq!(publish_hits.load(Ordering::SeqCst), 1);

    // 7. Published policy cannot be deleted
    let del_err = sdk.delete_policy("l7_guard").await.unwrap_err();
    assert!(matches!(
        del_err,
        ClientError::Api {
            status: reqwest::StatusCode::CONFLICT,
            ..
        }
    ));

    cp_server.abort();
    dp_server.abort();
}

#[tokio::test]
async fn test_policy_slots_tag_fetch_replication_lifecycle_and_node_ack() {
    let dir = tempfile::tempdir().unwrap();
    let (sdk, cp_server) = spawn_control_plane(dir.path()).await;

    // 1. Agent creates a test policy with mode=Enforce requested — control plane forces Shadow!
    let (test_policy, max_slots) = sdk
        .upsert_test_policy(
            &sample_policy_doc("shadow_edge", "Shadow Edge Test"),
            &PolicyTargeting::enforce()
                .tag("env", "prod")
                .tag("tier", "edge")
                .sample_rate_bps(2500)
                .build(),
        )
        .await
        .unwrap();
    assert_eq!(test_policy.targeting.mode, PolicyMode::Shadow);
    assert_eq!(test_policy.replication_status, ReplicationStatus::Published);
    assert_eq!(max_slots, 16);

    // 2. Agent creates another test policy targeting env=dev (non-matching tag).
    sdk.upsert_test_policy(
        &sample_policy_doc("shadow_dev", "Shadow Dev Test"),
        &PolicyTargeting::shadow().tag("env", "dev").build(),
    )
    .await
    .unwrap();

    // 3. Agent proposes a promoted policy (unapproved — must NOT appear in fetch).
    let proposal = sdk
        .propose_change(&ProposalRequest {
            policy_id: "prod_guard".into(),
            base_revision: 0,
            author: "agent-1".into(),
            rationale: "Promote tested edge rule".into(),
            candidate: sample_policy_doc("prod_guard", "Prod Guard v1"),
            submit: true,
        })
        .await
        .unwrap();

    // 4. Node with tags env=prod, tier=edge fetches immutable policies.
    let node_tags = BTreeMap::from([
        ("env".to_owned(), "prod".to_owned()),
        ("tier".to_owned(), "edge".to_owned()),
    ]);
    let fetched = sdk.fetch_policies_for_tags(&node_tags).await.unwrap();
    assert_eq!(fetched.len(), 1);
    assert_eq!(fetched[0].policy_id, "shadow_edge");
    assert_eq!(fetched[0].targeting.mode, PolicyMode::Shadow);
    assert_eq!(fetched[0].targeting.sample_rate_bps, 2500);

    // 5. Control plane approves & releases prod_guard for pull-based replication.
    sdk.approve_proposal(&proposal.id, "sec-lead", "Approved for shadow rollout")
        .await
        .unwrap();
    let (_, imm) = sdk
        .release_proposal(
            &proposal.id,
            &PolicyTargeting::shadow().tag("env", "prod").tag("tier", "edge").build(),
        )
        .await
        .unwrap();

    // 6. Node fetches exact immutable revision and acks it -> Published transitions to Active.
    let exact = sdk.get_immutable_revision("prod_guard", imm.revision).await.unwrap();
    assert_eq!(exact.document_digest, imm.document_digest);

    let ack = sdk
        .ack_policy(
            "prod_guard",
            &NodeAckRequest {
                node_id: "ebpf-node-1".into(),
                tags: node_tags.clone(),
                revision: imm.revision,
                document_digest: imm.document_digest,
                mode: PolicyMode::Shadow,
                sampled_count: 42,
                allow_count: 40,
                deny_count: 2,
            },
        )
        .await
        .unwrap();
    assert_eq!(ack.replication_status, ReplicationStatus::Active);
    assert!(ack.node_acks["ebpf-node-1"].synced);
    assert_eq!(ack.node_acks["ebpf-node-1"].sampled_count, 42);

    // 7. Revoking prod_guard removes it from future node fetches.
    let status = sdk.revoke_policy("prod_guard").await.unwrap();
    assert_eq!(status, ReplicationStatus::Revoked);

    let fetched2 = sdk.fetch_policies_for_tags(&node_tags).await.unwrap();
    assert_eq!(fetched2.len(), 1);
    assert_eq!(fetched2[0].policy_id, "shadow_edge");

    cp_server.abort();
}
