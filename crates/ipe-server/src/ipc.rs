//! Local IPC adapter for embedding IPE from another process.
//!
//! Supports newline-delimited JSON (NDJSON) over:
//! - `stdin`/`stdout` (`--stdio`) for direct parent-child subprocess embedding
//! - Unix domain sockets (`--unix-socket <PATH>`) for low-latency local IPC
//!
//! All incoming frames enforce a strict byte bound (`MAX_IPC_FRAME_BYTES`) and
//! decode via [`ipe_json::parse_value`] so duplicate JSON keys are rejected at
//! every nesting level.

use ipe_core::{
    bundle::PolicyBundle,
    clock::{Clock, MonotonicWallClock},
    engine::{EngineError, PolicyEngine},
    permit::ActionPermit,
    policy_document::PolicyDocument,
    runtime_facts::{CollectionConfig, FactMutation, Schema, Scope, SnapshotInput},
    runtime_policy::EvalBudget,
    temporal_adjacency::{AdjacencyCollectionConfig, EdgeEvent},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::UnixListener;
#[cfg(unix)]
use tokio::task::JoinSet;

const MAX_IPC_FRAME_BYTES: usize = 1_048_576;
const MAX_CONFIG_BYTES: usize = 4 * 1_048_576;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IpcBootstrapConfig {
    pub(crate) input_schema: Schema,
    #[serde(default)]
    pub(crate) collections: Vec<ConfiguredCollection>,
    #[serde(default)]
    pub(crate) adjacency_collections: Vec<ConfiguredAdjacencyCollection>,
    #[serde(default)]
    pub(crate) policies: Vec<ConfiguredPolicy>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredCollection {
    pub(crate) scope: Scope,
    pub(crate) name: String,
    pub(crate) config: CollectionConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredAdjacencyCollection {
    pub(crate) scope: Scope,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) config: AdjacencyCollectionConfig,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredPolicy {
    pub(crate) scope: Scope,
    pub(crate) source: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IpcFactMutation {
    key: String,
    #[serde(default)]
    value: Option<Value>,
    source_revision: u64,
    #[serde(default)]
    expected_revision: Option<u64>,
    observed_at: i64,
    #[serde(default)]
    ttl_seconds: Option<u64>,
}

impl From<IpcFactMutation> for FactMutation {
    fn from(m: IpcFactMutation) -> Self {
        Self {
            key: m.key,
            value: m.value,
            source_revision: m.source_revision,
            expected_revision: m.expected_revision,
            observed_at: m.observed_at,
            ttl_seconds: m.ttl_seconds,
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum IpcCommand {
    Ping,
    Configure {
        input_schema: Schema,
        #[serde(default)]
        collections: Vec<ConfiguredCollection>,
        #[serde(default)]
        adjacency_collections: Vec<ConfiguredAdjacencyCollection>,
        #[serde(default)]
        policies: Vec<ConfiguredPolicy>,
    },
    RegisterCollection {
        scope: Scope,
        name: String,
        config: CollectionConfig,
    },
    RegisterAdjacencyCollection {
        scope: Scope,
        name: String,
        #[serde(default)]
        config: AdjacencyCollectionConfig,
    },
    LoadPolicy {
        scope: Scope,
        source: String,
    },
    ReplacePolicies {
        scope: Scope,
        sources: Vec<String>,
    },
    PublishDocument {
        scope: Scope,
        document: PolicyDocument,
        #[serde(default)]
        expected_revision: Option<u64>,
        publisher: String,
        #[serde(default)]
        now: Option<i64>,
    },
    CommitFacts {
        scope: Scope,
        collection: String,
        source_id: String,
        mutations: Vec<IpcFactMutation>,
        #[serde(default)]
        now: Option<i64>,
    },
    ReplaceSnapshot {
        scope: Scope,
        collection: String,
        source_id: String,
        snapshot: SnapshotInput,
        #[serde(default)]
        now: Option<i64>,
    },
    AppendEdge {
        event: EdgeEvent,
    },
    ExportBundle {
        scope: Scope,
    },
    LoadBundle {
        bundle: PolicyBundle,
    },
    VerifyPermit {
        permit: ActionPermit,
        scope: Scope,
        input: Value,
        #[serde(default)]
        now: Option<i64>,
    },
    Evaluate {
        scope: Scope,
        input: Value,
        #[serde(default)]
        now: Option<i64>,
        #[serde(default)]
        max_steps: Option<usize>,
        #[serde(default)]
        max_collection_items: Option<usize>,
    },
}

#[derive(Serialize)]
struct IpcResponse {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<Value>,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<IpcErrorBody>,
}

#[derive(Serialize)]
struct IpcErrorBody {
    code: &'static str,
    message: String,
}

impl IpcResponse {
    fn ok(id: Option<Value>, result: Value) -> Self {
        Self {
            id,
            ok: true,
            result: Some(result),
            error: None,
        }
    }

    fn err(id: Option<Value>, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            result: None,
            error: Some(IpcErrorBody { code, message: message.into() }),
        }
    }
}

pub(crate) struct IpcState {
    engine: RwLock<Option<Arc<PolicyEngine>>>,
}

impl IpcState {
    pub(crate) fn empty() -> Arc<Self> {
        Arc::new(Self { engine: RwLock::new(None) })
    }

    pub(crate) fn from_engine(engine: PolicyEngine) -> Arc<Self> {
        Arc::new(Self {
            engine: RwLock::new(Some(Arc::new(engine))),
        })
    }

    pub(crate) async fn from_config_file(
        path: &Path,
        db_dir: Option<PathBuf>,
    ) -> Result<Arc<Self>, Box<dyn std::error::Error>> {
        let metadata = tokio::fs::metadata(path).await?;
        if metadata.len() > MAX_CONFIG_BYTES as u64 {
            return Err("ipc config file exceeds maximum size".into());
        }
        let bytes = tokio::fs::read(path).await?;
        let config: IpcBootstrapConfig =
            ipe_json::parse(&bytes).map_err(|_| "invalid IPC bootstrap config JSON")?;
        let engine = match db_dir {
            Some(dir) => {
                tokio::task::spawn_blocking(move || build_engine(config, Some(&dir))).await??
            },
            None => build_engine(config, None)?,
        };
        Ok(Self::from_engine(engine))
    }

    fn current_engine(&self) -> Result<Arc<PolicyEngine>, (&'static str, String)> {
        let guard = self.engine.read().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().cloned().ok_or((
            "not_configured",
            "policy engine is not configured; send a 'configure' request or pass --ipc-config"
                .into(),
        ))
    }

    fn handle_frame(&self, bytes: &[u8]) -> IpcResponse {
        let mut map = match ipe_json::parse_value(bytes) {
            Ok(Value::Object(map)) => map,
            _ => {
                return IpcResponse::err(None, "invalid_json", "invalid JSON request");
            },
        };
        let id = map.remove("id");
        let command: IpcCommand = match serde_json::from_value(Value::Object(map)) {
            Ok(cmd) => cmd,
            Err(_) => {
                return IpcResponse::err(id, "invalid_request", "invalid IPC request");
            },
        };
        match self.dispatch(command) {
            Ok(result) => IpcResponse::ok(id, result),
            Err((code, message)) => IpcResponse::err(id, code, message),
        }
    }

    fn dispatch(&self, command: IpcCommand) -> Result<Value, (&'static str, String)> {
        match command {
            IpcCommand::Ping => {
                let configured = self.engine.read().unwrap_or_else(|e| e.into_inner()).is_some();
                Ok(json!({ "status": "ok", "configured": configured }))
            },
            IpcCommand::Configure {
                input_schema,
                collections,
                adjacency_collections,
                policies,
            } => {
                let engine = build_engine(
                    IpcBootstrapConfig {
                        input_schema,
                        collections,
                        adjacency_collections,
                        policies,
                    },
                    None,
                )
                .map_err(map_engine_error)?;
                let schema_ready = matches!(engine.input_schema(), Schema::Record { .. });
                *self.engine.write().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(engine));
                Ok(json!({ "configured": true, "record_input_schema": schema_ready }))
            },
            IpcCommand::RegisterCollection { scope, name, config } => {
                let engine = self.current_engine()?;
                engine
                    .register_collection(scope, name.clone(), config)
                    .map_err(map_engine_error)?;
                Ok(json!({ "collection": name, "registered": true }))
            },
            IpcCommand::RegisterAdjacencyCollection { scope, name, config } => {
                let engine = self.current_engine()?;
                engine
                    .register_adjacency_collection(scope, name.clone(), config)
                    .map_err(map_engine_error)?;
                Ok(json!({ "collection": name, "registered": true }))
            },
            IpcCommand::LoadPolicy { scope, source } => {
                let engine = self.current_engine()?;
                let name = engine.load_policy(scope, &source).map_err(map_engine_error)?;
                Ok(json!({ "policy": name }))
            },
            IpcCommand::ReplacePolicies { scope, sources } => {
                let engine = self.current_engine()?;
                let names = engine.replace_policies(scope, &sources).map_err(map_engine_error)?;
                Ok(json!({ "policies": names }))
            },
            IpcCommand::PublishDocument {
                scope,
                document,
                expected_revision,
                publisher,
                now,
            } => {
                let engine = self.current_engine()?;
                let ts = now.unwrap_or_else(current_unix_seconds);
                let revision = engine
                    .publish_document(scope, document, expected_revision, publisher, ts)
                    .map_err(map_engine_error)?;
                Ok(json!({
                    "revision": revision.revision,
                    "document_digest": revision.document_digest,
                }))
            },
            IpcCommand::CommitFacts {
                scope,
                collection,
                source_id,
                mutations,
                now,
            } => {
                let engine = self.current_engine()?;
                let ts = now.unwrap_or_else(current_unix_seconds);
                let converted: Vec<FactMutation> = mutations.into_iter().map(Into::into).collect();
                let records = engine
                    .commit_facts(&scope, &collection, &source_id, converted, ts)
                    .map_err(map_engine_error)?;
                Ok(json!({ "committed": records.len() }))
            },
            IpcCommand::ReplaceSnapshot {
                scope,
                collection,
                source_id,
                snapshot,
                now,
            } => {
                let engine = self.current_engine()?;
                let ts = now.unwrap_or_else(current_unix_seconds);
                let records = engine
                    .replace_snapshot(&scope, &collection, &source_id, snapshot, ts)
                    .map_err(map_engine_error)?;
                Ok(json!({ "items": records.len() }))
            },
            IpcCommand::AppendEdge { event } => {
                let engine = self.current_engine()?;
                let receipt = engine.append_edge(event).map_err(map_engine_error)?;
                Ok(json!({
                    "revision": receipt.revision,
                    "deduplicated": receipt.deduplicated,
                    "evicted": receipt.evicted,
                }))
            },
            IpcCommand::ExportBundle { scope } => {
                let engine = self.current_engine()?;
                let bundle = engine.export_bundle(&scope).map_err(map_engine_error)?;
                serde_json::to_value(&bundle)
                    .map_err(|_| ("internal_error", "failed to serialize bundle".into()))
            },
            IpcCommand::LoadBundle { bundle } => {
                let engine = self.current_engine()?;
                let policies = engine.load_bundle(bundle).map_err(map_engine_error)?;
                Ok(json!({ "policies": policies }))
            },
            IpcCommand::VerifyPermit { permit, scope, input, now } => {
                let ts = now.unwrap_or_else(current_unix_seconds);
                match permit.verify_for(&scope, &input, ts) {
                    Ok(()) => Ok(json!({
                        "valid": true,
                        "remaining_ttl": permit.remaining_ttl(ts),
                    })),
                    Err(err) => Ok(json!({
                        "valid": false,
                        "reason": err.to_string(),
                        "remaining_ttl": permit.remaining_ttl(ts),
                    })),
                }
            },
            IpcCommand::Evaluate {
                scope,
                input,
                now,
                max_steps,
                max_collection_items,
            } => {
                let engine = self.current_engine()?;
                let decision = if max_steps.is_some() || max_collection_items.is_some() {
                    let defaults = EvalBudget::default();
                    let budget = EvalBudget {
                        max_steps: max_steps
                            .map_or(defaults.max_steps, |v| v.min(defaults.max_steps)),
                        max_collection_items: max_collection_items
                            .map_or(defaults.max_collection_items, |v| {
                                v.min(defaults.max_collection_items)
                            }),
                    };
                    let ts = now.unwrap_or_else(current_unix_seconds);
                    engine.evaluate_with_budget(&scope, &input, ts, ts, budget)
                } else {
                    match now {
                        Some(ts) => engine.evaluate(&scope, &input, ts),
                        None => engine.evaluate_now(&scope, &input),
                    }
                }
                .map_err(map_engine_error)?;
                let permit = decision.issue_permit(&scope, &input).ok();
                let mut value = serde_json::to_value(&decision)
                    .map_err(|_| ("internal_error", "failed to serialize decision".into()))?;
                if let Some(map) = value.as_object_mut() {
                    map.insert("allowed".into(), Value::Bool(decision.is_allowed()));
                    if let Some(permit) = permit {
                        if let Ok(permit_value) = serde_json::to_value(permit) {
                            map.insert("permit".into(), permit_value);
                        }
                    }
                }
                Ok(value)
            },
        }
    }
}

fn build_engine(
    config: IpcBootstrapConfig,
    db_dir: Option<&Path>,
) -> Result<PolicyEngine, EngineError> {
    let engine = match db_dir {
        Some(dir) => {
            PolicyEngine::open(config.input_schema, dir.join("facts"), dir.join("policy-catalog"))?
        },
        None => PolicyEngine::with_clock(config.input_schema, Arc::new(MonotonicWallClock::new())),
    };
    for col in config.collections {
        engine.register_collection(col.scope, col.name, col.config)?;
    }
    for col in config.adjacency_collections {
        engine.register_adjacency_collection(col.scope, col.name, col.config)?;
    }
    for pol in config.policies {
        engine.load_policy(pol.scope, &pol.source)?;
    }
    Ok(engine)
}

fn map_engine_error(error: EngineError) -> (&'static str, String) {
    let code = match &error {
        EngineError::Fact(_) => "fact_error",
        EngineError::Adjacency(_) => "adjacency_error",
        EngineError::PolicyCompile(_) => "policy_compile_error",
        EngineError::Document(_) => "document_error",
        EngineError::Bundle(_) => "bundle_error",
        EngineError::Clock(_) => "clock_untrusted",
        EngineError::InvalidInput(_) => "invalid_input",
        EngineError::DuplicatePolicy(_) => "duplicate_policy",
        EngineError::PolicyLimitExceeded { .. } => "policy_limit_exceeded",
    };
    (code, error.to_string())
}

fn current_unix_seconds() -> i64 {
    ipe_core::clock::SystemClock.now().unwrap_or(0)
}

enum FrameRead {
    Eof,
    Frame(Vec<u8>),
    TooLarge,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<FrameRead> {
    let mut buf = Vec::new();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return if buf.is_empty() && !oversized {
                Ok(FrameRead::Eof)
            } else if oversized {
                Ok(FrameRead::TooLarge)
            } else {
                Ok(FrameRead::Frame(buf))
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !oversized && buf.len() + pos <= max_bytes {
                buf.extend_from_slice(&available[..pos]);
            } else {
                oversized = true;
            }
            reader.consume(pos + 1);
            return if oversized { Ok(FrameRead::TooLarge) } else { Ok(FrameRead::Frame(buf)) };
        }
        let len = available.len();
        if !oversized && buf.len() + len <= max_bytes {
            buf.extend_from_slice(available);
        } else {
            oversized = true;
        }
        reader.consume(len);
    }
}

pub(crate) async fn serve_stream<R, W>(
    state: Arc<IpcState>,
    reader: R,
    mut writer: W,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buffered = BufReader::new(reader);
    loop {
        let response = match read_bounded_line(&mut buffered, MAX_IPC_FRAME_BYTES).await? {
            FrameRead::Eof => break,
            FrameRead::TooLarge => {
                IpcResponse::err(None, "frame_too_large", "request exceeds maximum frame size")
            },
            FrameRead::Frame(bytes) => {
                let trimmed = trim_ascii_whitespace(&bytes);
                if trimmed.is_empty() {
                    continue;
                }
                state.handle_frame(trimmed)
            },
        };
        let mut out = serde_json::to_vec(&response)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        out.push(b'\n');
        writer.write_all(&out).await?;
        writer.flush().await?;
    }
    Ok(())
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|b| !b.is_ascii_whitespace()).unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(start, |idx| idx + 1);
    &bytes[start..end]
}

pub(crate) async fn serve_stdio(state: Arc<IpcState>) -> std::io::Result<()> {
    serve_stream(state, tokio::io::stdin(), tokio::io::stdout()).await
}

#[cfg(unix)]
pub(crate) async fn serve_unix_socket(
    state: Arc<IpcState>,
    socket_path: &Path,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    if tokio::fs::try_exists(socket_path).await? {
        let meta = tokio::fs::symlink_metadata(socket_path).await?;
        if meta.file_type().is_file() || meta.file_type().is_dir() {
            return Err("refusing to overwrite existing non-socket path".into());
        }
        tokio::fs::remove_file(socket_path).await?;
    }

    let listener = UnixListener::bind(socket_path)?;
    tokio::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600)).await?;

    let mut tasks = JoinSet::new();
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                break;
            }
            accepted = listener.accept() => {
                let (stream, _) = accepted?;
                let conn_state = Arc::clone(&state);
                tasks.spawn(async move {
                    let (read_half, write_half) = stream.into_split();
                    let _ = serve_stream(conn_state, read_half, write_half).await;
                });
            }
            Some(_) = tasks.join_next(), if !tasks.is_empty() => {}
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    let _ = tokio::fs::remove_file(socket_path).await;
    Ok(())
}

#[cfg(test)]
#[path = "ipc_tests.rs"]
mod tests;
