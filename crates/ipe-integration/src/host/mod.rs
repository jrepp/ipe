//! A local installation host: code, scheduling, brokered reads, typed records,
//! durable bounded history, and authenticated monitoring share one endpoint.
mod assessments;
mod broker;
mod coverage;
mod coverage_explanations;
mod credentials;
mod domain;
mod explanations;
mod mcp;
mod model;
mod outcomes;
mod proposals;
mod revisions;
use crate::script::ScriptAdapter;
use axum::{
    extract::{DefaultBodyLimit, Path as ApiPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::Html,
    routing::{get, post, put},
    Form, Json, Router,
};
use broker::{Broker, Metrics};
use secrecy::{ExposeSecret, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{Read, Write},
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use subtle::ConstantTimeEq;
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinSet;

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}

fn name(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

type Result<T> = std::result::Result<T, &'static str>;
type ApiError = (StatusCode, Json<Value>);
const MAX_STORE: usize = 16 * 1024 * 1024;
const MAX_RUN_BYTES: usize = 512 * 1024;
const HISTORY: usize = 8;
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub listen: SocketAddr,
    api_token_env: String,
    state_dir: PathBuf,
    connections: Vec<broker::ConnectionConfig>,
    operations: Vec<broker::Operation>,
    #[serde(default)]
    evidence_rules: Vec<assessments::Rule>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Installation {
    source: String,
    operations: Vec<String>,
    input: Value,
    interval_seconds: u64,
    enabled: bool,
    fact_ttl_seconds: u64,
    output_kinds: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Record {
    #[serde(default)]
    model: Option<model::Model>,
    #[serde(default)]
    revision_id: String,
    kind: String,
    key: String,
    data: Value,
    receipts: Vec<String>,
    #[serde(default)]
    source_evidence: Vec<Value>,
    observed_at: u64,
    expires_at: Option<u64>,
    run_id: u64,
    adapter_digest: String,
}
#[derive(Clone, Serialize, Deserialize)]
struct Run {
    id: u64,
    trigger: String,
    status: String,
    started_at: u64,
    finished_at: Option<u64>,
    elapsed_ms: u64,
    adapter_digest: String,
    steps: usize,
    metrics: Metrics,
    error: Option<String>,
    records: Vec<Record>,
    #[serde(default)]
    evidence: Vec<Value>,
    summary: Value,
    #[serde(default)]
    coverage: Vec<coverage::VerifiedScope>,
    #[serde(default)]
    progress: Vec<Value>,
    /// Native-validated emissions, including staged records from failed runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    trace: Option<RunTrace>,
}
const MAX_TRACE_EMISSIONS: usize = 256;
const MAX_TRACE_BYTES: usize = 128 * 1024;
#[derive(Clone, Serialize, Deserialize)]
struct Emission {
    step: usize,
    key: String,
    kind: String,
    revision_id: String,
    receipts: Vec<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct RunTrace {
    schema_version: u16,
    emissions: Vec<Emission>,
    omitted: usize,
}
impl RunTrace {
    fn new() -> Self {
        Self {
            schema_version: 1,
            emissions: Vec::new(),
            omitted: 0,
        }
    }

    fn record(&mut self, step: usize, record: &Record) {
        if self.emissions.len() >= MAX_TRACE_EMISSIONS {
            self.omitted = self.omitted.saturating_add(1);
            return;
        }
        self.emissions.push(Emission {
            step,
            key: record.key.clone(),
            kind: record.kind.clone(),
            revision_id: record.revision_id.clone(),
            receipts: record.receipts.clone(),
        });
        // Reserve space for every decimal digit of a later omitted count.
        let count_reserve = usize::MAX.to_string().len();
        if serde_json::to_vec(self)
            .map_or(true, |bytes| bytes.len() > MAX_TRACE_BYTES - count_reserve)
        {
            self.emissions.pop();
            self.omitted = self.omitted.saturating_add(1);
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Installed {
    package: Installation,
    digest: String,
    next_due: u64,
    current: Vec<Record>,
    #[serde(default)]
    outcomes: outcomes::Archive,
    #[serde(default)]
    revisions: revisions::Archive,
    runs: Vec<Run>,
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Store {
    next_run: u64,
    integrations: BTreeMap<String, Installed>,
    #[serde(default)]
    control_plane: proposals::ProposalStore,
}
pub struct Host {
    config: Config,
    broker: Broker,
    token: SecretString,
    store: Mutex<Store>,
    adapters: Mutex<HashMap<String, ScriptAdapter>>,
    workers: Mutex<JoinSet<()>>,
    slots: Arc<Semaphore>,
    stopping: AtomicBool,
    _lock: File,
}
fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}
fn error(status: StatusCode, code: &str) -> ApiError {
    (status, Json(json!({"code":code})))
}
fn validate(package: &Installation, broker: &Broker) -> Result<()> {
    if package.source.len() > 128 * 1024
        || package.source.is_empty()
        || package.operations.is_empty()
        || package.operations.len() > 16
        || package.operations.iter().any(|n| !broker.operations.contains_key(n))
        || !(1..=86400).contains(&package.interval_seconds)
        || !(1..=86400).contains(&package.fact_ttl_seconds)
        || package.output_kinds.is_empty()
        || package
            .output_kinds
            .iter()
            .any(|k| !model::KINDS.contains(&k.as_str()) && k != "contract")
        || serde_json::to_vec(&package.input).map_err(|_| "invalid_input")?.len() > 8192
    {
        return Err("invalid_installation");
    }
    Ok(())
}
fn private_file(path: &Path) -> Result<File> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("unsafe_state_path");
    }
    let mut options = OpenOptions::new();
    options.create(true).truncate(false).read(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path).map_err(|_| "state_unavailable")
}
/// Write the store to disk on a blocking thread. The file work is the slow
/// part; the async caller awaits it instead of holding the runtime thread.
async fn persist(dir: &Path, store: &Store) -> Result<()> {
    let bytes = serde_json::to_vec(store).map_err(|_| "state_invalid")?;
    if bytes.len() > MAX_STORE {
        return Err("state_capacity");
    }
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let target = dir.join("state.json");
        if std::fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("unsafe_state_path");
        }
        let mut tmp = tempfile::Builder::new()
            .prefix(".state.")
            .suffix(".tmp")
            .tempfile_in(&dir)
            .map_err(|_| "state_unavailable")?;
        tmp.write_all(&bytes)
            .and_then(|_| tmp.as_file().sync_all())
            .map_err(|_| "state_write_failed")?;
        tmp.persist(&target).map_err(|_| "state_write_failed")?;
        // Unix can sync the directory entry after rename. Windows does not expose
        // directory fsync through File::open; the file itself was synced above.
        #[cfg(unix)]
        File::open(dir).and_then(|f| f.sync_all()).map_err(|_| "state_write_failed")?;
        Ok(())
    })
    .await
    .map_err(|_| "state_write_failed")?
}
impl Host {
    pub async fn new(config: Config) -> Result<Arc<Self>> {
        if !config.listen.ip().is_loopback() {
            return Err("listen_must_be_loopback");
        }
        let token = SecretString::from(
            std::env::var(&config.api_token_env).map_err(|_| "missing_api_token")?,
        );
        if !(32..=8192).contains(&token.expose_secret().len()) {
            return Err("invalid_api_token");
        }
        assessments::validate_rules(&config.evidence_rules)?;
        let broker = Broker::new(config.connections.clone(), config.operations.clone()).await?;
        let dir = config.state_dir.clone();
        let (lock, stored) = tokio::task::spawn_blocking(move || {
            if !dir.exists() {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    builder.mode(0o700);
                }
                builder.create(&dir).map_err(|_| "state_unavailable")?;
            }
            let metadata = std::fs::symlink_metadata(&dir).map_err(|_| "state_unavailable")?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return Err("unsafe_state_path");
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if metadata.permissions().mode() & 0o077 != 0 {
                    return Err("state_directory_not_private");
                }
            }
            let lock = private_file(&dir.join("writer.lock"))?;
            lock.try_lock().map_err(|_| "state_locked")?;
            let path = dir.join("state.json");
            if !path.exists() {
                return Ok((lock, None));
            }
            let mut bytes = Vec::new();
            private_file(&path)?
                .take((MAX_STORE + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|_| "state_unavailable")?;
            if bytes.len() > MAX_STORE {
                return Err("state_capacity");
            }
            Ok((lock, Some(bytes)))
        })
        .await
        .map_err(|_| "state_unavailable")??;
        let mut store: Store = match stored {
            Some(bytes) => ipe_json::parse(&bytes).map_err(|_| "state_invalid")?,
            None => Store::default(),
        };
        if store.integrations.len() > 4 {
            return Err("state_capacity");
        }
        let mut adapters = HashMap::new();
        for (id, installed) in &mut store.integrations {
            if !name(id) {
                return Err("state_invalid");
            }
            validate(&installed.package, &broker)?;
            let adapter = ScriptAdapter::from_source(&installed.package.source, false)?;
            installed.digest = adapter.digest.clone();
            for run in &mut installed.runs {
                if run.status == "running" {
                    run.status = "interrupted".into();
                    run.error = Some("host_restarted".into());
                    run.finished_at = Some(now());
                }
            }
            // Migrate retained legacy outcomes once without changing observation times.
            installed.outcomes.migrate_legacy();
            if installed.outcomes.executions.is_empty()
                && installed.outcomes.legacy_untyped.is_empty()
            {
                for run in &installed.runs {
                    if run.status == "succeeded" {
                        installed.outcomes.apply(&run.records)?;
                    }
                }
            }
            // Restart does not replay missed intervals or refresh evidence.
            installed.next_due = now() + installed.package.interval_seconds;
            adapters.insert(id.clone(), adapter);
        }
        persist(&config.state_dir, &store).await?;
        Ok(Arc::new(Self {
            config,
            broker,
            token,
            store: Mutex::new(store),
            adapters: Mutex::new(adapters),
            workers: Mutex::new(JoinSet::new()),
            slots: Arc::new(Semaphore::new(2)),
            stopping: AtomicBool::new(false),
            _lock: lock,
        }))
    }
    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route(
                "/",
                get(|| async {
                    Html(include_str!("../../../../tools/integration-host/index.html"))
                }),
            )
            .route(
                "/assets/tokens.css",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                        include_str!("../../../../design/tokens.css"),
                    )
                }),
            )
            .route(
                "/assets/d3.v7.9.0.min.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../../../../tools/integration-host/vendor/d3.v7.9.0.min.js"),
                    )
                }),
            )
            .route(
                "/assets/trace-model.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../../../../tools/integration-host/trace-model.js"),
                    )
                }),
            )
            .route(
                "/assets/trace-view.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../../../../tools/integration-host/trace-view.js"),
                    )
                }),
            )
            .route(
                "/assets/trace-view.css",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                        include_str!("../../../../tools/integration-host/trace-view.css"),
                    )
                }),
            )
            .route(
                "/assets/governance-view.js",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                        include_str!("../../../../tools/integration-host/governance-view.js"),
                    )
                }),
            )
            .route(
                "/assets/governance-view.css",
                get(|| async {
                    (
                        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                        include_str!("../../../../tools/integration-host/governance-view.css"),
                    )
                }),
            )
            .route("/session", post(session))
            .route("/v1/host/session", post(refresh_session))
            .route("/v1/host/capabilities", get(capabilities))
            .route("/v1/host/record-schema", get(record_schema))
            .route("/v1/integrations", get(list))
            .route(
                "/v1/integrations/{id}",
                put(install)
                    .get(installation)
                    .patch(patch_integration)
                    .delete(delete_integration),
            )
            .route("/v1/policies", get(policy_list))
            .route("/v1/policies/fetch", get(policy_fetch))
            .route("/v1/policies/{id}", put(policy_upsert).get(policy_detail).delete(policy_delete))
            .route("/v1/policies/{id}/revisions/{revision}", get(policy_immutable_revision))
            .route("/v1/policies/{id}/ack", post(policy_ack))
            .route("/v1/policies/{id}/revoke", post(policy_revoke))
            .route("/v1/test-policies/{id}", put(test_policy_upsert))
            .route("/v1/proposals", get(proposal_list).post(proposal_create))
            .route("/v1/proposals/{id}", get(proposal_detail))
            .route("/v1/proposals/{id}/dry-run", post(proposal_dry_run))
            .route("/v1/proposals/{id}/approve", post(proposal_approve))
            .route("/v1/proposals/{id}/reject", post(proposal_reject))
            .route("/v1/proposals/{id}/release", post(proposal_release))
            .route("/v1/proposals/{id}/publish", post(proposal_publish))
            .route("/v1/integrations/{id}/runs", post(start).get(history))
            .route("/v1/integrations/{id}/records", get(records))
            .route("/v1/integrations/{id}/outcomes", get(outcome_archive))
            .route("/v1/integrations/{id}/coverage", get(collection_coverage))
            .route("/v1/integrations/{id}/revisions", get(revision_list))
            .route("/v1/integrations/{id}/catalog", get(review_catalog))
            .route("/v1/integrations/{id}/explanations", get(operation_explanations))
            .route("/v1/integrations/{id}/assessments", post(assess_operation))
            .route("/v2/integrations/{id}/operations", get(domain_operations))
            .route(
                "/v2/integrations/{id}/runs/{run_id}/coverage-explanation",
                get(coverage_explanation),
            )
            .route("/v2/integrations/{id}/assessments", post(assess_operation_v2))
            .route("/v1/integrations/{id}/revisions/{revision}", get(revision_detail))
            .route("/v1/integrations/{id}/revisions/{revision}/accept", post(revision_accept))
            .route("/v1/integrations/{id}/revisions/{revision}/restore", post(revision_restore))
            .nest_service(
                "/mcp",
                Router::new()
                    .fallback_service(mcp::service(self.clone()))
                    .layer(axum::middleware::from_fn_with_state(self.clone(), authorize_mcp)),
            )
            .layer(DefaultBodyLimit::max(160 * 1024))
            .with_state(self.clone())
    }
    fn monitor_cookie(&self) -> String {
        digest(format!("ipe-monitor:{}", self.token.expose_secret()).as_bytes())
            .trim_start_matches("sha256:")
            .to_owned()
    }
    fn local_origin(&self, headers: &HeaderMap) -> bool {
        let expected = self.config.listen.to_string();
        headers.get("host").and_then(|v| v.to_str().ok()) == Some(expected.as_str())
            && headers
                .get("origin")
                .is_none_or(|v| v.to_str().ok() == Some(format!("http://{expected}").as_str()))
    }
    fn authorize(&self, headers: &HeaderMap) -> std::result::Result<(), ApiError> {
        let provided = headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .unwrap_or("");
        let cookie = headers
            .get("cookie")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| {
                cookie::Cookie::split_parse(v)
                    .flatten()
                    .find(|c| c.name() == "ipe_monitor")
                    .map(|c| c.value().to_owned())
            })
            .unwrap_or_default();
        let monitor = headers.get("x-ipe-monitor").is_some_and(|v| v == "1")
            && self.local_origin(headers)
            && bool::from(cookie.as_bytes().ct_eq(self.monitor_cookie().as_bytes()));
        if !monitor && !bool::from(provided.as_bytes().ct_eq(self.token.expose_secret().as_bytes()))
        {
            return Err(error(StatusCode::UNAUTHORIZED, "unauthorized"));
        }
        Ok(())
    }
    async fn install(&self, id: &str, package: Installation) -> Result<String> {
        if !name(id) {
            return Err("invalid_integration_id");
        }
        validate(&package, &self.broker)?;
        if package.output_kinds.iter().any(|kind| kind == "contract") {
            return Err("legacy_contract_output_not_supported");
        }
        let source = package.source.clone();
        let adapter =
            tokio::task::spawn_blocking(move || ScriptAdapter::from_source(&source, false))
                .await
                .map_err(|_| "script_failed")??;
        let mut store = self.store.lock().await;
        if store
            .integrations
            .get(id)
            .is_some_and(|i| i.runs.iter().any(|r| r.status == "running"))
        {
            return Err("integration_busy");
        }
        if !store.integrations.contains_key(id) && store.integrations.len() >= 4 {
            return Err("installation_limit");
        }
        let prior = store.clone();
        let digest = adapter.digest.clone();
        let old = store.integrations.remove(id);
        store.integrations.insert(
            id.into(),
            Installed {
                next_due: now() + package.interval_seconds,
                package,
                digest: digest.clone(),
                current: old.as_ref().map_or_else(Vec::new, |i| i.current.clone()),
                outcomes: old
                    .as_ref()
                    .map_or_else(outcomes::Archive::default, |i| i.outcomes.clone()),
                revisions: old
                    .as_ref()
                    .map_or_else(revisions::Archive::default, |i| i.revisions.clone()),
                runs: old.map_or_else(Vec::new, |i| i.runs),
            },
        );
        if let Err(code) = persist(&self.config.state_dir, &store).await {
            *store = prior;
            return Err(code);
        }
        // Hold the state lock until the executable matches the durable installation.
        self.adapters.lock().await.insert(id.into(), adapter);
        Ok(digest)
    }
    async fn start(self: &Arc<Self>, id: &str, trigger: &str) -> Result<u64> {
        if self.stopping.load(Ordering::SeqCst) {
            return Err("host_stopping");
        }
        let permit = self.slots.clone().try_acquire_owned().map_err(|_| "host_busy")?;
        let mut store = self.store.lock().await;
        let installed = store.integrations.get(id).ok_or("integration_unavailable")?;
        if installed.runs.iter().any(|r| r.status == "running") {
            return Err("integration_busy");
        }
        let package = installed.package.clone();
        let adapter =
            self.adapters.lock().await.get(id).cloned().ok_or("integration_unavailable")?;
        let prior = store.clone();
        store.next_run = store.next_run.checked_add(1).ok_or("run_id_exhausted")?;
        let run_id = store.next_run;
        let installed = store.integrations.get_mut(id).ok_or("integration_unavailable")?;
        installed.next_due = now() + package.interval_seconds;
        if installed.runs.len() >= HISTORY {
            installed.runs.remove(0);
        }
        installed.runs.push(Run {
            id: run_id,
            trigger: trigger.into(),
            status: "running".into(),
            started_at: now(),
            finished_at: None,
            elapsed_ms: 0,
            adapter_digest: adapter.digest.clone(),
            steps: 0,
            metrics: Metrics::default(),
            error: None,
            records: Vec::new(),
            evidence: Vec::new(),
            summary: Value::Null,
            coverage: Vec::new(),
            progress: Vec::new(),
            trace: Some(RunTrace::new()),
        });
        if let Err(code) = persist(&self.config.state_dir, &store).await {
            *store = prior;
            return Err(code);
        }
        let host = self.clone();
        let id = id.to_owned();
        drop(store);
        let mut workers = self.workers.lock().await;
        if self.stopping.load(Ordering::SeqCst) {
            return Err("host_stopping");
        }
        workers.spawn(async move {
            let _permit = permit;
            let begin = Instant::now();
            let mut metrics = Metrics::default();
            let mut count = 0;
            let result = tokio::time::timeout(
                Duration::from_secs(180),
                host.execute(&id, run_id, &package, &adapter, &mut metrics, &mut count),
            )
            .await
            .unwrap_or(Err("run_deadline"));
            host.finish(&id, run_id, result, metrics, count, begin.elapsed().as_millis() as u64)
                .await;
        });
        Ok(run_id)
    }
    async fn execute(
        &self,
        id: &str,
        run_id: u64,
        package: &Installation,
        adapter: &ScriptAdapter,
        metrics: &mut Metrics,
        count: &mut usize,
    ) -> Result<(Value, Vec<Record>, Vec<Value>)> {
        let context = json!({"integration_id":id,"run_id":run_id,"observed_at":now(),"input":package.input,"sdk_version":crate::script::SDK_VERSION,"operations":package.operations,
            "capabilities": self.broker.operations.values().filter(|op|package.operations.contains(&op.name)).map(|op|json!({"name":op.name,"parameters":op.parameters,"decoder":op.decoder})).collect::<Vec<_>>(),
            "limits":{"steps":128,"observations":256,"requests_per_step":8,"observations_per_step":16}});
        let mut state = Value::Null;
        let mut responses = json!([]);
        let mut observations = Vec::new();
        let mut receipts = HashSet::new();
        let mut evidence: Vec<Value> = Vec::new();
        let mut ids = HashSet::new();
        let mut output_bytes = 0;
        for step in 1..=128 {
            if self.stopping.load(Ordering::SeqCst) {
                return Err("host_stopping");
            }
            *count = step;
            let result = adapter.step(context.clone(), responses, state).await?;
            if let Some(progress) = &result.progress {
                if let Some(run) = self
                    .store
                    .lock()
                    .await
                    .integrations
                    .get_mut(id)
                    .and_then(|i| i.runs.iter_mut().find(|r| r.id == run_id))
                {
                    run.progress.push(json!({"step":step,"observed_at":now(),"reported":progress}));
                }
            }
            state = result.state;
            for observation in result.observations {
                #[derive(Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Wire {
                    model: model::Model,
                    data: Value,
                    receipts: Vec<String>,
                }
                let record: Wire =
                    serde_json::from_value(observation).map_err(|_| "invalid_observation")?;
                let kind = record.model.kind().to_owned();
                if !package.output_kinds.contains(&kind)
                    || record.receipts.is_empty()
                    || record.receipts.len() > 8
                    || record.receipts.iter().any(|r| !receipts.contains(r))
                {
                    return Err("observation_not_permitted");
                }
                record.model.validate()?;
                let key = record.model.key();
                if observations.iter().any(|r: &Record| r.kind == kind && r.key == key) {
                    return Err("duplicate_model_identity");
                }
                if observations.len() >= 256 {
                    return Err("observation_limit");
                }
                output_bytes += serde_json::to_vec(&json!([record.model, record.data]))
                    .map_err(|_| "invalid_observation")?
                    .len();
                if output_bytes > MAX_RUN_BYTES {
                    return Err("observation_byte_limit");
                }
                let observed_at = evidence
                    .iter()
                    .filter(|e| record.receipts.iter().any(|r| e["receipt"] == *r))
                    .filter_map(|e| e["observed_at"].as_u64())
                    .min()
                    .ok_or("observation_time_missing")?;
                let expires_at = match &record.model.entity {
                    model::Entity::Governance { record: governance }
                        if governance.is_temporal() =>
                    {
                        let native_limit = observed_at + package.fact_ttl_seconds;
                        Some(
                            governance
                                .valid_until()
                                .map_or(native_limit, |limit| limit.min(native_limit)),
                        )
                    },
                    _ => (["fact", "association"].contains(&kind.as_str()))
                        .then(|| observed_at + package.fact_ttl_seconds),
                };
                let record = Record {
                    revision_id: record.model.revision(&adapter.digest)?,
                    model: Some(record.model),
                    kind: kind.clone(),
                    key,
                    data: record.data,
                    source_evidence: evidence
                        .iter()
                        .filter(|e: &&Value| record.receipts.iter().any(|r| e["receipt"] == *r))
                        .cloned()
                        .collect(),
                    receipts: record.receipts,
                    observed_at,
                    expires_at,
                    run_id,
                    adapter_digest: adapter.digest.clone(),
                };
                if let Some(run) = self
                    .store
                    .lock()
                    .await
                    .integrations
                    .get_mut(id)
                    .and_then(|i| i.runs.iter_mut().find(|r| r.id == run_id))
                {
                    if let Some(trace) = &mut run.trace {
                        trace.record(step, &record);
                    }
                    run.steps = step;
                }
                observations.push(record);
            }
            if let Some(output) = result.outputs {
                model::validate_graph(&observations)?;
                coverage::verify(&output, &observations, &evidence)?;
                return Ok((output, observations, evidence));
            }
            // Validate the whole batch before any I/O; SDK checks are not grants.
            for request in &result.requests {
                if !package.operations.contains(&request.operation)
                    || !ids.insert(request.id.clone())
                {
                    return Err("operation_not_permitted");
                }
                self.broker.validate(&request.operation, &request.params)?;
            }
            let mut next = Vec::new();
            for request in result.requests {
                evidence.push(json!({"step":step,"request_id":request.id,"operation":request.operation,"parameters":request.params,"started_at":now(),"status":"pending"}));
                if let Some(run) = self
                    .store
                    .lock()
                    .await
                    .integrations
                    .get_mut(id)
                    .and_then(|i| i.runs.iter_mut().find(|r| r.id == run_id))
                {
                    run.evidence = evidence.clone();
                }
                match self.broker.read(&request.operation, &request.params, metrics).await {
                    Ok(data) => {
                        let receipt = digest(
                            serde_json::to_string(&json!([
                                id,
                                run_id,
                                adapter.digest,
                                request.id,
                                request.operation,
                                request.params,
                                data
                            ]))
                            .map_err(|_| "receipt_failed")?
                            .as_bytes(),
                        );
                        if let Some(read) = evidence.last_mut() {
                            read["receipt"] = json!(receipt);
                            read["status"] = json!("observed");
                            read["source_digest"] = data["source_digest"].clone();
                            read["observed_at"] = json!(now());
                            read["truncated"] = data["truncated"].clone();
                            read["pagination"] = data["pagination"].clone();
                            read["snapshot_source"] = data["snapshot_source"].clone();
                        }
                        receipts.insert(receipt.clone());
                        next.push(json!({"id":request.id,"operation":request.operation,"receipt":receipt,"data":data["records"],"source_digest":data["source_digest"],"truncated":data["truncated"],"pagination":data["pagination"],"snapshot_source":data["snapshot_source"]}));
                    },
                    Err(code) => {
                        if let Some(read) = evidence.last_mut() {
                            read["status"] = json!("unavailable");
                            read["code"] = json!(code);
                            read["observed_at"] = json!(now());
                        }
                        next.push(
                            json!({"id":request.id,"operation":request.operation,"code":code}),
                        );
                    },
                }
            }
            responses = Value::Array(next);
            if serde_json::to_vec(&responses).map_err(|_| "response_failed")?.len() > 64 * 1024 {
                return Err("response_batch_limit");
            }
            if let Some(run) = self
                .store
                .lock()
                .await
                .integrations
                .get_mut(id)
                .and_then(|i| i.runs.iter_mut().find(|r| r.id == run_id))
            {
                run.evidence = evidence.clone();
                run.steps = step;
                run.metrics = metrics.clone();
            }
        }
        Err("run_step_limit")
    }
    async fn finish(
        &self,
        id: &str,
        run_id: u64,
        result: Result<(Value, Vec<Record>, Vec<Value>)>,
        metrics: Metrics,
        steps: usize,
        elapsed_ms: u64,
    ) {
        let mut store = self.store.lock().await;
        let prior = store.clone();
        if let Some(installed) = store.integrations.get_mut(id) {
            let mut terminal = result;
            let mut scopes = Vec::new();
            let mut next_current = None;
            if let Ok((summary, records, evidence)) = &terminal {
                match coverage::verify(summary, records, evidence).and_then(|verified| {
                    let next = coverage::reconcile(&installed.current, records, &verified)?;
                    scopes = verified;
                    Ok(next)
                }) {
                    Ok(next) => next_current = Some(next),
                    Err(code) => terminal = Err(code),
                }
            }
            if let (Ok((_, records, _)), Some(next)) = (&terminal, next_current) {
                // Commit all three catalogs together; capacity errors cannot publish a partial capture.
                let mut archive = installed.outcomes.clone();
                let mut revisions = installed.revisions.clone();
                let operations = installed
                    .package
                    .operations
                    .iter()
                    .filter_map(|name| self.broker.operations.get(name))
                    .collect::<Vec<_>>();
                let update = serde_json::to_vec(&operations)
                    .map_err(|_| "revision_invalid")
                    .and_then(|bytes| {
                        revisions.capture(
                            &installed.package,
                            &digest(&bytes),
                            &next,
                            &scopes,
                            run_id,
                            now(),
                        )?;
                        archive.apply(records)
                    });
                match update {
                    Ok(()) => {
                        installed.current = next;
                        installed.outcomes = archive;
                        installed.revisions = revisions;
                    },
                    Err(code) => terminal = Err(code),
                }
            }
            if let Some(run) = installed.runs.iter_mut().find(|r| r.id == run_id) {
                run.finished_at = Some(now());
                run.elapsed_ms = elapsed_ms;
                run.metrics = metrics;
                run.steps = steps;
                match terminal {
                    Ok((summary, records, evidence)) => {
                        run.status = "succeeded".into();
                        run.coverage = scopes;
                        run.summary = summary;
                        run.records = records;
                        run.evidence = evidence;
                    },
                    Err(code) => {
                        run.status = "failed".into();
                        run.error = Some(code.into());
                    },
                }
            }
        }
        if let Err(code) = persist(&self.config.state_dir, &store).await {
            *store = prior;
            if let Some(run) = store
                .integrations
                .get_mut(id)
                .and_then(|i| i.runs.iter_mut().find(|r| r.id == run_id))
            {
                run.status = "failed".into();
                run.error = Some(code.into());
                run.finished_at = Some(now());
            }
        }
    }
    pub async fn scheduler(self: Arc<Self>) {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            if self.stopping.load(Ordering::SeqCst) {
                break;
            }
            let due: Vec<_> = self
                .store
                .lock()
                .await
                .integrations
                .iter()
                .filter(|(_, i)| i.package.enabled && i.next_due <= now())
                .map(|(id, _)| id.clone())
                .collect();
            for id in due {
                let _ = self.start(&id, "schedule").await;
            }
            let mut workers = self.workers.lock().await;
            while workers.try_join_next().is_some() {}
        }
    }
    pub async fn stop(&self) {
        self.stopping.store(true, Ordering::SeqCst);
        let mut workers = self.workers.lock().await;
        // Native calls time out in eight seconds; the guest is bounded to 100 ms.
        if tokio::time::timeout(Duration::from_secs(12), async {
            while workers.join_next().await.is_some() {}
        })
        .await
        .is_err()
        {
            workers.abort_all();
            while workers.join_next().await.is_some() {}
        }
        let mut store = self.store.lock().await;
        for installed in store.integrations.values_mut() {
            for run in &mut installed.runs {
                if run.status == "running" {
                    run.status = "interrupted".into();
                    run.error = Some("host_stopped".into());
                    run.finished_at = Some(now());
                }
            }
        }
        let _ = persist(&self.config.state_dir, &store).await;
    }
}
#[derive(Deserialize)]
struct SessionLogin {
    token: String,
}
async fn session(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    Form(login): Form<SessionLogin>,
) -> std::result::Result<(StatusCode, HeaderMap), ApiError> {
    // A private local launcher submits the token in the body, never in a URL.
    if headers.get("host").and_then(|v| v.to_str().ok())
        != Some(host.config.listen.to_string().as_str())
        || !bool::from(login.token.as_bytes().ct_eq(host.token.expose_secret().as_bytes()))
    {
        return Err(error(StatusCode::UNAUTHORIZED, "unauthorized"));
    }
    let mut response = session_headers(&host)?;
    response.insert("location", axum::http::HeaderValue::from_static("/"));
    Ok((StatusCode::SEE_OTHER, response))
}
fn session_headers(host: &Host) -> std::result::Result<HeaderMap, ApiError> {
    let mut response = HeaderMap::new();
    let current = cookie::Cookie::build(("ipe_monitor", host.monitor_cookie()))
        .http_only(true)
        .same_site(cookie::SameSite::Strict)
        .path("/")
        .max_age(cookie::time::Duration::seconds(28800))
        .build();
    let legacy = cookie::Cookie::build(("ipe_monitor", ""))
        .http_only(true)
        .same_site(cookie::SameSite::Strict)
        .path("/v1/")
        .max_age(cookie::time::Duration::ZERO)
        .build();
    response.insert(
        "set-cookie",
        current
            .to_string()
            .parse()
            .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "session_failed"))?,
    );
    response.append(
        "set-cookie",
        legacy
            .to_string()
            .parse()
            .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "session_failed"))?,
    );
    response.insert("cache-control", axum::http::HeaderValue::from_static("no-store"));
    response.insert("referrer-policy", axum::http::HeaderValue::from_static("no-referrer"));
    Ok(response)
}
async fn refresh_session(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> std::result::Result<(HeaderMap, Json<Value>), ApiError> {
    // The old /v1/ cookie reaches this route. Preserve all monitor origin checks.
    host.authorize(&headers)?;
    Ok((session_headers(&host)?, Json(json!({"connected":true}))))
}
async fn installation(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    Ok(Json(
        json!({"id":id,"adapter_digest":installed.digest,"package":installed.package}),
    ))
}
async fn record_schema(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    Ok(Json(
        json!({"schema_version":model::VERSION,"supported_schema_versions":[1,2],"model":rmcp::schemars::schema_for!(model::Model),"validation":"Native validation also checks identity consistency, claim authority, grants, receipts, duplicate keys, and bounded work"}),
    ))
}
async fn capabilities(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    Ok(Json(
        json!({"host":"local_installations_v1","sdk_version":crate::script::SDK_VERSION,"operations":host.broker.operations.values().map(|op|json!({"name":op.name,"parameters":op.parameters,"decoder":op.decoder})).collect::<Vec<_>>(),"output_kinds":model::KINDS,"record_schema_version":model::VERSION,"supported_record_schema_versions":[1,2],"history_runs":HISTORY,"durable":true,"publication":false}),
    ))
}
async fn install(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let package = ipe_json::parse(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_installation"))?;
    let digest = host.install(&id, package).await.map_err(|code| {
        error(
            if code == "integration_busy" { StatusCode::CONFLICT } else { StatusCode::BAD_REQUEST },
            code,
        )
    })?;
    Ok(Json(json!({"id":id,"adapter_digest":digest,"installed":true})))
}
async fn start(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<(StatusCode, Json<Value>), ApiError> {
    host.authorize(&headers)?;
    let run = host
        .start(&id, "manual")
        .await
        .map_err(|code| error(StatusCode::CONFLICT, code))?;
    Ok((StatusCode::ACCEPTED, Json(json!({"run_id":run}))))
}
async fn list(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    Ok(Json(
        json!({"integrations":store.integrations.iter().map(|(id,i)|json!({"id":id,"adapter_digest":i.digest,"enabled":i.package.enabled,"interval_seconds":i.package.interval_seconds,"next_due":i.next_due,"current_records":i.current.len(),"expired_facts":i.current.iter().filter(|r|r.kind=="fact"&&r.expires_at.is_some_and(|t|t<=now())).count(),"expired_associations":i.current.iter().filter(|r|r.kind=="association"&&r.expires_at.is_some_and(|t|t<=now())).count(),"latest_run":i.runs.last().map(|r|json!({"id":r.id,"status":r.status,"elapsed_ms":r.elapsed_ms,"error":r.error,"metrics":r.metrics,"steps":r.steps}))})).collect::<Vec<_>>()}),
    ))
}
async fn history(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    Ok(Json(
        json!({"integration_id":id,"runs":installed.runs,"external_outcomes":installed.outcomes.executions.values().map(|e| &e.latest).collect::<Vec<_>>(),"retention_runs":HISTORY,"outcome_retention":"independent archive; export via /outcomes","legacy_untyped_outcomes":installed.outcomes.legacy_untyped.len(),"outcome_capacity":outcomes::EXECUTION_LIMIT,"deduplication":"one execution per outcome key; changed payloads retained separately"}),
    ))
}
async fn outcome_archive(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    Ok(Json(
        json!({"schema":"ipe.integration.outcome-archive.v1","integration_id":id,"executions":installed.outcomes.executions,"legacy_untyped":installed.outcomes.legacy_untyped,"capacity":outcomes::EXECUTION_LIMIT,"overflow":"reject new capture atomically; existing executions remain available for export"}),
    ))
}
async fn assess_operation(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    if bytes.len() > 16 * 1024 {
        return Err(error(StatusCode::BAD_REQUEST, "assessment_too_large"));
    }
    let request: assessments::Request = ipe_json::parse(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_assessment"))?;
    let store = host.store.lock().await;
    assessments::assess(&id, &request, &store, &host.config.evidence_rules, now())
        .map(Json)
        .map_err(|code| error(StatusCode::BAD_REQUEST, code))
}
async fn domain_operations(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    Ok(Json(domain::operations(installed)))
}
async fn coverage_explanation(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath((id, run_id)): ApiPath<(String, String)>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let run_id = run_id
        .parse::<u64>()
        .ok()
        .filter(|id| *id > 0)
        .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_run_id"))?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    let run = installed
        .runs
        .iter()
        .find(|run| run.id == run_id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "run_unavailable"))?;
    Ok(Json(coverage_explanations::project(run, now())))
}
async fn assess_operation_v2(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    if bytes.len() > 16 * 1024 {
        return Err(error(StatusCode::BAD_REQUEST, "assessment_too_large"));
    }
    let request: assessments::RequestV2 = ipe_json::parse(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_assessment"))?;
    let store = host.store.lock().await;
    assessments::assess_v2(&id, &request, &store, &host.config.evidence_rules, now())
        .map(Json)
        .map_err(|code| error(StatusCode::BAD_REQUEST, code))
}
async fn operation_explanations(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    let mut projection = explanations::project(installed, now());
    projection["evidence_rules"] = json!(host
        .config
        .evidence_rules
        .iter()
        .filter(|r| r.consumer == id)
        .collect::<Vec<_>>());
    Ok(Json(projection))
}
async fn review_catalog(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    Ok(Json(
        json!({"schema":"ipe.integration.review-catalog.v1","accepted":installed.revisions.accepted,
        "records":installed.revisions.catalog(&installed.current).iter().filter(|r| revisions::is_review_record(r)).collect::<Vec<_>>(),
        "facts":installed.current.iter().filter(|r|r.kind=="fact").map(|r|json!({"record":r,"expired":r.expires_at.is_none_or(|t|t<=now())})).collect::<Vec<_>>(),
        "associations":installed.current.iter().filter(|r|r.kind=="association").map(|r|json!({"record":r,"expired":r.expires_at.is_none_or(|t|t<=now())})).collect::<Vec<_>>(),
        "publication":false}),
    ))
}
async fn revision_list(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    let archive = &installed.revisions;
    let accepted = archive.accepted.as_ref().and_then(|id| archive.get(id).ok());
    let operations = installed
        .package
        .operations
        .iter()
        .filter_map(|name| host.broker.operations.get(name))
        .collect::<Vec<_>>();
    let native_digest = digest(
        &serde_json::to_vec(&operations)
            .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "revision_invalid"))?,
    );
    Ok(Json(
        json!({"schema":"ipe.integration.revisions.v1","candidate":archive.candidate,"accepted":archive.accepted,
        "revisions":archive.revisions.iter().map(|r|json!({"id":r.id,"created_at":r.created_at,"run_id":r.run_id,"records":r.records.len(),"accepted_at":archive.accepted_at.get(&r.id)})).collect::<Vec<_>>(),
        "diff":revisions::diff(accepted.map_or(&[],|r|r.records.as_slice()),&installed.current),
        "collection_context_changed":accepted.is_some_and(|r| serde_json::to_value(&r.package).ok()!=serde_json::to_value(&installed.package).ok() || r.sdk_version!=crate::script::SDK_VERSION || r.native_operations_digest!=native_digest),
        "capacity":revisions::LIMIT,"publication":false,"scope":"Acceptance selects a local review catalog. It does not activate policy, change collector code, or renew facts."}),
    ))
}
async fn revision_detail(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath((id, revision)): ApiPath<(String, String)>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    let revision = installed
        .revisions
        .get(&revision)
        .map_err(|e| error(StatusCode::NOT_FOUND, e))?;
    Ok(Json(
        json!({"schema":"ipe.integration.revision.v1","revision":revision,"publication":false}),
    ))
}
async fn select_revision(
    host: Arc<Host>,
    headers: HeaderMap,
    id: String,
    revision: String,
    restore: bool,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let installed = store
        .integrations
        .get_mut(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    if installed.runs.iter().any(|r| r.status == "running") {
        return Err(error(StatusCode::CONFLICT, "integration_busy"));
    }
    installed
        .revisions
        .select(&revision, restore, now())
        .map_err(|e| error(StatusCode::BAD_REQUEST, e))?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"accepted":revision,"restored":restore,"publication":false})))
}
async fn revision_accept(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath((id, revision)): ApiPath<(String, String)>,
) -> std::result::Result<Json<Value>, ApiError> {
    select_revision(host, headers, id, revision, false).await
}
async fn revision_restore(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath((id, revision)): ApiPath<(String, String)>,
) -> std::result::Result<Json<Value>, ApiError> {
    select_revision(host, headers, id, revision, true).await
}
async fn collection_coverage(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    let latest = installed.runs.last();
    Ok(Json(json!({
        "schema":"ipe.integration.collection-coverage.v1", "integration_id":id,
        "latest_run":latest.map(|r| json!({"id":r.id,"status":r.status,"error":r.error,"reads":r.evidence,"complete_declaration_scopes":r.coverage})),
        "retained_constraints":installed.current.iter().filter(|r|r.kind=="constraint").map(|r|json!({"key":r.key,"scope":r.model.as_ref().map(|m| &m.scope),"observed_at":r.observed_at,"run_id":r.run_id,"observed_in_latest_run":latest.is_some_and(|run|run.status=="succeeded" && run.id==r.run_id)})).collect::<Vec<_>>(),
        "semantics":"Complete declaration scopes authorize absence removal only for that source and kind. They do not prove effective external policy coverage. Other captures are upsert-only.",
        "publication":false
    })))
}
async fn records(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    Ok(Json(
        json!({"integration_id":id,"as_of":now(),"records":installed.current.iter().map(|r|json!({"record":r,"expired":r.expires_at.is_some_and(|t|t<=now())})).collect::<Vec<_>>(),"publication":false}),
    ))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InstallationPatch {
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    operations: Option<Vec<String>>,
    #[serde(default)]
    input: Option<Value>,
    #[serde(default)]
    interval_seconds: Option<u64>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    fact_ttl_seconds: Option<u64>,
    #[serde(default)]
    output_kinds: Option<Vec<String>>,
}

async fn patch_integration(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let patch: InstallationPatch =
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_patch"))?;
    let current = {
        let store = host.store.lock().await;
        store
            .integrations
            .get(&id)
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?
            .package
            .clone()
    };
    let merged = Installation {
        source: patch.source.unwrap_or(current.source),
        operations: patch.operations.unwrap_or(current.operations),
        input: patch.input.unwrap_or(current.input),
        interval_seconds: patch.interval_seconds.unwrap_or(current.interval_seconds),
        enabled: patch.enabled.unwrap_or(current.enabled),
        fact_ttl_seconds: patch.fact_ttl_seconds.unwrap_or(current.fact_ttl_seconds),
        output_kinds: patch.output_kinds.unwrap_or(current.output_kinds),
    };
    let digest = host.install(&id, merged).await.map_err(|code| {
        let status = match code {
            "integration_busy" => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        error(status, code)
    })?;
    Ok(Json(json!({"integration_id": id, "adapter_digest": digest, "updated": true})))
}

async fn delete_integration(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let mut store = host.store.lock().await;
    let installed = store
        .integrations
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "integration_unavailable"))?;
    if installed.runs.iter().any(|r| r.status == "running") {
        return Err(error(StatusCode::CONFLICT, "integration_busy"));
    }
    let prior = store.clone();
    store.integrations.remove(&id);
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    host.adapters.lock().await.remove(&id);
    Ok(Json(json!({"integration_id": id, "deleted": true})))
}

