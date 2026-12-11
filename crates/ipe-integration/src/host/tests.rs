use super::*;
use axum::response::IntoResponse;
use std::sync::atomic::AtomicUsize;

const PROGRAM: &str = r#"
function step(context,responses,state) {
  if(state===null)return ipe.exchange([ipe.call('read','sample')],{phase:'read'});
  if(state.phase==='done')return ipe.complete({coverage:'sample'});
  const r=ipe.response(responses,'read');
  if(r.code)throw new Error('read_failed');
  const value=ipe.records(responses,'read')[0];
  const source={definition:{namespace:'fixture',resource:'fixture',path:'sample'},revision:'1',pointer:''};
  const execution={namespace:'fixture',resource:'fixture',run:'1',attempt:1,job:null,step:null};
  const entities={
    evidence:{kind:'evidence',source,method:'provider_document',description:'Fixture observation'},
    fact:{kind:'fact',subject:'execution:'+JSON.stringify(['fixture','fixture','1',1,null,null]),predicate:'status',value:value.status,authority:'fixture',execution},
    outcome:{kind:'outcome',execution,definition:source,title:'Fixture execution',status:'completed',conclusion:value.status,duration_ms:value.duration_ms,started_at:null,completed_at:null,declaration_candidates:[],correlation:'unknown'}
  };
  const observations=['evidence','fact','outcome'].map(kind=>({model:{schema_version:1,scope:'fixture',claim:'provider_reported',entity:entities[kind]},data:value,receipts:[r.receipt]}));
  return ipe.exchange([],{phase:'done'},observations);
}
"#;
fn package(enabled: bool) -> Installation {
    Installation {
        source: PROGRAM.into(),
        operations: vec!["sample".into()],
        input: json!({}),
        interval_seconds: 1,
        enabled,
        fact_ttl_seconds: 1,
        output_kinds: vec!["evidence".into(), "fact".into(), "outcome".into()],
    }
}
async fn fixture() -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let attempts = Arc::new(AtomicUsize::new(0));
    let count = attempts.clone();
    let app = Router::new().route(
        "/sample",
        get(move || {
            let count = count.clone();
            async move {
                let attempt = count.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    (StatusCode::SERVICE_UNAVAILABLE, "private upstream message").into_response()
                } else {
                    tokio::time::sleep(Duration::from_millis(80)).await;
                    Json(json!({"status":"success","duration_ms":42,"hidden":"private"}))
                        .into_response()
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}/"), attempts, task)
}
fn config(dir: &Path, origin: &str) -> Config {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let key = format!("IPE_HOST_TEST_{}", NEXT.fetch_add(1, Ordering::SeqCst));
    std::env::set_var(&key, "host_test_token_with_at_least_32_bytes");
    serde_json::from_value(json!({"listen":"127.0.0.1:0","api_token_env":key,"state_dir":dir.join("state"),"connections":[{"id":"test","origin":origin}],"operations":[{"name":"sample","connection":"test","path":"/sample","parameters":{},"decoder":"json","fields":["status","duration_ms"]}]})).unwrap()
}
async fn completed(host: &Host, id: &str, run_id: u64) -> Run {
    for _ in 0..100 {
        if let Some(run) = host.store.lock().await.integrations[id]
            .runs
            .iter()
            .find(|r| r.id == run_id && r.status != "running")
            .cloned()
        {
            return run;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("run did not finish");
}
#[tokio::test]
async fn hosted_code_retries_retains_typed_records_and_survives_restart() {
    let (origin, attempts, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    let first = host.start("example", "manual").await.unwrap();
    assert!(host.start("example", "manual").await.is_err());
    let run = completed(&host, "example", first).await;
    assert_eq!(run.status, "succeeded");
    assert_eq!(run.metrics.retries, 1);
    assert_eq!(attempts.load(Ordering::SeqCst), 2);
    assert_eq!(run.records.len(), 3);
    assert!(run
        .records
        .iter()
        .all(|r| r.model.as_ref().is_some_and(|m| m.schema_version == 1)
            && r.revision_id.starts_with("sha256:")));
    assert_eq!(run.evidence.len(), 1);
    assert_eq!(run.records[0].source_evidence[0]["operation"], "sample");
    assert!(run.records.iter().all(|r| r.data.get("hidden").is_none()));
    let fact = run.records.iter().find(|r| r.kind == "fact").unwrap();
    assert_eq!(fact.expires_at, Some(fact.observed_at + 1));
    let before = host.store.lock().await.integrations["example"].current.clone();
    let mut bad = package(false);
    bad.source = "function step(){throw new Error('secret details');}".into();
    host.install("example", bad).await.unwrap();
    let failed = host.start("example", "manual").await.unwrap();
    let run = completed(&host, "example", failed).await;
    assert_eq!(run.status, "failed");
    assert_eq!(run.error.as_deref(), Some("script_failed"));
    assert_eq!(
        host.store.lock().await.integrations["example"].current[0].observed_at,
        before[0].observed_at
    );
    host.stop().await;
    drop(host);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    let store = restored.store.lock().await;
    assert_eq!(store.integrations["example"].runs.len(), 2);
    assert!(
        store.integrations["example"]
            .current
            .iter()
            .find(|r| r.kind == "fact")
            .unwrap()
            .expires_at
            .unwrap()
            <= now()
    );
    drop(store);
    restored.stop().await;
    provider.abort();
    let _ = provider.await;
}
#[tokio::test]
async fn scheduler_runs_hosted_code_and_manual_calls_do_not_overlap() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("scheduled", package(true)).await.unwrap();
    let scheduler = tokio::spawn(host.clone().scheduler());
    let mut success = false;
    for _ in 0..100 {
        if host.store.lock().await.integrations["scheduled"]
            .runs
            .iter()
            .any(|r| r.trigger == "schedule" && r.status == "succeeded")
        {
            success = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(success);
    host.stop().await;
    scheduler.await.unwrap();
    provider.abort();
    let _ = provider.await;
}
#[tokio::test]
async fn unauthenticated_install_is_rejected_and_forged_operations_do_no_io() {
    let (origin, attempts, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = host.router();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let url = format!("http://{addr}/v1/integrations/test");
    let body = serde_json::to_string(&package(false)).unwrap();
    assert_eq!(
        client.put(&url).body(body.clone()).send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    let token = host.token.expose_secret();
    assert_eq!(
        client.put(&url).bearer_auth(token).body(body).send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .put(&url)
            .bearer_auth(token)
            .body("{\"source\":\"a\",\"source\":\"b\"}")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let mut bad = package(false);
    bad.source = "function step(){return ipe.exchange([ipe.call('r','not_granted')]);}".into();
    host.install("test", bad).await.unwrap();
    let run = host.start("test", "manual").await.unwrap();
    assert_eq!(
        completed(&host, "test", run).await.error.as_deref(),
        Some("operation_not_permitted")
    );
    assert_eq!(attempts.load(Ordering::SeqCst), 0);
    let mut forged = package(false);
    forged.source = PROGRAM.replace("receipts:[r.receipt]", "receipts:['fake']");
    host.install("test", forged).await.unwrap();
    let run = host.start("test", "manual").await.unwrap();
    assert_eq!(
        completed(&host, "test", run).await.error.as_deref(),
        Some("observation_not_permitted")
    );
    host.stop().await;
    server.abort();
    provider.abort();
    let _ = server.await;
    let _ = provider.await;
}
#[tokio::test]
async fn durable_state_has_one_writer_and_interrupted_runs_are_not_success() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    assert!(Host::new(config(dir.path(), &origin)).await.is_err());
    host.install("test", package(false)).await.unwrap();
    {
        let mut store = host.store.lock().await;
        store.integrations.get_mut("test").unwrap().runs.push(Run {
            id: 99,
            trigger: "test".into(),
            status: "running".into(),
            started_at: now(),
            finished_at: None,
            elapsed_ms: 0,
            adapter_digest: "old".into(),
            steps: 0,
            metrics: Metrics::default(),
            error: None,
            records: vec![],
            evidence: vec![],
            summary: Value::Null,
            coverage: Vec::new(),
            progress: Vec::new(),
            trace: None,
        });
        persist(&dir.path().join("state"), &store).await.unwrap();
    }
    drop(host);
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    assert_eq!(restored.store.lock().await.integrations["test"].runs[0].status, "interrupted");
    restored.stop().await;
    provider.abort();
    let _ = provider.await;
}
#[test]
fn authored_program_compiles_and_time_helpers_are_deterministic() {
    ScriptAdapter::from_source(
        include_str!("../../../../testing/integration/hosted/github-actions.js"),
        false,
    )
    .unwrap();
}

#[tokio::test]
async fn monitor_session_requires_token_and_protects_cookie_requests() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut settings = config(dir.path(), &origin);
    settings.listen = address;
    let host = Host::new(settings).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    let app = host.router();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let base = format!("http://{address}");
    let login = |value: &str| {
        client
            .post(format!("{base}/session"))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(format!("token={value}"))
    };
    assert_eq!(login("invalid").send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let response = login(host.token.expose_secret()).send().await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/");
    let cookie = response.headers()["set-cookie"].to_str().unwrap();
    assert!(cookie.contains("HttpOnly; SameSite=Strict"));
    assert!(cookie.contains("Path=/;"));
    assert!(response
        .headers()
        .get_all("set-cookie")
        .iter()
        .any(|v| { v.to_str().is_ok_and(|s| s.contains("Path=/v1/; Max-Age=0")) }));
    assert!(!cookie.contains(host.token.expose_secret()));
    let cookie = cookie.split(';').next().unwrap();
    let url = format!("{base}/v1/integrations/example");
    let read = || client.get(&url).header("cookie", cookie);
    assert_eq!(read().send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        read()
            .header("x-ipe-monitor", "1")
            .header("origin", "https://other.test")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        read()
            .header("x-ipe-monitor", "1")
            .header("host", "other.test")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let response = read().header("x-ipe-monitor", "1").send().await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("source"));
    assert!(!text.contains(host.token.expose_secret()));
    let refresh = || client.post(format!("{base}/v1/host/session"));
    assert_eq!(refresh().send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        refresh()
            .header("cookie", cookie)
            .header("x-ipe-monitor", "1")
            .header("origin", "https://other.test")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let migrated = refresh()
        .header("cookie", cookie)
        .header("x-ipe-monitor", "1")
        .send()
        .await
        .unwrap();
    assert_eq!(migrated.status(), StatusCode::OK);
    assert!(migrated.headers()["set-cookie"].to_str().unwrap().contains("Path=/;"));
    assert_eq!(
        client
            .get(format!("{base}/v2/integrations/example/operations"))
            .header("cookie", cookie)
            .header("x-ipe-monitor", "1")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{base}/v1/integrations/example/runs"))
            .header("cookie", cookie)
            .header("x-ipe-monitor", "1")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::ACCEPTED
    );
    host.stop().await;
    server.abort();
    provider.abort();
}

#[tokio::test]
async fn external_outcomes_survive_polling_collector_eviction_and_restart() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    for _ in 0..2 {
        let id = host.start("example", "manual").await.unwrap();
        assert_eq!(completed(&host, "example", id).await.status, "succeeded");
    }
    {
        let store = host.store.lock().await;
        let execution = &store.integrations["example"].outcomes.executions
            ["execution:[\"fixture\",\"fixture\",\"1\",1,null,null]"];
        assert_eq!(
            execution.changes.len(),
            1,
            "identical polling is not a new execution or outcome change"
        );
    }
    let mut changed = package(false);
    changed.source = PROGRAM.replace(
        "const value=ipe.records(responses,'read')[0];",
        "const value=ipe.records(responses,'read')[0];value.status='failure';",
    );
    host.install("example", changed).await.unwrap();
    let id = host.start("example", "manual").await.unwrap();
    assert_eq!(completed(&host, "example", id).await.status, "succeeded");
    let mut no_outcomes = package(false);
    no_outcomes.source = PROGRAM.replace("['evidence','fact','outcome']", "['evidence','fact']");
    host.install("example", no_outcomes).await.unwrap();
    for _ in 0..HISTORY + 1 {
        let id = host.start("example", "manual").await.unwrap();
        assert_eq!(completed(&host, "example", id).await.status, "succeeded");
    }
    host.stop().await;
    drop(host);
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    {
        let store = restored.store.lock().await;
        let installed = &store.integrations["example"];
        assert_eq!(installed.runs.len(), HISTORY);
        assert!(installed.runs.iter().all(|r| r.records.iter().all(|r| r.kind != "outcome")));
        assert_eq!(installed.outcomes.executions.len(), 1);
        let execution =
            &installed.outcomes.executions["execution:[\"fixture\",\"fixture\",\"1\",1,null,null]"];
        assert_eq!(execution.changes.len(), 2);
        assert_eq!(execution.latest.data["status"], "failure");
        assert_eq!(execution.changes[0].data["status"], "success");
    }
    assert!(
        outcome_archive(State(restored.clone()), HeaderMap::new(), ApiPath("example".into()))
            .await
            .is_err()
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", restored.token.expose_secret()).parse().unwrap(),
    );
    let Json(export) = outcome_archive(State(restored.clone()), headers, ApiPath("example".into()))
        .await
        .unwrap();
    assert_eq!(export["schema"], "ipe.integration.outcome-archive.v1");
    assert_eq!(
        export["executions"]["execution:[\"fixture\",\"fixture\",\"1\",1,null,null]"]["changes"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert!(!export.to_string().contains(restored.token.expose_secret()));
    restored.stop().await;
    provider.abort();
}

#[tokio::test]
async fn malformed_model_rejects_entire_capture_without_replacing_evidence() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    let id = host.start("example", "manual").await.unwrap();
    assert_eq!(completed(&host, "example", id).await.status, "succeeded");
    let before =
        serde_json::to_value(&host.store.lock().await.integrations["example"].current).unwrap();
    for (source, error) in [
        (
            PROGRAM.replace("schema_version:1", "schema_version:2"),
            "unsupported_model_schema",
        ),
        (
            PROGRAM.replace("claim:'provider_reported'", "claim:'inferred'"),
            "invalid_model",
        ),
        (
            PROGRAM.replace("predicate:'status'", "predicate:'status',unrecognized:true"),
            "invalid_observation",
        ),
    ] {
        let mut bad = package(false);
        bad.source = source;
        host.install("example", bad).await.unwrap();
        let id = host.start("example", "manual").await.unwrap();
        assert_eq!(completed(&host, "example", id).await.error.as_deref(), Some(error));
        assert_eq!(
            serde_json::to_value(&host.store.lock().await.integrations["example"].current).unwrap(),
            before
        );
    }
    host.stop().await;
    provider.abort();
}

#[tokio::test]
async fn legacy_outcomes_remain_exportable_without_inflating_typed_execution_counts() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    let id = host.start("example", "manual").await.unwrap();
    assert_eq!(completed(&host, "example", id).await.status, "succeeded");
    {
        let mut store = host.store.lock().await;
        let archive = &mut store.integrations.get_mut("example").unwrap().outcomes;
        for entry in archive.executions.values_mut() {
            entry.latest.model = None;
            for change in &mut entry.changes {
                change.model = None;
            }
        }
        persist(&dir.path().join("state"), &store).await.unwrap();
    }
    host.stop().await;
    drop(host);
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    {
        let store = restored.store.lock().await;
        assert_eq!(store.integrations["example"].outcomes.executions.len(), 0);
        assert_eq!(store.integrations["example"].outcomes.legacy_untyped.len(), 1);
    }
    let id = restored.start("example", "manual").await.unwrap();
    assert_eq!(completed(&restored, "example", id).await.status, "succeeded");
    {
        let store = restored.store.lock().await;
        assert_eq!(store.integrations["example"].outcomes.executions.len(), 1);
        assert_eq!(store.integrations["example"].outcomes.legacy_untyped.len(), 1);
    }
    restored.stop().await;
    provider.abort();
}

#[tokio::test]
async fn failed_script_retains_native_read_diagnostics_and_prior_records() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    let first = host.start("example", "manual").await.unwrap();
    assert_eq!(completed(&host, "example", first).await.status, "succeeded");
    let prior =
        serde_json::to_value(&host.store.lock().await.integrations["example"].current).unwrap();
    let mut bad = package(false);
    bad.source = r#"function step(context,responses,state) {
        if(state===null)return ipe.exchange([ipe.call('read','sample')],{});
        throw new Error('private mapping failure');
    }"#
    .into();
    host.install("example", bad).await.unwrap();
    let next = host.start("example", "manual").await.unwrap();
    let run = completed(&host, "example", next).await;
    assert_eq!(run.status, "failed");
    assert_eq!(run.error.as_deref(), Some("script_failed"));
    assert_eq!(run.evidence.len(), 1);
    assert_eq!(run.evidence[0]["status"], "observed");
    assert_eq!(run.evidence[0]["operation"], "sample");
    assert!(run.coverage.is_empty());
    assert_eq!(
        serde_json::to_value(&host.store.lock().await.integrations["example"].current).unwrap(),
        prior
    );
    host.stop().await;
    drop(host);
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    assert_eq!(
        restored.store.lock().await.integrations["example"]
            .runs
            .last()
            .unwrap()
            .evidence[0]["status"],
        "observed"
    );
    restored.stop().await;
    provider.abort();
}

#[tokio::test]
async fn complete_document_coverage_is_native_and_failed_reads_preserve_constraints() {
    let mode = Arc::new(AtomicUsize::new(0));
    let state = mode.clone();
    let provider_app = Router::new().route(
        "/document",
        get(move || {
            let state = state.clone();
            async move {
                match state.load(Ordering::SeqCst) {
                    1 => (StatusCode::FORBIDDEN, "private denial").into_response(),
                    2 => ([("link", "</document?page=2>; rel=\"next\"")], "jobs: {}\n")
                        .into_response(),
                    3 => "jobs: {}\n".into_response(),
                    _ => "jobs:\n  build: {}\n".into_response(),
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}/", listener.local_addr().unwrap());
    let provider = tokio::spawn(async move { axum::serve(listener, provider_app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = config(dir.path(), &origin);
    cfg.operations=vec![serde_json::from_value(json!({"name":"sample","connection":"test","path":"/document","decoder":"yaml",
        "parameters":{"repository":{"kind":"path","values":["fixture/repo"]},"path":{"kind":"path","values":["workflow.yml"]},"revision":{"kind":"path","values":["v1"]}},
        "snapshot_source":{"namespace":"fixture","resource_parameter":"repository","path_parameter":"path","revision_parameter":"revision"}
    })).unwrap()];
    let host = Host::new(cfg).await.unwrap();
    let mut p = package(false);
    p.output_kinds = vec!["constraint".into()];
    p.source=r#"function step(context,responses,state) {
      if(state===null)return ipe.exchange([ipe.call('read','sample',{repository:'fixture/repo',path:'workflow.yml',revision:'v1'})],{phase:'read'});
      if(state.phase==='done')return ipe.complete({collections:[{schema_version:1,scope:'workflow',kind:'constraint',receipt:state.receipt}]});
      const r=ipe.response(responses,'read'); if(r.code)throw new Error('read failed');
      const observations=Object.keys(r.data[0].document.jobs).map(id=>({
        model:{schema_version:1,scope:'workflow',claim:'declared',entity:{kind:'constraint',
          control:{namespace:'fixture',resource:'fixture/repo',operation:'run_job',local_id:id},
          source:{definition:{namespace:'fixture',resource:'fixture/repo',path:'workflow.yml'},revision:'v1',pointer:'/jobs/'+id},
          title:id,actor_context:'unknown',applicability:{dialect:'fixture',expression:null,default_behavior:'unknown'},
          obligations:[],dependencies:[],enforcer:'fixture'}},data:{},receipts:[r.receipt]}));
      return ipe.exchange([],{phase:'done',receipt:r.receipt},observations);
    }"#.into();
    host.install("example", p).await.unwrap();
    for (setting, expected, error_code, size) in [
        (0, "succeeded", None, 1),
        (1, "failed", Some("script_failed"), 1),
        (2, "failed", Some("coverage_read_incomplete"), 1),
        (3, "succeeded", None, 0),
    ] {
        mode.store(setting, Ordering::SeqCst);
        let run_id = host.start("example", "manual").await.unwrap();
        let run = completed(&host, "example", run_id).await;
        assert_eq!(run.status, expected);
        assert_eq!(run.error.as_deref(), error_code);
        assert_eq!(host.store.lock().await.integrations["example"].current.len(), size);
        if setting == 1 {
            assert_eq!(run.evidence[0]["status"], "unavailable");
            assert_eq!(run.evidence[0]["code"], "provider_access_denied");
        }
        if setting == 2 {
            assert_eq!(run.evidence[0]["pagination"], "more_pages");
            assert_eq!(run.evidence[0]["snapshot_source"], Value::Null);
        }
        if setting == 0 || setting == 3 {
            assert_eq!(run.coverage.len(), 1);
            assert_eq!(run.coverage[0].members.len(), size);
        }
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/integrations/example/coverage", listener.local_addr().unwrap());
    let app = host.router();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = reqwest::Client::new();
    assert_eq!(client.get(&url).send().await.unwrap().status(), StatusCode::UNAUTHORIZED);
    let body = client
        .get(&url)
        .bearer_auth(host.token.expose_secret())
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let body: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["schema"], "ipe.integration.collection-coverage.v1");
    assert_eq!(body["latest_run"]["complete_declaration_scopes"][0]["members"], json!([]));
    assert_eq!(body["retained_constraints"], json!([]));
    host.stop().await;
    server.abort();
    provider.abort();
}

#[tokio::test]
async fn review_accept_and_restore_persist_without_renewing_facts_or_replacing_collector() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    host.install("example", package(false)).await.unwrap();
    let run = host.start("example", "manual").await.unwrap();
    assert_eq!(completed(&host, "example", run).await.status, "succeeded");
    let first = host.store.lock().await.integrations["example"]
        .revisions
        .candidate
        .clone()
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        format!("Bearer {}", host.token.expose_secret()).parse().unwrap(),
    );
    assert_eq!(
        select_revision(host.clone(), HeaderMap::new(), "example".into(), first.clone(), false)
            .await
            .err()
            .unwrap()
            .0,
        StatusCode::UNAUTHORIZED
    );
    let _ = select_revision(host.clone(), headers.clone(), "example".into(), first.clone(), false)
        .await
        .unwrap();
    let mut replacement = package(false);
    replacement.source = PROGRAM.replace("Fixture observation", "Changed observation");
    host.install("example", replacement.clone()).await.unwrap();
    let run = host.start("example", "manual").await.unwrap();
    assert_eq!(completed(&host, "example", run).await.status, "succeeded");
    let second = host.store.lock().await.integrations["example"]
        .revisions
        .candidate
        .clone()
        .unwrap();
    assert_ne!(first, second);
    let _ = select_revision(host.clone(), headers.clone(), "example".into(), second, false)
        .await
        .unwrap();
    // Force the current fact to be expired. Restore must preserve its exact record and deadline.
    let facts_before = {
        let mut store = host.store.lock().await;
        let i = store.integrations.get_mut("example").unwrap();
        for r in i.current.iter_mut().filter(|r| r.kind == "fact") {
            r.expires_at = Some(1);
        }
        serde_json::to_value(&i.current).unwrap()
    };
    let _ = select_revision(host.clone(), headers.clone(), "example".into(), first.clone(), true)
        .await
        .unwrap();
    let catalog = review_catalog(State(host.clone()), headers, ApiPath("example".into()))
        .await
        .unwrap()
        .0;
    assert_eq!(catalog["accepted"], first);
    assert_eq!(catalog["facts"][0]["expired"], true);
    {
        let store = host.store.lock().await;
        let i = &store.integrations["example"];
        assert_eq!(serde_json::to_value(&i.current).unwrap(), facts_before);
        assert_eq!(i.package.source, replacement.source);
        assert!(i.revisions.catalog(&i.current).iter().all(|r| r.kind != "fact"));
    }
    let old_package = host.store.lock().await.integrations["example"]
        .revisions
        .get(&first)
        .unwrap()
        .package
        .clone();
    host.install("replay", old_package).await.unwrap();
    let replay_id = host.start("replay", "manual").await.unwrap();
    let replay = completed(&host, "replay", replay_id).await;
    assert_eq!(replay.status, "succeeded");
    let expected = host.store.lock().await.integrations["example"]
        .revisions
        .get(&first)
        .unwrap()
        .records[0]
        .model
        .clone();
    assert_eq!(replay.records.iter().find(|r| r.kind == "evidence").unwrap().model, expected);
    host.stop().await;
    drop(host);
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    assert_eq!(
        restored.store.lock().await.integrations["example"]
            .revisions
            .accepted
            .as_deref(),
        Some(first.as_str())
    );
    restored.stop().await;
    provider.abort();
}

#[tokio::test]
async fn state_file_creation_and_replacement_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let mut state = Store {
        next_run: u64::MAX,
        integrations: BTreeMap::new(),
        control_plane: proposals::ProposalStore::default(),
    };
    persist(dir.path(), &state).await.unwrap();
    let first: Store =
        serde_json::from_slice(&std::fs::read(dir.path().join("state.json")).unwrap()).unwrap();
    assert_eq!(first.next_run, u64::MAX);
    state.next_run = 1;
    persist(dir.path(), &state).await.unwrap();
    let replaced: Store =
        serde_json::from_slice(&std::fs::read(dir.path().join("state.json")).unwrap()).unwrap();
    assert_eq!(replaced.next_run, 1);
    assert!(!dir.path().join("state.tmp").exists());
}

#[tokio::test]
async fn sdk_task_progress_and_read_builders_survive_capture_and_restart() {
    let (origin, _, provider) = fixture().await;
    let dir = tempfile::tempdir().unwrap();
    let host = Host::new(config(dir.path(), &origin)).await.unwrap();
    let mut installed = package(false);
    installed.source = r#"
function step(context,responses,state) {
  if(context.capabilities.length!==1 || context.capabilities[0].name!=='sample'
    || context.capabilities[0].connection!==undefined || context.limits.steps!==128) throw Error('bad_capabilities');
  const plan=ipe.tasks(state);
  if(state===null) {
    plan.enqueue({kind:'sample'},'sample');
    const task=plan.next();
    return ipe.exchange([plan.request(task,'sample',{})],plan.state,[],plan.progress('dispatch','sample'));
  }
  const pending=plan.state.current;
  if(!pending)return ipe.complete({coverage:'sample'});
  const read=ipe.readResult(responses,pending.id);
  plan.receive(responses);
  const source={definition:{namespace:'fixture',resource:'fixture',path:'sample'},revision:'1',pointer:''};
  const record=read.observations('fixture','provider_reported').emit({kind:'evidence',source,method:'provider_document',description:'Observed sample'},read.data[0]);
  const association=read.observations('fixture','provider_reported').emit({kind:'association',subject:'release',predicate:'change_for',target:'ticket:42',context:{artifact:'sha256:fixture'},authority:'fixture',resolution:'resolved'},{});
  return ipe.exchange([],plan.state,[record,association],plan.progress('emit','sample'));
}"#.into();
    installed.output_kinds.push("association".into());
    host.install("sdk", installed).await.unwrap();
    let id = host.start("sdk", "manual").await.unwrap();
    let run = completed(&host, "sdk", id).await;
    assert_eq!(run.status, "succeeded", "{:?}", run.error);
    assert_eq!(run.records.len(), 2);
    let association = run.records.iter().find(|r| r.kind == "association").unwrap();
    assert_eq!(association.expires_at, Some(association.observed_at + 1));
    assert_eq!(run.progress.len(), 2);
    assert_eq!(run.progress[0]["reported"]["phase"], "dispatch");
    assert_eq!(run.progress[1]["reported"]["completed"], 1);
    assert_eq!(run.records[0].receipts[0], run.evidence[0]["receipt"]);
    host.stop().await;
    drop(host);
    let restored = Host::new(config(dir.path(), &origin)).await.unwrap();
    assert_eq!(restored.store.lock().await.integrations["sdk"].runs[0].progress.len(), 2);
    restored.stop().await;
    provider.abort();
}
