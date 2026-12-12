use super::*;
use ipe_core::runtime_facts::{FieldSchema, IngestionMode};
use std::collections::BTreeMap;

fn sample_engine() -> PolicyEngine {
    let input_schema = Schema::Record {
        fields: BTreeMap::from([
            ("caller".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("target_role".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("action".into(), FieldSchema { schema: Schema::String, optional: false }),
            ("ttl_seconds".into(), FieldSchema { schema: Schema::Int, optional: false }),
        ]),
    };
    let scope = Scope::new("acme", "prod");
    let engine = PolicyEngine::new(input_schema);
    engine
        .register_collection(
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
        )
        .unwrap();
    engine
        .load_policy(
            scope,
            r#"
language 2
policy magellan_lease_gate: "Gate short-lived role acquisition"
triggers when input.action == "acquire_role"
facts
  grant = data.role_grants[input.caller] fresh within 300s
requires
  grant.value.approved == true and input.ttl_seconds <= grant.value.max_ttl_seconds
"#,
        )
        .unwrap();
    engine
}

async fn round_trip<R, W>(reader: &mut BufReader<R>, writer: &mut W, line: &str) -> Value
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.write_all(b"\n").await.unwrap();
    writer.flush().await.unwrap();
    let mut resp = String::new();
    reader.read_line(&mut resp).await.unwrap();
    serde_json::from_str(&resp).unwrap()
}

#[tokio::test]
async fn stdio_ndjson_stream_evaluates_lease_checks_and_rejects_malformed_frames() {
    let state = IpcState::from_engine(sample_engine());
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let server_task = tokio::spawn(serve_stream(state, server_read, server_write));

    let (client_read, mut client_write) = tokio::io::split(client_io);
    let mut client_lines = BufReader::new(client_read);

    // 1. Ping
    let pong = round_trip(&mut client_lines, &mut client_write, r#"{"id":1,"op":"ping"}"#).await;
    assert_eq!(pong["ok"], true);
    assert_eq!(pong["result"]["configured"], true);

    // 2. Commit a valid grant fact
    let commit = round_trip(
        &mut client_lines,
        &mut client_write,
        &json!({
            "id": 2,
            "op": "commit_facts",
            "scope": {"tenant": "acme", "environment": "prod"},
            "collection": "role_grants",
            "source_id": "magellan-approvals",
            "now": 1000,
            "mutations": [{
                "key": "svc:latchkey",
                "value": {"approved": true, "max_ttl_seconds": 300},
                "source_revision": 1,
                "observed_at": 1000,
                "ttl_seconds": 120
            }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(commit["ok"], true);
    assert_eq!(commit["result"]["committed"], 1);

    // 3. Evaluate -> Allow with evidence_deadline 1120
    let allow = round_trip(
        &mut client_lines,
        &mut client_write,
        &json!({
            "id": 3,
            "op": "evaluate",
            "scope": {"tenant": "acme", "environment": "prod"},
            "now": 1020,
            "input": {
                "caller": "svc:latchkey",
                "target_role": "role:magellan-admin",
                "action": "acquire_role",
                "ttl_seconds": 60
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(allow["ok"], true);
    assert_eq!(allow["result"]["decision"], "allow");
    assert_eq!(allow["result"]["allowed"], true);
    assert_eq!(allow["result"]["evidence_deadline"], 1120);
    assert!(allow["result"]["permit"].is_object());

    // 3b. Verify the issued ActionPermit via IPC
    let verified = round_trip(
        &mut client_lines,
        &mut client_write,
        &json!({
            "id": 31,
            "op": "verify_permit",
            "permit": allow["result"]["permit"],
            "scope": {"tenant": "acme", "environment": "prod"},
            "now": 1050,
            "input": {
                "caller": "svc:latchkey",
                "target_role": "role:magellan-admin",
                "action": "acquire_role",
                "ttl_seconds": 60
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["result"]["valid"], true);
    assert_eq!(verified["result"]["remaining_ttl"], 70);

    // 3c. Export & reload a verified PolicyBundle over IPC
    let exported = round_trip(
        &mut client_lines,
        &mut client_write,
        &json!({
            "id": 32,
            "op": "export_bundle",
            "scope": {"tenant": "acme", "environment": "prod"}
        })
        .to_string(),
    )
    .await;
    assert_eq!(exported["ok"], true);
    let loaded = round_trip(
        &mut client_lines,
        &mut client_write,
        &json!({
            "id": 33,
            "op": "load_bundle",
            "bundle": exported["result"]
        })
        .to_string(),
    )
    .await;
    assert_eq!(loaded["ok"], true);
    assert_eq!(loaded["result"]["policies"], json!(["magellan_lease_gate"]));

    // 4. Evaluate after expiry -> fail-closed deny / indeterminate
    let expired = round_trip(
        &mut client_lines,
        &mut client_write,
        &json!({
            "id": 4,
            "op": "evaluate",
            "scope": {"tenant": "acme", "environment": "prod"},
            "now": 1120,
            "input": {
                "caller": "svc:latchkey",
                "target_role": "role:magellan-admin",
                "action": "acquire_role",
                "ttl_seconds": 60
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(expired["ok"], true);
    assert_eq!(expired["result"]["decision"], "deny");
    assert_eq!(expired["result"]["evaluation_status"], "indeterminate");
    assert_eq!(expired["result"]["allowed"], false);

    // 5. Duplicate JSON keys are rejected by ipe-json
    let dup =
        round_trip(&mut client_lines, &mut client_write, r#"{"id":5,"op":"ping","op":"ping"}"#)
            .await;
    assert_eq!(dup["ok"], false);
    assert_eq!(dup["error"]["code"], "invalid_json");

    // 6. Oversized frame is rejected without closing the stream
    let huge = "a".repeat(MAX_IPC_FRAME_BYTES + 16);
    let too_large = round_trip(&mut client_lines, &mut client_write, &huge).await;
    assert_eq!(too_large["ok"], false);
    assert_eq!(too_large["error"]["code"], "frame_too_large");

    // 7. Stream remains healthy after oversized frame
    let pong2 = round_trip(&mut client_lines, &mut client_write, r#"{"id":6,"op":"ping"}"#).await;
    assert_eq!(pong2["ok"], true);

    drop(client_write);
    drop(client_lines);
    server_task.await.unwrap().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn unix_socket_ipc_supports_dynamic_configure_and_evaluate() {
    let dir = std::env::temp_dir().join(format!(
        "ipe-ipc-test-{}-{}",
        std::process::id(),
        jiff::Timestamp::now().as_nanosecond()
    ));
    tokio::fs::create_dir_all(&dir).await.unwrap();
    let sock_path = dir.join("ipe.sock");

    let listener = UnixListener::bind(&sock_path).unwrap();
    let state = IpcState::empty();
    let accept_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (r, w) = stream.into_split();
        serve_stream(state, r, w).await.unwrap();
    });

    let client = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
    let (r, mut w) = client.into_split();
    let mut lines = BufReader::new(r);

    // Before configure -> not_configured
    let unconfigured = round_trip(
        &mut lines,
        &mut w,
        &json!({
            "id": 1,
            "op": "evaluate",
            "scope": {"tenant": "acme", "environment": "prod"},
            "now": 100,
            "input": {}
        })
        .to_string(),
    )
    .await;
    assert_eq!(unconfigured["ok"], false);
    assert_eq!(unconfigured["error"]["code"], "not_configured");

    // Configure dynamically over the socket
    let cfg = round_trip(
        &mut lines,
        &mut w,
        &json!({
            "id": 2,
            "op": "configure",
            "input_schema": {
                "type": "record",
                "fields": {
                    "caller": {"schema": {"type": "string"}},
                    "role": {"schema": {"type": "string"}}
                }
            },
            "policies": [{
                "scope": {"tenant": "acme", "environment": "prod"},
                "source": "language 2\npolicy allow_latchkey: \"Allow latchkey\"\ntriggers when input.caller == \"svc:latchkey\"\nrequires input.role == \"role:reader\"\n"
            }]
        })
        .to_string(),
    )
    .await;
    assert_eq!(cfg["ok"], true);

    let eval = round_trip(
        &mut lines,
        &mut w,
        &json!({
            "id": 3,
            "op": "evaluate",
            "scope": {"tenant": "acme", "environment": "prod"},
            "now": 100,
            "max_steps": 500,
            "input": {"caller": "svc:latchkey", "role": "role:reader"}
        })
        .to_string(),
    )
    .await;
    assert_eq!(eval["ok"], true);
    assert_eq!(eval["result"]["decision"], "allow");

    drop(w);
    accept_task.await.unwrap();
    let _ = tokio::fs::remove_dir_all(&dir).await;
}