async fn policy_list(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let policies: Vec<Value> = store
        .control_plane
        .policies
        .values()
        .map(|p| {
            json!({
                "id": p.id,
                "revision": p.revision,
                "updated_at": p.updated_at,
                "title": p.document.title,
                "document_digest": p.document_digest,
                "published_revision": p.published_revision,
                "is_test_policy": p.is_test_policy,
                "targeting": p.targeting,
                "replication_status": p.replication_status,
                "node_acks": p.node_acks,
                "unsupported_sections": p.document.unsupported_section_ids(),
            })
        })
        .collect();
    Ok(Json(json!({"policies": policies})))
}

async fn policy_upsert(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    if !name(&id) {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_policy_id"));
    }
    let doc: proposals::PolicyDocumentDraft = ipe_json::parse(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_policy_document"))?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let authored = store
        .control_plane
        .upsert_policy(&id, doc, now())
        .map_err(|code| error(StatusCode::BAD_REQUEST, code))?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"policy": authored})))
}

async fn policy_detail(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let policy = store
        .control_plane
        .policies
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "policy_unavailable"))?;
    Ok(Json(json!({"policy": policy})))
}

async fn policy_delete(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    store.control_plane.delete_policy(&id).map_err(|code| {
        let status = match code {
            "policy_unavailable" => StatusCode::NOT_FOUND,
            "policy_published" => StatusCode::CONFLICT,
            _ => StatusCode::BAD_REQUEST,
        };
        error(status, code)
    })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"policy_id": id, "deleted": true})))
}

