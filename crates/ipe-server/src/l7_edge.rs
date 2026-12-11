//! Userspace L7 enforcement / shadow-sampling and linear temporal fact sink.
//!
//! Designed to sit behind eBPF socket redirection (`tproxy`, `sockops`/`sk_msg`,
//! or Cilium L7 redirect) or Envoy `ext_authz` HTTP checks. Embeds `ipe-core`
//! directly for local snapshot evaluation with zero control-plane I/O on the
//! request hot path, appends observed `(caller --calls--> target)` edges to a
//! bounded `TemporalAdjacencyStore`, and streams facts + evaluation samples
//! into a fixed-capacity local `FactSink` scrapable in NDJSON and Prometheus
//! (OpenMetrics) formats.

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, get},
    Json, Router,
};
use ipe_core::{
    runtime_facts::{FactStore, Scope},
    runtime_policy::{CompiledPolicy, EvalBudget, PolicyOutcome},
    temporal_adjacency::{
        AdjacencyCollectionConfig, EdgeEvent, EdgeEventKind, TemporalAdjacencyStore,
        DEFAULT_MAX_EDGES,
    },
};
use prometheus_client::{
    encoding::{text::encode, EncodeLabelSet},
    metrics::{counter::Counter, family::Family, gauge::Gauge},
    registry::Registry,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};

pub const DEFAULT_SINK_CAPACITY: usize = 1024;

#[derive(Clone, Debug)]
pub struct L7EdgeConfig {
    pub scope: Scope,
    pub edge_collection: String,
    pub source_id: String,
    pub edge_ttl_seconds: i64,
    pub max_edges_per_subject: usize,
    pub max_sink_events: usize,
    /// When false (default), runs in record + shadow test mode: requests always
    /// pass through (`200 OK`) while facts and shadow decisions stream to the sink.
    pub enforce: bool,
    pub caller_header: String,
    pub target_header: String,
}

impl Default for L7EdgeConfig {
    fn default() -> Self {
        Self {
            scope: Scope::new("default", "prod"),
            edge_collection: "l7_calls".into(),
            source_id: "l7-edge".into(),
            edge_ttl_seconds: 300,
            max_edges_per_subject: DEFAULT_MAX_EDGES,
            max_sink_events: DEFAULT_SINK_CAPACITY,
            enforce: false,
            caller_header: "x-caller-id".into(),
            target_header: "x-target-service".into(),
        }
    }
}

/// One streamed fact or shadow/enforced evaluation record held in the local sink.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SinkEvent {
    pub seq: u64,
    pub observed_at: i64,
    pub mode: String,
    pub caller: String,
    pub target: String,
    pub method: String,
    pub path: String,
    pub decision: String,
    pub evidence_deadline: Option<i64>,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
struct DecisionLabels {
    mode: String,
    decision: String,
}

struct SinkBuffer {
    capacity: usize,
    next_seq: u64,
    dropped_total: u64,
    registry: Registry,
    requests_total: Counter,
    edges_recorded_total: Counter,
    sink_buffer_len: Gauge,
    sink_dropped_total: Counter,
    decisions_total: Family<DecisionLabels, Counter>,
    events: VecDeque<SinkEvent>,
}

