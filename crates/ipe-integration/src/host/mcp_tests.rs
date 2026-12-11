use super::{Config, Host};
use serde_json::{json, Value};
use std::future::IntoFuture;

fn parse_sse_json(body: &str) -> Value {
    for line in body.lines() {
        if let Some(payload) = line.strip_prefix("data:") {
            let trimmed = payload.trim();
            if !trimmed.is_empty() {
                return serde_json::from_str(trimmed).expect("valid SSE JSON payload");
            }
        }
    }
    serde_json::from_str(body).expect("valid JSON response body")
}

#[tokio::test]
async fn streamable_http_mcp_requires_auth_and_serves_control_plane_tools() {
    let dir = tempfile::tempdir().unwrap();
    let token_env = "IPE_TEST_MCP_TOKEN";
    let token = "mcp-secret-token-0123456789abcdef";
    std::env::set_var(token_env, token);
    let config: Config = serde_json::from_value(json!({
        "listen": "127.0.0.1:0",
        "api_token_env": token_env,
        "state_dir": dir.path().join("state"),
        "connections": [{"id": "fixture", "origin": "http://127.0.0.1:9/"}],
        "operations": [{"name": "sample", "connection": "fixture", "path": "/sample", "parameters": {}, "decoder": "json", "fields": ["status"]}]
    }))
    .unwrap();
    let host = Host::new(config).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(axum::serve(listener, host.router()).into_future());

    let client = reqwest::Client::new();
    let mcp_url = format!("http://{addr}/mcp");

    let init_body = serde_json::to_vec(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "ipe-test", "version": "1.0" }
        }
    }))
    .unwrap();

    // 1. Unauthenticated request is rejected with 401.
    let unauth = client
        .post(&mcp_url)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init_body.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. Authenticated initialize creates a Streamable HTTP session.
    let init_resp = client
        .post(&mcp_url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(init_body)
        .send()
        .await
        .unwrap();
    assert_eq!(init_resp.status(), reqwest::StatusCode::OK);
    let session_id = init_resp
        .headers()
        .get("mcp-session-id")
        .expect("mcp-session-id header")
        .to_str()
        .unwrap()
        .to_owned();
    let init_json = parse_sse_json(&init_resp.text().await.unwrap());
    assert_eq!(init_json["result"]["serverInfo"]["name"], "ipe-integration-host");

    // 3. Send notifications/initialized.
    let notif = client
        .post(&mcp_url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session_id)
        .body(
            serde_json::to_vec(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))
                .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert!(notif.status().is_success());

    // 4. List tools and call host_capabilities.
    let list_resp = client
        .post(&mcp_url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session_id)
        .body(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {}
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
    let list_json = parse_sse_json(&list_resp.text().await.unwrap());
    let tool_names: Vec<&str> = list_json["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(tool_names.contains(&"host_capabilities"));
    assert!(tool_names.contains(&"list_policies"));
    assert!(tool_names.contains(&"list_proposals"));

    let call_resp = client
        .post(&mcp_url)
        .bearer_auth(token)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-session-id", &session_id)
        .body(
            serde_json::to_vec(&json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": { "name": "host_capabilities", "arguments": {} }
            }))
            .unwrap(),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(call_resp.status(), reqwest::StatusCode::OK);
    let call_json = parse_sse_json(&call_resp.text().await.unwrap());
    assert_eq!(call_json["result"]["structuredContent"]["host"], "local_installations_v1");

    server.abort();
}