async fn proposal_list(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let items: Vec<&proposals::ChangeProposal> = store.control_plane.proposals.values().collect();
    Ok(Json(json!({"proposals": items})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProposalRequest {
    policy_id: String,
    base_revision: u64,
    author: String,
    rationale: String,
    candidate: proposals::PolicyDocumentDraft,
    #[serde(default)]
    submit: bool,
}

async fn proposal_create(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    bytes: axum::body::Bytes,
) -> std::result::Result<(StatusCode, Json<Value>), ApiError> {
    host.authorize(&headers)?;
    let req: CreateProposalRequest =
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_proposal"))?;
    if !name(&req.policy_id) {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_policy_id"));
    }
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let proposal = store
        .control_plane
        .create_proposal(
            proposals::NewProposal {
                policy_id: req.policy_id,
                base_revision: req.base_revision,
                author: req.author,
                rationale: req.rationale,
                candidate: req.candidate,
                submit: req.submit,
            },
            now(),
        )
        .map_err(|code| {
            let status = if code == "stale_base_revision" {
                StatusCode::CONFLICT
            } else {
                StatusCode::BAD_REQUEST
            };
            error(status, code)
        })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok((StatusCode::CREATED, Json(json!({"proposal": proposal}))))
}

async fn proposal_detail(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let proposal = store
        .control_plane
        .proposals
        .get(&id)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "proposal_unavailable"))?;
    Ok(Json(json!({"proposal": proposal})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewRequest {
    reviewer: String,
    #[serde(default)]
    comment: String,
}

async fn proposal_approve(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let req: ReviewRequest =
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_review"))?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let proposal = store
        .control_plane
        .decide_proposal(&id, true, req.reviewer, req.comment, now())
        .map_err(|code| {
            let status = match code {
                "proposal_unavailable" => StatusCode::NOT_FOUND,
                "proposal_not_reviewable" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            error(status, code)
        })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"proposal": proposal})))
}

async fn proposal_reject(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let req: ReviewRequest =
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_review"))?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let proposal = store
        .control_plane
        .decide_proposal(&id, false, req.reviewer, req.comment, now())
        .map_err(|code| {
            let status = match code {
                "proposal_unavailable" => StatusCode::NOT_FOUND,
                "proposal_not_reviewable" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            error(status, code)
        })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"proposal": proposal})))
}

