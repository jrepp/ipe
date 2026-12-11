//! Streamable HTTP MCP endpoint for the IPE integration control-plane host.
//!
//! Exposes bounded, read-only control-plane inspection tools over `rmcp`'s
//! `StreamableHttpService`. Authentication is enforced by the host router before
//! requests reach this service; no provider credentials are ever returned.

use rmcp::{
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ErrorData, JsonObject,
        ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
        ToolAnnotations,
    },
    schemars,
    service::RequestContext,
    transport::streamable_http_server::{
        session::local::LocalSessionManager, StreamableHttpServerConfig, StreamableHttpService,
    },
    RoleServer, ServerHandler,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

pub(super) type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub(super) trait HostMcpBackend: Send + Sync + 'static {
    fn capabilities(&self) -> Value;
    fn list_integrations(&self) -> BoxFuture<'_, Value>;
    fn list_policies(&self) -> BoxFuture<'_, Value>;
    fn get_policy(&self, policy_id: String) -> BoxFuture<'_, Result<Value, &'static str>>;
    fn fetch_policies_for_tags(&self, tags: BTreeMap<String, String>) -> BoxFuture<'_, Value>;
    fn list_proposals(&self) -> BoxFuture<'_, Value>;
    fn get_integration_records(
        &self,
        integration_id: String,
    ) -> BoxFuture<'_, Result<Value, &'static str>>;
    fn get_integration_runs(
        &self,
        integration_id: String,
    ) -> BoxFuture<'_, Result<Value, &'static str>>;
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct EmptyArguments {}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct PolicyIdArguments {
    /// Policy identifier returned by list_policies.
    #[schemars(regex(pattern = "^[A-Za-z0-9_-]{1,128}$"))]
    policy_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct IntegrationIdArguments {
    /// Integration identifier returned by list_integrations.
    #[schemars(regex(pattern = "^[A-Za-z0-9_-]{1,128}$"))]
    integration_id: String,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct FetchPoliciesArguments {
    /// Optional targeting tags to filter immutable policy revisions (e.g. {"env": "prod"}).
    #[serde(default)]
    tags: BTreeMap<String, String>,
}

fn schema_object<T: schemars::JsonSchema>() -> Arc<JsonObject> {
    let value = serde_json::to_value(schemars::schema_for!(T)).unwrap_or_else(|_| json!({}));
    Arc::new(value.as_object().cloned().unwrap_or_default())
}

fn read_only_tool<T: schemars::JsonSchema>(name: &'static str, description: &'static str) -> Tool {
    Tool::new(name, description, schema_object::<T>())
        .with_annotations(ToolAnnotations::new().read_only(true).open_world(false))
}

fn decode_args<T: serde::de::DeserializeOwned>(
    arguments: Option<JsonObject>,
) -> Result<T, CallToolResult> {
    let value = Value::Object(arguments.unwrap_or_default());
    serde_json::from_value(value)
        .map_err(|_| CallToolResult::structured_error(json!({"error": {"code": "invalid_params"}})))
}

fn wrap_result(result: Result<Value, &'static str>) -> CallToolResult {
    match result {
        Ok(data) => CallToolResult::structured(data),
        Err(code) => CallToolResult::structured_error(json!({"error": {"code": code}})),
    }
}

pub(super) struct HostMcp<B: HostMcpBackend> {
    backend: Arc<B>,
}

impl<B: HostMcpBackend> HostMcp<B> {
    fn new(backend: Arc<B>) -> Self {
        Self { backend }
    }
}

impl<B: HostMcpBackend> ServerHandler for HostMcp<B> {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(rmcp::model::Implementation::new(
                "ipe-integration-host",
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Read-only MCP interface for the IPE policy control plane and integration host. \
                 Credentials remain operator-owned and are never disclosed.",
            )
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(vec![
            read_only_tool::<EmptyArguments>(
                "host_capabilities",
                "List authorized operations, schema versions, and capabilities on this IPE integration host. No credentials are returned.",
            ),
            read_only_tool::<EmptyArguments>(
                "list_integrations",
                "List installed integrations, schedules, record counts, and latest run status.",
            ),
            read_only_tool::<EmptyArguments>(
                "list_policies",
                "List authored policies, revisions, targeting tags, and replication status.",
            ),
            read_only_tool::<PolicyIdArguments>(
                "get_policy",
                "Get full detail for one authored policy by policy_id.",
            ),
            read_only_tool::<FetchPoliciesArguments>(
                "fetch_policies_for_tags",
                "Fetch active immutable policy revisions matching the supplied node targeting tags.",
            ),
            read_only_tool::<EmptyArguments>(
                "list_proposals",
                "List policy change proposals and their review, release, and publication lifecycle states.",
            ),
            read_only_tool::<IntegrationIdArguments>(
                "get_integration_records",
                "Inspect captured records and expiry status for one installed integration.",
            ),
            read_only_tool::<IntegrationIdArguments>(
                "get_integration_runs",
                "Inspect bounded execution history and diagnostics for one installed integration.",
            ),
        ]))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let result = match request.name.as_ref() {
            "host_capabilities" => match decode_args::<EmptyArguments>(request.arguments) {
                Ok(_) => CallToolResult::structured(self.backend.capabilities()),
                Err(err) => err,
            },
            "list_integrations" => match decode_args::<EmptyArguments>(request.arguments) {
                Ok(_) => CallToolResult::structured(self.backend.list_integrations().await),
                Err(err) => err,
            },
            "list_policies" => match decode_args::<EmptyArguments>(request.arguments) {
                Ok(_) => CallToolResult::structured(self.backend.list_policies().await),
                Err(err) => err,
            },
            "get_policy" => match decode_args::<PolicyIdArguments>(request.arguments) {
                Ok(args) => wrap_result(self.backend.get_policy(args.policy_id).await),
                Err(err) => err,
            },
            "fetch_policies_for_tags" => {
                match decode_args::<FetchPoliciesArguments>(request.arguments) {
                    Ok(args) => CallToolResult::structured(
                        self.backend.fetch_policies_for_tags(args.tags).await,
                    ),
                    Err(err) => err,
                }
            },
            "list_proposals" => match decode_args::<EmptyArguments>(request.arguments) {
                Ok(_) => CallToolResult::structured(self.backend.list_proposals().await),
                Err(err) => err,
            },
            "get_integration_records" => {
                match decode_args::<IntegrationIdArguments>(request.arguments) {
                    Ok(args) => {
                        wrap_result(self.backend.get_integration_records(args.integration_id).await)
                    },
                    Err(err) => err,
                }
            },
            "get_integration_runs" => {
                match decode_args::<IntegrationIdArguments>(request.arguments) {
                    Ok(args) => {
                        wrap_result(self.backend.get_integration_runs(args.integration_id).await)
                    },
                    Err(err) => err,
                }
            },
            _ => return Err(ErrorData::invalid_params("unknown_tool", None)),
        };
        Ok(CallToolResponse::from(result))
    }
}

pub(super) fn service<B: HostMcpBackend>(
    backend: Arc<B>,
) -> StreamableHttpService<HostMcp<B>, LocalSessionManager> {
    let config = StreamableHttpServerConfig::default();
    StreamableHttpService::new(
        move || Ok(HostMcp::new(backend.clone())),
        Default::default(),
        config,
    )
}