impl SinkBuffer {
    fn new(capacity: usize) -> Self {
        let mut registry = Registry::default();
        let requests_total = Counter::default();
        let edges_recorded_total = Counter::default();
        let sink_buffer_len = Gauge::default();
        let sink_dropped_total = Counter::default();
        let decisions_total = Family::<DecisionLabels, Counter>::default();

        registry.register(
            "ipe_l7_requests",
            "Total L7 requests processed.",
            requests_total.clone(),
        );
        registry.register(
            "ipe_l7_edges_recorded",
            "Total L7 edges appended to temporal adjacency.",
            edges_recorded_total.clone(),
        );
        registry.register(
            "ipe_l7_sink_buffer_len",
            "Current number of events buffered in the fact sink.",
            sink_buffer_len.clone(),
        );
        registry.register(
            "ipe_l7_sink_dropped",
            "Total sink events evicted due to fixed buffer capacity.",
            sink_dropped_total.clone(),
        );
        registry.register(
            "ipe_l7_decisions",
            "Total policy decisions by mode and outcome.",
            decisions_total.clone(),
        );

        Self {
            capacity: capacity.max(1),
            next_seq: 0,
            dropped_total: 0,
            registry,
            requests_total,
            edges_recorded_total,
            sink_buffer_len,
            sink_dropped_total,
            decisions_total,
            events: VecDeque::with_capacity(capacity.min(1024)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        observed_at: i64,
        mode: &str,
        caller: &str,
        target: &str,
        method: &str,
        path: &str,
        decision: &str,
        evidence_deadline: Option<i64>,
        edge_recorded: bool,
    ) {
        self.requests_total.inc();
        if edge_recorded {
            self.edges_recorded_total.inc();
        }
        self.decisions_total
            .get_or_create(&DecisionLabels {
                mode: mode.to_owned(),
                decision: decision.to_owned(),
            })
            .inc();

        self.next_seq = self.next_seq.saturating_add(1);
        if self.events.len() >= self.capacity {
            self.events.pop_front();
            self.dropped_total = self.dropped_total.saturating_add(1);
            self.sink_dropped_total.inc();
        }
        self.events.push_back(SinkEvent {
            seq: self.next_seq,
            observed_at,
            mode: mode.to_owned(),
            caller: caller.to_owned(),
            target: target.to_owned(),
            method: method.to_owned(),
            path: path.to_owned(),
            decision: decision.to_owned(),
            evidence_deadline,
        });
        self.sink_buffer_len.set(i64::try_from(self.events.len()).unwrap_or(i64::MAX));
    }

    fn scrape_since(&self, since_seq: u64) -> Vec<SinkEvent> {
        self.events.iter().filter(|e| e.seq > since_seq).cloned().collect()
    }

    fn render_prometheus(&self) -> String {
        let mut out = String::new();
        let _ = encode(&mut out, &self.registry);
        out
    }
}

pub struct L7EdgeAdapter {
    config: L7EdgeConfig,
    kv_store: Arc<FactStore>,
    adjacency: Arc<TemporalAdjacencyStore>,
    policies: Vec<CompiledPolicy>,
    seq: AtomicU64,
    sink: Mutex<SinkBuffer>,
}

impl L7EdgeAdapter {
    pub fn new(
        config: L7EdgeConfig,
        kv_store: Arc<FactStore>,
        adjacency: Arc<TemporalAdjacencyStore>,
        policies: Vec<CompiledPolicy>,
    ) -> Result<Arc<Self>, ipe_core::temporal_adjacency::AdjacencyError> {
        adjacency.register_collection(
            config.scope.clone(),
            config.edge_collection.clone(),
            AdjacencyCollectionConfig {
                max_edges: config.max_edges_per_subject,
                max_ttl_seconds: Some(config.edge_ttl_seconds),
            },
        )?;
        let cap = config.max_sink_events;
        Ok(Arc::new(Self {
            config,
            kv_store,
            adjacency,
            policies,
            seq: AtomicU64::new(0),
            sink: Mutex::new(SinkBuffer::new(cap)),
        }))
    }

    /// Serve the L7 edge adapter on `bind` using local state under `db_path`.
    pub async fn serve(self: Arc<Self>, bind: std::net::SocketAddr) -> Result<(), std::io::Error> {
        let listener = tokio::net::TcpListener::bind(bind).await?;
        axum::serve(listener, self.router()).await
    }

    pub fn router(self: &Arc<Self>) -> Router {
        Router::new()
            .route("/v1/l7/check", any(l7_check))
            .route("/v1/l7/adjacency/{subject}", get(inspect_adjacency))
            .route("/v1/l7/sink", get(scrape_sink))
            .route("/metrics", get(scrape_metrics))
            .with_state(Arc::clone(self))
    }

    fn record_edge(&self, caller: &str, target: &str, now: i64) -> bool {
        if caller.is_empty() || target.is_empty() {
            return false;
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst).saturating_add(1);
        self.adjacency
            .append(EdgeEvent {
                scope: self.config.scope.clone(),
                collection: self.config.edge_collection.clone(),
                source_id: self.config.source_id.clone(),
                seq,
                observed_at: now,
                expires_at: now.saturating_add(self.config.edge_ttl_seconds),
                subject: caller.to_owned(),
                relation: "calls".into(),
                object: target.to_owned(),
                kind: EdgeEventKind::Assert,
            })
            .is_ok()
    }
}

fn unix_now() -> i64 {
    jiff::Timestamp::now().as_second()
}

async fn l7_check(
    State(adapter): State<Arc<L7EdgeAdapter>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let caller = headers
        .get(adapter.config.caller_header.as_str())
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let target = headers
        .get(adapter.config.target_header.as_str())
        .or_else(|| headers.get("host"))
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();

    let now = unix_now();
    let input = json!({
        "method": method.as_str(),
        "path": uri.path(),
        "caller": caller,
        "target": target,
    });

    let kv_snap = adapter.kv_store.snapshot(adapter.config.scope.clone());
    let adj_snap = adapter.adjacency.snapshot();

    let mut saw_deny = false;
    let mut saw_allow = false;
    let mut saw_indeterminate = false;
    let mut earliest_deadline: Option<i64> = None;

    for policy in &adapter.policies {
        let res = policy.evaluate_with_adjacency(
            &input,
            &kv_snap,
            Some((&adapter.config.scope, &adj_snap)),
            now,
            EvalBudget::default(),
        );
        if let Some(d) = res.evidence_deadline {
            earliest_deadline = Some(earliest_deadline.map_or(d, |prior| prior.min(d)));
        }
        match res.outcome {
            PolicyOutcome::Deny => {
                saw_deny = true;
                break;
            },
            PolicyOutcome::Indeterminate(_) => saw_indeterminate = true,
            PolicyOutcome::Allow => saw_allow = true,
            PolicyOutcome::NotApplicable => {},
        }
    }

    let edge_recorded = adapter.record_edge(&caller, &target, now);

    let completion_now = unix_now();
    let decision = if saw_deny {
        "deny"
    } else if saw_indeterminate || earliest_deadline.is_some_and(|d| d <= completion_now) {
        "indeterminate"
    } else if saw_allow {
        "allow"
    } else {
        "deny"
    };

    let mode = if adapter.config.enforce { "enforce" } else { "shadow" };
    if let Ok(mut sink) = adapter.sink.lock() {
        sink.push(
            now,
            mode,
            &caller,
            &target,
            method.as_str(),
            uri.path(),
            decision,
            earliest_deadline,
            edge_recorded,
        );
    }

    let status = if !adapter.config.enforce {
        // Record & test mode: never block traffic.
        StatusCode::OK
    } else {
        match decision {
            "allow" => StatusCode::OK,
            "indeterminate" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::FORBIDDEN,
        }
    };

    decision_response(status, mode, decision, earliest_deadline)
}

fn decision_response(
    status: StatusCode,
    mode: &str,
    decision: &str,
    deadline: Option<i64>,
) -> Response {
    let mut resp = (
        status,
        Json(json!({
            "mode": mode,
            "decision": decision,
            "evidence_deadline": deadline,
        })),
    )
        .into_response();
    if let Ok(val) = HeaderValue::from_str(mode) {
        resp.headers_mut().insert("x-ipe-mode", val);
    }
    if let Ok(val) = HeaderValue::from_str(decision) {
        resp.headers_mut().insert("x-ipe-decision", val);
    }
    if let Some(d) = deadline {
        if let Ok(val) = HeaderValue::from_str(&d.to_string()) {
            resp.headers_mut().insert("x-ipe-evidence-deadline", val);
        }
    }
    resp
}

async fn inspect_adjacency(
    State(adapter): State<Arc<L7EdgeAdapter>>,
    Path(subject): Path<String>,
) -> Json<serde_json::Value> {
    let now = unix_now();
    let snap = adapter.adjacency.snapshot();
    let adj =
        snap.subject_edges(&adapter.config.scope, &adapter.config.edge_collection, &subject, now);
    Json(json!({
        "revision": snap.revision(),
        "collection": adapter.config.edge_collection,
        "subject": subject,
        "truncated": adj.truncated,
        "edges": adj.edges,
    }))
}

#[derive(Deserialize)]
struct SinkScrapeQuery {
    #[serde(default)]
    since_seq: u64,
    #[serde(default)]
    format: Option<String>,
}

async fn scrape_sink(
    State(adapter): State<Arc<L7EdgeAdapter>>,
    Query(query): Query<SinkScrapeQuery>,
) -> Response {
    let (events, dropped, capacity) = match adapter.sink.lock() {
        Ok(guard) => (guard.scrape_since(query.since_seq), guard.dropped_total, guard.capacity),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };

    if query.format.as_deref() == Some("json") {
        return Json(json!({
            "capacity": capacity,
            "dropped_total": dropped,
            "events": events,
        }))
        .into_response();
    }

    // Default: web-standard NDJSON (application/x-ndjson)
    let mut body = String::new();
    for event in &events {
        if let Ok(line) = serde_json::to_string(event) {
            body.push_str(&line);
            body.push('\n');
        }
    }
    ([(header::CONTENT_TYPE, "application/x-ndjson; charset=utf-8")], body).into_response()
}

async fn scrape_metrics(State(adapter): State<Arc<L7EdgeAdapter>>) -> Response {
    let body = match adapter.sink.lock() {
        Ok(guard) => guard.render_prometheus(),
        Err(_) => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], body).into_response()
}

#[cfg(test)]
#[derive(Clone, Debug, Deserialize)]
pub struct L7CheckResponse {
    pub http_status: u16,
    pub mode: String,
    pub decision: String,
    pub evidence_deadline: Option<i64>,
}

#[cfg(test)]
#[derive(Clone, Debug, Deserialize)]
pub struct AdjacencyInspection {
    pub revision: u64,
    pub collection: String,
    pub subject: String,
    pub truncated: bool,
    pub edges: Vec<ipe_core::temporal_adjacency::TemporalEdge>,
}

/// Literate, type-safe client SDK for L7 edge checks, adjacency inspection, and
/// FactSink scraping (NDJSON + Prometheus/OpenMetrics).
#[cfg(test)]
pub struct L7EdgeClient {
    base_url: String,
    http: reqwest::Client,
}

#[cfg(test)]
impl L7EdgeClient {
    pub fn new(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            http: reqwest::Client::new(),
        }
    }