fn validate_data_plane_url(raw: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(raw).map_err(|_| "invalid_target_url")?;
    let is_loopback = url
        .host_str()
        .is_some_and(|h| h == "127.0.0.1" || h == "localhost" || h == "[::1]");
    if url.scheme() == "https" || (url.scheme() == "http" && is_loopback) {
        Ok(url)
    } else {
        Err("unsafe_target_url")
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DryRunRequest {
    #[serde(default)]
    data_plane_url: Option<String>,
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    bearer_token_env: Option<String>,
    #[serde(default)]
    input: Option<Value>,
}

async fn proposal_dry_run(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let req: DryRunRequest = if bytes.is_empty() {
        DryRunRequest {
            data_plane_url: None,
            tenant: None,
            environment: None,
            bearer_token_env: None,
            input: None,
        }
    } else {
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_dry_run"))?
    };

    let candidate = {
        let store = host.store.lock().await;
        store
            .control_plane
            .proposals
            .get(&id)
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "proposal_unavailable"))?
            .candidate
            .clone()
    };

    let unsupported = candidate.unsupported_section_ids();
    let (mode, dp_response, ok) = if let Some(base_url) = req.data_plane_url {
        let base = validate_data_plane_url(&base_url)
            .map_err(|code| error(StatusCode::BAD_REQUEST, code))?;
        let tenant = req
            .tenant
            .filter(|s| name(s))
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_scope"))?;
        let environment = req
            .environment
            .filter(|s| name(s))
            .ok_or_else(|| error(StatusCode::BAD_REQUEST, "invalid_scope"))?;
        let endpoint = base
            .join(&format!("/v1/scopes/{tenant}/{environment}/policies/test"))
            .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_target_url"))?;
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "http_client_failed"))?;
        let body_bytes = serde_json::to_vec(&json!({
            "document": candidate,
            "input": req.input.unwrap_or_else(|| json!({})),
        }))
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "encode_failed"))?;
        let mut request = client
            .post(endpoint)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body_bytes);
        if let Some(env_name) = req.bearer_token_env {
            let token = std::env::var(&env_name)
                .map_err(|_| error(StatusCode::BAD_REQUEST, "missing_target_token"))?;
            request = request.bearer_auth(token);
        }
        let resp = request
            .send()
            .await
            .map_err(|_| error(StatusCode::BAD_GATEWAY, "data_plane_unreachable"))?;
        let ok = resp.status().is_success();
        let body: Value = resp
            .bytes()
            .await
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_else(|| json!({}));
        ("data_plane_test".to_owned(), Some(body), ok)
    } else {
        ("local_validation".to_owned(), None, true)
    };

    let report = proposals::DryRunReport {
        run_at: now(),
        mode,
        unsupported_sections: unsupported,
        data_plane_response: dp_response,
        ok,
    };

    let mut store = host.store.lock().await;
    let prior = store.clone();
    let proposal = store
        .control_plane
        .record_dry_run(&id, report)
        .map_err(|code| error(StatusCode::NOT_FOUND, code))?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"proposal": proposal})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PublishProposalRequest {
    data_plane_url: String,
    tenant: String,
    environment: String,
    #[serde(default)]
    bearer_token_env: Option<String>,
    #[serde(default)]
    expected_revision: Option<u64>,
}

async fn proposal_publish(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let req: PublishProposalRequest =
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_publish"))?;
    let base = validate_data_plane_url(&req.data_plane_url)
        .map_err(|code| error(StatusCode::BAD_REQUEST, code))?;
    if !name(&req.tenant) || !name(&req.environment) {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_scope"));
    }

    let (policy_id, candidate, candidate_digest) = {
        let store = host.store.lock().await;
        let proposal = store
            .control_plane
            .proposals
            .get(&id)
            .ok_or_else(|| error(StatusCode::NOT_FOUND, "proposal_unavailable"))?;
        if proposal.status != proposals::ProposalStatus::Approved {
            return Err(error(StatusCode::CONFLICT, "proposal_not_approved"));
        }
        (
            proposal.policy_id.clone(),
            proposal.candidate.clone(),
            proposal.candidate_digest.clone(),
        )
    };

    let endpoint = base
        .join(&format!(
            "/v1/scopes/{}/{}/policies/{policy_id}/revisions",
            req.tenant, req.environment
        ))
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_target_url"))?;
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "http_client_failed"))?;
    let mut payload = json!({
        "document": candidate,
    });
    if let Some(expected) = req.expected_revision {
        payload["expected_revision"] = json!(expected);
    }
    let body_bytes = serde_json::to_vec(&payload)
        .map_err(|_| error(StatusCode::INTERNAL_SERVER_ERROR, "encode_failed"))?;
    let mut request = client
        .post(endpoint)
        .header(header::CONTENT_TYPE, "application/json")
        .body(body_bytes);
    if let Some(env_name) = req.bearer_token_env {
        let token = std::env::var(&env_name)
            .map_err(|_| error(StatusCode::BAD_REQUEST, "missing_target_token"))?;
        request = request.bearer_auth(token);
    }
    let resp = request
        .send()
        .await
        .map_err(|_| error(StatusCode::BAD_GATEWAY, "data_plane_unreachable"))?;
    if !resp.status().is_success() {
        let status = if resp.status() == reqwest::StatusCode::CONFLICT {
            StatusCode::CONFLICT
        } else {
            StatusCode::BAD_GATEWAY
        };
        return Err(error(status, "data_plane_publish_rejected"));
    }
    let body: Value = resp
        .bytes()
        .await
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_else(|| json!({}));
    let data_plane_revision = body.get("revision").and_then(Value::as_u64);

    let receipt = proposals::PublishReceipt {
        published_at: now(),
        target_url: req.data_plane_url,
        tenant: req.tenant,
        environment: req.environment,
        data_plane_revision,
        document_digest: candidate_digest,
    };

    let mut store = host.store.lock().await;
    let prior = store.clone();
    let proposal = store
        .control_plane
        .mark_published(&id, receipt, now())
        .map_err(|code| error(StatusCode::CONFLICT, code))?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({"proposal": proposal})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestPolicyUpsertRequest {
    document: proposals::PolicyDocumentDraft,
    #[serde(default)]
    targeting: proposals::PolicyTargeting,
}