    pub async fn check(&self, caller: &str, target: &str) -> Result<L7CheckResponse, String> {
        let resp = self
            .http
            .get(format!("{}/v1/l7/check", self.base_url))
            .header("x-caller-id", caller)
            .header("x-target-service", target)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        let http_status = resp.status().as_u16();
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        let body: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        Ok(L7CheckResponse {
            http_status,
            mode: body["mode"].as_str().unwrap_or_default().to_owned(),
            decision: body["decision"].as_str().unwrap_or_default().to_owned(),
            evidence_deadline: body["evidence_deadline"].as_i64(),
        })
    }

    pub async fn scrape_sink_ndjson(&self, since_seq: u64) -> Result<Vec<SinkEvent>, String> {
        let resp = self
            .http
            .get(format!("{}/v1/l7/sink?since_seq={since_seq}", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("sink scrape failed: {}", resp.status()));
        }
        let text = String::from_utf8(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())
            .map_err(|e| e.to_string())?;
        text.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str::<SinkEvent>(l).map_err(|e| e.to_string()))
            .collect()
    }

    pub async fn scrape_metrics(&self) -> Result<String, String> {
        let resp = self
            .http
            .get(format!("{}/metrics", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("metrics scrape failed: {}", resp.status()));
        }
        String::from_utf8(resp.bytes().await.map_err(|e| e.to_string())?.to_vec())
            .map_err(|e| e.to_string())
    }

    pub async fn inspect_adjacency(&self, subject: &str) -> Result<AdjacencyInspection, String> {
        let resp = self
            .http
            .get(format!("{}/v1/l7/adjacency/{subject}", self.base_url))
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("adjacency inspect failed: {}", resp.status()));
        }
        let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
        serde_json::from_slice(&bytes).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ipe_core::runtime_facts::{FieldSchema, Schema};
    use ipe_core::runtime_policy::CompileEnvironment;
    use std::collections::BTreeMap;

    fn l7_input_schema() -> Schema {
        let mut fields = BTreeMap::new();
        for name in ["method", "path", "caller", "target"] {
            fields.insert(name.into(), FieldSchema { schema: Schema::String, optional: false });
        }
        Schema::Record { fields }
    }

    #[tokio::test]
    async fn l7_edge_shadow_mode_and_fact_sink_scrape_formats() {
        let dir = std::env::temp_dir().join(format!(
            "ipe-l7-shadow-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kv_store = Arc::new(FactStore::open(&dir).unwrap());
        let adj_store = Arc::new(TemporalAdjacencyStore::new());
        let env = CompileEnvironment::new(l7_input_schema());

        let p_auth = CompiledPolicy::compile(
            r#"language 2
policy AllowAuth: "Allow auth bootstrap"
triggers when input.target == "svc:auth"
requires input.caller != ""
"#,
            &env,
        )
        .unwrap();
        let p_billing = CompiledPolicy::compile(
            r#"language 2
policy RequireAuthEdge: "Require recent auth call before billing"
triggers when input.target == "svc:billing"
requires edge_exists("l7_calls", input.caller, "calls", "svc:auth")
"#,
            &env,
        )
        .unwrap();

        // Default config has enforce = false (shadow record + test mode) and small ring buffer = 2.
        let cfg = L7EdgeConfig {
            max_sink_events: 2,
            ..L7EdgeConfig::default()
        };
        let adapter =
            L7EdgeAdapter::new(cfg, kv_store, adj_store, vec![p_auth, p_billing]).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, adapter.router()).await.unwrap();
        });

        let sdk = L7EdgeClient::new(format!("http://{addr}"));

        // 1. Pre-auth billing: returns 200 in shadow mode, records shadow decision = deny.
        let r1 = sdk.check("svc:api", "svc:billing").await.unwrap();
        assert_eq!(r1.http_status, 200);
        assert_eq!(r1.mode, "shadow");
        assert_eq!(r1.decision, "deny");

        // 2. Auth call: records svc:api --calls--> svc:auth, decision = allow.
        let r2 = sdk.check("svc:api", "svc:auth").await.unwrap();
        assert_eq!(r2.http_status, 200);
        assert_eq!(r2.decision, "allow");

        // 3. Post-auth billing: shadow decision is now allow; oldest sink event evicted (cap=2).
        let r3 = sdk.check("svc:api", "svc:billing").await.unwrap();
        assert_eq!(r3.http_status, 200);
        assert_eq!(r3.decision, "allow");
        assert!(r3.evidence_deadline.is_some());

        // 4. Scrape sink in NDJSON format through typed SDK.
        let events = sdk.scrape_sink_ndjson(0).await.unwrap();
        assert_eq!(events.len(), 2);
        assert_eq!(events[1].seq, 3);
        assert_eq!(events[1].decision, "allow");

        // 5. Scrape Prometheus / OpenMetrics format through typed SDK.
        let prom_text = sdk.scrape_metrics().await.unwrap();
        assert!(prom_text.contains("ipe_l7_requests_total 3"));
        assert!(prom_text.contains("ipe_l7_sink_buffer_len 2"));
        assert!(prom_text.contains("ipe_l7_sink_dropped_total 1"));
        assert!(prom_text.contains("ipe_l7_decisions_total{mode=\"shadow\",decision=\"allow\"} 2"));
        assert!(prom_text.contains("ipe_l7_decisions_total{mode=\"shadow\",decision=\"deny\"} 1"));

        // 6. Inspect rolling adjacency slice through typed SDK.
        let adj = sdk.inspect_adjacency("svc:api").await.unwrap();
        assert!(adj.revision >= 3);
        assert_eq!(adj.collection, "l7_calls");
        assert_eq!(adj.subject, "svc:api");
        assert!(!adj.truncated);
        assert!(adj.edges.iter().any(|e| e.object == "svc:auth"));
        assert!(adj.edges.iter().any(|e| e.object == "svc:billing"));

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn l7_edge_enforces_policies_and_captures_linear_graph_edges() {
        let dir = std::env::temp_dir().join(format!(
            "ipe-l7-enforce-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kv_store = Arc::new(FactStore::open(&dir).unwrap());
        let adj_store = Arc::new(TemporalAdjacencyStore::new());
        let env = CompileEnvironment::new(l7_input_schema());

        let p_auth = CompiledPolicy::compile(
            r#"language 2
policy AllowAuth: "Allow auth bootstrap"
triggers when input.target == "svc:auth"
requires input.caller != ""
"#,
            &env,
        )
        .unwrap();
        let p_billing = CompiledPolicy::compile(
            r#"language 2
policy RequireAuthEdge: "Require recent auth call before billing"
triggers when input.target == "svc:billing"
requires edge_exists("l7_calls", input.caller, "calls", "svc:auth")
"#,
            &env,
        )
        .unwrap();

        let cfg = L7EdgeConfig { enforce: true, ..L7EdgeConfig::default() };
        let adapter =
            L7EdgeAdapter::new(cfg, kv_store, adj_store, vec![p_auth, p_billing]).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, adapter.router()).await.unwrap();
        });

        let sdk = L7EdgeClient::new(format!("http://{addr}"));

        let denied = sdk.check("svc:api", "svc:billing").await.unwrap();
        assert_eq!(denied.http_status, 403);
        assert_eq!(denied.mode, "enforce");
        assert_eq!(denied.decision, "deny");

        let allowed_auth = sdk.check("svc:api", "svc:auth").await.unwrap();
        assert_eq!(allowed_auth.http_status, 200);
        assert_eq!(allowed_auth.decision, "allow");

        let allowed_billing = sdk.check("svc:api", "svc:billing").await.unwrap();
        assert_eq!(allowed_billing.http_status, 200);
        assert_eq!(allowed_billing.decision, "allow");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn l7_edge_enforce_mode_fails_closed_503_on_missing_collection() {
        let dir = std::env::temp_dir().join(format!(
            "ipe-l7-indet-{}-{}",
            std::process::id(),
            unix_now()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let kv_store = Arc::new(FactStore::open(&dir).unwrap());
        let adj_store = Arc::new(TemporalAdjacencyStore::new());
        let env = CompileEnvironment::new(l7_input_schema());

        // References an unregistered adjacency collection -> Indeterminate -> 503.
        let p_missing = CompiledPolicy::compile(
            r#"language 2
policy MissingGraph: "Requires unregistered collection"
triggers when true
requires edge_exists("unregistered_graph", input.caller, "calls", input.target)
"#,
            &env,
        )
        .unwrap();

        let cfg = L7EdgeConfig { enforce: true, ..L7EdgeConfig::default() };
        let adapter = L7EdgeAdapter::new(cfg, kv_store, adj_store, vec![p_missing]).unwrap();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, adapter.router()).await.unwrap();
        });

        let sdk = L7EdgeClient::new(format!("http://{addr}"));
        let resp = sdk.check("svc:api", "svc:billing").await.unwrap();
        assert_eq!(resp.http_status, 503);
        assert_eq!(resp.decision, "indeterminate");

        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