async fn test_policy_upsert(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    if !name(&id) {
        return Err(error(StatusCode::BAD_REQUEST, "invalid_policy_id"));
    }
    let req: TestPolicyUpsertRequest = ipe_json::parse(&bytes)
        .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_test_policy"))?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let authored = store
        .control_plane
        .upsert_test_policy(&id, req.document, req.targeting, now())
        .map_err(|code| {
            let status = match code {
                "test_policy_limit" | "policy_is_not_test_slot" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            error(status, code)
        })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({
        "policy": authored,
        "max_test_policies": proposals::MAX_TEST_POLICIES,
    })))
}

#[derive(Deserialize)]
struct PolicyFetchQuery {
    #[serde(default)]
    tags: Option<String>,
}

fn parse_tag_query(raw: Option<&str>) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    let Some(s) = raw else {
        return map;
    };
    for pair in s.split(',') {
        let pair = pair.trim();
        if let Some((k, v)) = pair.split_once(':').or_else(|| pair.split_once('=')) {
            let k = k.trim();
            let v = v.trim();
            if !k.is_empty() && !v.is_empty() {
                map.insert(k.to_owned(), v.to_owned());
            }
        }
    }
    map
}

async fn policy_fetch(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    Query(query): Query<PolicyFetchQuery>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let node_tags = parse_tag_query(query.tags.as_deref());
    let store = host.store.lock().await;
    let revisions = store.control_plane.fetch_for_tags(&node_tags);
    Ok(Json(json!({
        "as_of": now(),
        "node_tags": node_tags,
        "policies": revisions,
    })))
}

async fn policy_immutable_revision(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath((id, revision)): ApiPath<(String, u64)>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let store = host.store.lock().await;
    let rev = store
        .control_plane
        .get_immutable_revision(&id, revision)
        .map_err(|code| error(StatusCode::NOT_FOUND, code))?;
    Ok(Json(json!({"revision": rev})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PolicyAckRequest {
    node_id: String,
    #[serde(default)]
    tags: BTreeMap<String, String>,
    revision: u64,
    document_digest: String,
    #[serde(default)]
    mode: proposals::PolicyMode,
    #[serde(default)]
    sampled_count: u64,
    #[serde(default)]
    allow_count: u64,
    #[serde(default)]
    deny_count: u64,
}

async fn policy_ack(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let req: PolicyAckRequest =
        ipe_json::parse(&bytes).map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_ack"))?;
    let ack = proposals::NodeAck {
        node_id: req.node_id,
        tags: req.tags,
        revision: req.revision,
        document_digest: req.document_digest,
        mode: req.mode,
        sampled_count: req.sampled_count,
        allow_count: req.allow_count,
        deny_count: req.deny_count,
        last_seen_at: now(),
        synced: false,
    };
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let policy = store.control_plane.ack_node(&id, ack, now()).map_err(|code| {
        let status = match code {
            "policy_unavailable" => StatusCode::NOT_FOUND,
            _ => StatusCode::BAD_REQUEST,
        };
        error(status, code)
    })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({
        "policy_id": policy.id,
        "replication_status": policy.replication_status,
        "node_acks": policy.node_acks,
    })))
}

async fn policy_revoke(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let policy = store
        .control_plane
        .revoke_policy(&id)
        .map_err(|code| error(StatusCode::NOT_FOUND, code))?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({
        "policy_id": policy.id,
        "replication_status": policy.replication_status,
    })))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseProposalRequest {
    #[serde(default)]
    targeting: proposals::PolicyTargeting,
}

async fn proposal_release(
    State(host): State<Arc<Host>>,
    headers: HeaderMap,
    ApiPath(id): ApiPath<String>,
    bytes: axum::body::Bytes,
) -> std::result::Result<Json<Value>, ApiError> {
    host.authorize(&headers)?;
    let req: ReleaseProposalRequest = if bytes.is_empty() {
        ReleaseProposalRequest {
            targeting: proposals::PolicyTargeting::default(),
        }
    } else {
        ipe_json::parse(&bytes)
            .map_err(|_| error(StatusCode::BAD_REQUEST, "invalid_release_request"))?
    };
    let mut store = host.store.lock().await;
    let prior = store.clone();
    let (proposal, immutable) = store
        .control_plane
        .release_proposal(&id, req.targeting, now())
        .map_err(|code| {
            let status = match code {
                "proposal_unavailable" => StatusCode::NOT_FOUND,
                "proposal_not_approved" => StatusCode::CONFLICT,
                _ => StatusCode::BAD_REQUEST,
            };
            error(status, code)
        })?;
    if let Err(code) = persist(&host.config.state_dir, &store).await {
        *store = prior;
        return Err(error(StatusCode::INTERNAL_SERVER_ERROR, code));
    }
    Ok(Json(json!({
        "proposal": proposal,
        "immutable_revision": immutable,
    })))
}

async fn authorize_mcp(
    State(host): State<Arc<Host>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> std::result::Result<axum::response::Response, ApiError> {
    host.authorize(request.headers())?;
    Ok(next.run(request).await)
}

impl mcp::HostMcpBackend for Host {
    fn capabilities(&self) -> Value {
        json!({
            "host": "local_installations_v1",
            "sdk_version": crate::script::SDK_VERSION,
            "operations": self.broker.operations.values().map(|op| json!({"name": op.name, "parameters": op.parameters, "decoder": op.decoder})).collect::<Vec<_>>(),
            "output_kinds": model::KINDS,
            "record_schema_version": model::VERSION,
            "supported_record_schema_versions": [1, 2],
            "history_runs": HISTORY,
            "durable": true,
            "publication": false
        })
    }

    fn list_integrations(&self) -> mcp::BoxFuture<'_, Value> {
        Box::pin(async move {
            let store = self.store.lock().await;
            json!({
                "integrations": store.integrations.iter().map(|(id, i)| json!({
                    "id": id,
                    "adapter_digest": i.digest,
                    "enabled": i.package.enabled,
                    "interval_seconds": i.package.interval_seconds,
                    "next_due": i.next_due,
                    "current_records": i.current.len(),
                    "expired_facts": i.current.iter().filter(|r| r.kind == "fact" && r.expires_at.is_some_and(|t| t <= now())).count(),
                    "expired_associations": i.current.iter().filter(|r| r.kind == "association" && r.expires_at.is_some_and(|t| t <= now())).count(),
                    "latest_run": i.runs.last().map(|r| json!({"id": r.id, "status": r.status, "elapsed_ms": r.elapsed_ms, "error": r.error, "metrics": r.metrics, "steps": r.steps})),
                })).collect::<Vec<_>>()
            })
        })
    }

    fn list_policies(&self) -> mcp::BoxFuture<'_, Value> {
        Box::pin(async move {
            let store = self.store.lock().await;
            let policies: Vec<Value> = store
                .control_plane
                .policies
                .values()
                .map(|p| {
                    json!({
                        "id": p.id,
                        "revision": p.revision,
                        "updated_at": p.updated_at,
                        "title": p.document.title,
                        "document_digest": p.document_digest,
                        "published_revision": p.published_revision,
                        "is_test_policy": p.is_test_policy,
                        "targeting": p.targeting,
                        "replication_status": p.replication_status,
                        "node_acks": p.node_acks,
                        "unsupported_sections": p.document.unsupported_section_ids(),
                    })
                })
                .collect();
            json!({"policies": policies})
        })
    }

    fn get_policy(&self, policy_id: String) -> mcp::BoxFuture<'_, Result<Value>> {
        Box::pin(async move {
            let store = self.store.lock().await;
            let policy =
                store.control_plane.policies.get(&policy_id).ok_or("policy_unavailable")?;
            Ok(json!({"policy": policy}))
        })
    }

    fn fetch_policies_for_tags(&self, tags: BTreeMap<String, String>) -> mcp::BoxFuture<'_, Value> {
        Box::pin(async move {
            let store = self.store.lock().await;
            let revisions = store.control_plane.fetch_for_tags(&tags);
            json!({
                "as_of": now(),
                "node_tags": tags,
                "policies": revisions,
            })
        })
    }

    fn list_proposals(&self) -> mcp::BoxFuture<'_, Value> {
        Box::pin(async move {
            let store = self.store.lock().await;
            let items: Vec<&proposals::ChangeProposal> =
                store.control_plane.proposals.values().collect();
            json!({"proposals": items})
        })
    }

    fn get_integration_records(&self, integration_id: String) -> mcp::BoxFuture<'_, Result<Value>> {
        Box::pin(async move {
            let store = self.store.lock().await;
            let installed =
                store.integrations.get(&integration_id).ok_or("integration_unavailable")?;
            Ok(json!({
                "integration_id": integration_id,
                "as_of": now(),
                "records": installed.current.iter().map(|r| json!({"record": r, "expired": r.expires_at.is_some_and(|t| t <= now())})).collect::<Vec<_>>(),
                "publication": false
            }))
        })
    }

    fn get_integration_runs(&self, integration_id: String) -> mcp::BoxFuture<'_, Result<Value>> {
        Box::pin(async move {
            let store = self.store.lock().await;
            let installed =
                store.integrations.get(&integration_id).ok_or("integration_unavailable")?;
            Ok(json!({
                "integration_id": integration_id,
                "runs": installed.runs,
                "retention_runs": HISTORY,
            }))
        })
    }
}

pub async fn serve(config: Config) -> Result<()> {
    let address = config.listen;
    let host = Host::new(config).await?;
    let listener = tokio::net::TcpListener::bind(address).await.map_err(|_| "listen_failed")?;
    println!(
        "integration_host_listening {}",
        listener.local_addr().map_err(|_| "listen_failed")?
    );
    let scheduler = tokio::spawn(host.clone().scheduler());
    let shutdown = host.clone();
    let result = axum::serve(listener, host.router())
        .with_graceful_shutdown(async move {
            let _ = crate::shutdown_signal().await;
            shutdown.stop().await;
        })
        .await;
    host.stop().await;
    let _ = scheduler.await;
    result.map_err(|_| "serve_failed")
}

#[cfg(test)]
mod domain_http_tests;
#[cfg(test)]
mod github_governance_tests;
#[cfg(test)]
mod governance_host_tests;
#[cfg(test)]
mod mcp_tests;
#[cfg(test)]
mod model_tests;
#[cfg(test)]
mod product_ship_provenance_tests;
#[cfg(test)]
mod product_ship_tests;
#[cfg(test)]
mod proposal_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod trace_tests;
