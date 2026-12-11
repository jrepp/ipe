//! Literate, type-safe Rust SDK for the IPE control-plane API.
//!
//! Provides strongly typed fluent builders for integration management, policy
//! authoring, agent test-policy slots, change proposals, and pull-based
//! immutable policy replication.

use reqwest::{header, Method, StatusCode};
use secrecy::{ExposeSecret, SecretString};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt, time::Duration};

#[derive(Debug)]
pub enum ClientError {
    InvalidBaseUrl(String),
    Transport(String),
    Serialization(String),
    Api { status: StatusCode, code: String },
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBaseUrl(u) => write!(f, "invalid control-plane base url: {u}"),
            Self::Transport(e) => write!(f, "control-plane transport error: {e}"),
            Self::Serialization(e) => write!(f, "control-plane serialization error: {e}"),
            Self::Api { status, code } => write!(f, "control-plane API error ({status}): {code}"),
        }
    }
}

impl std::error::Error for ClientError {}

pub type ClientResult<T> = std::result::Result<T, ClientError>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    #[default]
    Shadow,
    Enforce,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplicationStatus {
    #[default]
    Draft,
    Proposed,
    Approved,
    Published,
    Active,
    Superseded,
    Revoked,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Draft,
    Proposed,
    Approved,
    Rejected,
    Published,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PolicySectionRule {
    Modeled { source: String },
    Unsupported { reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicySection {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_pointer: Option<String>,
    pub rule: PolicySectionRule,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExternalPolicyProvenance {
    pub system: String,
    pub locator: String,
    pub source_revision: String,
    pub source_digest: String,
    pub observed_at: i64,
    pub valid_until: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PolicyDocument {
    pub id: String,
    pub title: String,
    pub data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<ExternalPolicyProvenance>,
    pub sections: Vec<PolicySection>,
}

/// Literate builder for constructing a typed [`PolicyDocument`].
pub struct PolicyDocumentBuilder {
    id: String,
    title: String,
    data: Value,
    external: Option<ExternalPolicyProvenance>,
    sections: Vec<PolicySection>,
}

impl PolicyDocumentBuilder {
    pub fn new(id: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            data: json!({"schema": {"type": "record", "fields": {}}, "value": {}}),
            external: None,
            sections: Vec::new(),
        }
    }

    pub fn data(mut self, schema: Value, value: Value) -> Self {
        self.data = json!({"schema": schema, "value": value});
        self
    }

    pub fn external_provenance(mut self, provenance: ExternalPolicyProvenance) -> Self {
        self.external = Some(provenance);
        self
    }

    pub fn modeled_section(
        mut self,
        id: impl Into<String>,
        title: impl Into<String>,
        source: impl Into<String>,
        source_pointer: Option<&str>,
    ) -> Self {
        self.sections.push(PolicySection {
            id: id.into(),
            title: title.into(),
            source_pointer: source_pointer.map(str::to_owned),
            rule: PolicySectionRule::Modeled { source: source.into() },
        });
        self
    }

    pub fn unsupported_section(
        mut self,
        id: impl Into<String>,
        title: impl Into<String>,
        reason: impl Into<String>,
        source_pointer: Option<&str>,
    ) -> Self {
        self.sections.push(PolicySection {
            id: id.into(),
            title: title.into(),
            source_pointer: source_pointer.map(str::to_owned),
            rule: PolicySectionRule::Unsupported { reason: reason.into() },
        });
        self
    }

    pub fn build(self) -> PolicyDocument {
        PolicyDocument {
            id: self.id,
            title: self.title,
            data: self.data,
            external: self.external,
            sections: self.sections,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyTargeting {
    #[serde(default)]
    pub target_tags: BTreeMap<String, String>,
    pub sample_rate_bps: u16,
    pub mode: PolicyMode,
}

impl PolicyTargeting {
    pub fn shadow() -> PolicyTargetingBuilder {
        PolicyTargetingBuilder {
            target_tags: BTreeMap::new(),
            sample_rate_bps: 10_000,
            mode: PolicyMode::Shadow,
        }
    }

    pub fn enforce() -> PolicyTargetingBuilder {
        PolicyTargetingBuilder {
            target_tags: BTreeMap::new(),
            sample_rate_bps: 10_000,
            mode: PolicyMode::Enforce,
        }
    }
}

pub struct PolicyTargetingBuilder {
    target_tags: BTreeMap<String, String>,
    sample_rate_bps: u16,
    mode: PolicyMode,
}

impl PolicyTargetingBuilder {
    pub fn tag(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.target_tags.insert(key.into(), value.into());
        self
    }

    pub fn sample_rate_bps(mut self, bps: u16) -> Self {
        self.sample_rate_bps = bps;
        self
    }

    pub fn build(self) -> PolicyTargeting {
        PolicyTargeting {
            target_tags: self.target_tags,
            sample_rate_bps: self.sample_rate_bps,
            mode: self.mode,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntegrationPackage {
    pub source: String,
    pub operations: Vec<String>,
    pub input: Value,
    pub interval_seconds: u64,
    pub enabled: bool,
    pub fact_ttl_seconds: u64,
    pub output_kinds: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct IntegrationPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub operations: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fact_ttl_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_kinds: Option<Vec<String>>,
}

impl IntegrationPatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn interval_seconds(mut self, seconds: u64) -> Self {
        self.interval_seconds = Some(seconds);
        self
    }

    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = Some(enabled);
        self
    }

    pub fn fact_ttl_seconds(mut self, seconds: u64) -> Self {
        self.fact_ttl_seconds = Some(seconds);
        self
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct AuthoredPolicy {
    pub id: String,
    pub revision: u64,
    pub updated_at: u64,
    pub document: PolicyDocument,
    pub document_digest: String,
    pub published_revision: Option<u64>,
    #[serde(default)]
    pub is_test_policy: bool,
    pub targeting: PolicyTargeting,
    pub replication_status: ReplicationStatus,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ImmutablePolicyRevision {
    pub policy_id: String,
    pub revision: u64,
    pub published_at: u64,
    pub document_digest: String,
    pub targeting: PolicyTargeting,
    pub replication_status: ReplicationStatus,
    pub document: PolicyDocument,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DryRunReport {
    pub run_at: u64,
    pub mode: String,
    pub unsupported_sections: Vec<String>,
    pub data_plane_response: Option<Value>,
    pub ok: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PublishReceipt {
    pub published_at: u64,
    pub target_url: String,
    pub tenant: String,
    pub environment: String,
    pub data_plane_revision: Option<u64>,
    pub document_digest: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ChangeProposal {
    pub id: String,
    pub policy_id: String,
    pub base_revision: u64,
    pub author: String,
    pub rationale: String,
    pub created_at: u64,
    pub status: ProposalStatus,
    pub candidate: PolicyDocument,
    pub candidate_digest: String,
    pub diff_summary: Value,
    pub dry_run: Option<DryRunReport>,
    pub publish_receipt: Option<PublishReceipt>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProposalRequest {
    pub policy_id: String,
    pub base_revision: u64,
    pub author: String,
    pub rationale: String,
    pub candidate: PolicyDocument,
    pub submit: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct DryRunTarget {
    pub data_plane_url: String,
    pub tenant: String,
    pub environment: String,
    pub input: Value,
}

#[derive(Clone, Debug, Serialize)]
pub struct PublishTarget {
    pub data_plane_url: String,
    pub tenant: String,
    pub environment: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

#[derive(Clone, Debug, Serialize)]
pub struct NodeAckRequest {
    pub node_id: String,
    pub tags: BTreeMap<String, String>,
    pub revision: u64,
    pub document_digest: String,
    pub mode: PolicyMode,
    pub sampled_count: u64,
    pub allow_count: u64,
    pub deny_count: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct NodeAckStatus {
    pub node_id: String,
    pub revision: u64,
    pub synced: bool,
    pub sampled_count: u64,
    pub allow_count: u64,
    pub deny_count: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AckResponse {
    pub policy_id: String,
    pub replication_status: ReplicationStatus,
    pub node_acks: BTreeMap<String, NodeAckStatus>,
}

/// Strongly typed HTTP client for the IPE control-plane host.
pub struct ControlPlaneClient {
    base_url: reqwest::Url,
    token: SecretString,
    http: reqwest::Client,
}

impl ControlPlaneClient {
    pub fn new(base_url: impl Into<String>, token: impl Into<String>) -> ClientResult<Self> {
        let raw = base_url.into();
        let parsed =
            reqwest::Url::parse(&raw).map_err(|_| ClientError::InvalidBaseUrl(raw.clone()))?;
        if !matches!(parsed.scheme(), "http" | "https") || parsed.cannot_be_a_base() {
            return Err(ClientError::InvalidBaseUrl(raw));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        Ok(Self {
            base_url: parsed,
            token: SecretString::from(token.into()),
            http,
        })
    }

    fn endpoint(&self, segments: &[&str], query: &[(&str, &str)]) -> ClientResult<reqwest::Url> {
        let mut url = self.base_url.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|()| ClientError::InvalidBaseUrl(self.base_url.to_string()))?;
            path.pop_if_empty();
            path.extend(segments);
        }
        if !query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (k, v) in query {
                pairs.append_pair(k, v);
            }
        }
        Ok(url)
    }

    async fn request_json<B: Serialize, R: DeserializeOwned>(
        &self,
        method: Method,
        segments: &[&str],
        query: &[(&str, &str)],
        body: Option<&B>,
    ) -> ClientResult<R> {
        let url = self.endpoint(segments, query)?;
        let mut req = self.http.request(method, url).bearer_auth(self.token.expose_secret());
        if let Some(payload) = body {
            let bytes = serde_json::to_vec(payload)
                .map_err(|e| ClientError::Serialization(e.to_string()))?;
            req = req.header(header::CONTENT_TYPE, "application/json").body(bytes);
        }
        let resp = req.send().await.map_err(|e| ClientError::Transport(e.to_string()))?;
        let status = resp.status();
        let bytes = resp.bytes().await.map_err(|e| ClientError::Transport(e.to_string()))?;
        if !status.is_success() {
            let code = serde_json::from_slice::<Value>(&bytes)
                .ok()
                .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_owned))
                .unwrap_or_else(|| status.to_string());
            return Err(ClientError::Api { status, code });
        }
        serde_json::from_slice(&bytes).map_err(|e| ClientError::Serialization(e.to_string()))
    }

    // --- Integration CRUD ---

    pub async fn upsert_integration(
        &self,
        id: &str,
        package: &IntegrationPackage,
    ) -> ClientResult<Value> {
        self.request_json(Method::PUT, &["v1", "integrations", id], &[], Some(package))
            .await
    }

    pub async fn get_integration(&self, id: &str) -> ClientResult<Value> {
        self.request_json::<(), _>(Method::GET, &["v1", "integrations", id], &[], None)
            .await
    }

    pub async fn patch_integration(
        &self,
        id: &str,
        patch: &IntegrationPatch,
    ) -> ClientResult<Value> {
        self.request_json(Method::PATCH, &["v1", "integrations", id], &[], Some(patch))
            .await
    }

    pub async fn delete_integration(&self, id: &str) -> ClientResult<Value> {
        self.request_json::<(), _>(Method::DELETE, &["v1", "integrations", id], &[], None)
            .await
    }

    // --- Policy Authoring & Test-Policy Slots ---

    pub async fn upsert_policy(&self, doc: &PolicyDocument) -> ClientResult<AuthoredPolicy> {
        #[derive(Deserialize)]
        struct Resp {
            policy: AuthoredPolicy,
        }
        let resp: Resp = self
            .request_json(Method::PUT, &["v1", "policies", &doc.id], &[], Some(doc))
            .await?;
        Ok(resp.policy)
    }

    pub async fn delete_policy(&self, id: &str) -> ClientResult<()> {
        let _: Value = self
            .request_json::<(), _>(Method::DELETE, &["v1", "policies", id], &[], None)
            .await?;
        Ok(())
    }

    pub async fn upsert_test_policy(
        &self,
        doc: &PolicyDocument,
        targeting: &PolicyTargeting,
    ) -> ClientResult<(AuthoredPolicy, usize)> {
        #[derive(Serialize)]
        struct Body<'a> {
            document: &'a PolicyDocument,
            targeting: &'a PolicyTargeting,
        }
        #[derive(Deserialize)]
        struct Resp {
            policy: AuthoredPolicy,
            max_test_policies: usize,
        }
        let resp: Resp = self
            .request_json(
                Method::PUT,
                &["v1", "test-policies", &doc.id],
                &[],
                Some(&Body { document: doc, targeting }),
            )
            .await?;
        Ok((resp.policy, resp.max_test_policies))
    }

    // --- Change Proposals ---

    pub async fn propose_change(&self, req: &ProposalRequest) -> ClientResult<ChangeProposal> {
        #[derive(Deserialize)]
        struct Resp {
            proposal: ChangeProposal,
        }
        let resp: Resp =
            self.request_json(Method::POST, &["v1", "proposals"], &[], Some(req)).await?;
        Ok(resp.proposal)
    }

    pub async fn dry_run_proposal(
        &self,
        proposal_id: &str,
        target: Option<&DryRunTarget>,
    ) -> ClientResult<ChangeProposal> {
        #[derive(Deserialize)]
        struct Resp {
            proposal: ChangeProposal,
        }
        let resp: Resp = self
            .request_json(Method::POST, &["v1", "proposals", proposal_id, "dry-run"], &[], target)
            .await?;
        Ok(resp.proposal)
    }

    pub async fn approve_proposal(
        &self,
        proposal_id: &str,
        reviewer: &str,
        comment: &str,
    ) -> ClientResult<ChangeProposal> {
        #[derive(Serialize)]
        struct Body<'a> {
            reviewer: &'a str,
            comment: &'a str,
        }
        #[derive(Deserialize)]
        struct Resp {
            proposal: ChangeProposal,
        }
        let resp: Resp = self
            .request_json(
                Method::POST,
                &["v1", "proposals", proposal_id, "approve"],
                &[],
                Some(&Body { reviewer, comment }),
            )
            .await?;
        Ok(resp.proposal)
    }

    pub async fn release_proposal(
        &self,
        proposal_id: &str,
        targeting: &PolicyTargeting,
    ) -> ClientResult<(ChangeProposal, ImmutablePolicyRevision)> {
        #[derive(Serialize)]
        struct Body<'a> {
            targeting: &'a PolicyTargeting,
        }
        #[derive(Deserialize)]
        struct Resp {
            proposal: ChangeProposal,
            immutable_revision: ImmutablePolicyRevision,
        }
        let resp: Resp = self
            .request_json(
                Method::POST,
                &["v1", "proposals", proposal_id, "release"],
                &[],
                Some(&Body { targeting }),
            )
            .await?;
        Ok((resp.proposal, resp.immutable_revision))
    }

    pub async fn publish_proposal(
        &self,
        proposal_id: &str,
        target: &PublishTarget,
    ) -> ClientResult<ChangeProposal> {
        #[derive(Deserialize)]
        struct Resp {
            proposal: ChangeProposal,
        }
        let resp: Resp = self
            .request_json(
                Method::POST,
                &["v1", "proposals", proposal_id, "publish"],
                &[],
                Some(target),
            )
            .await?;
        Ok(resp.proposal)
    }

    // --- Immutable Pull-Based Replication & Node Ack ---

    pub async fn fetch_policies_for_tags(
        &self,
        tags: &BTreeMap<String, String>,
    ) -> ClientResult<Vec<ImmutablePolicyRevision>> {
        #[derive(Deserialize)]
        struct Resp {
            policies: Vec<ImmutablePolicyRevision>,
        }
        let query = tags.iter().map(|(k, v)| format!("{k}:{v}")).collect::<Vec<_>>().join(",");
        let params: Vec<(&str, &str)> =
            if query.is_empty() { Vec::new() } else { vec![("tags", query.as_str())] };
        let resp: Resp = self
            .request_json::<(), _>(Method::GET, &["v1", "policies", "fetch"], &params, None)
            .await?;
        Ok(resp.policies)
    }

    pub async fn get_immutable_revision(
        &self,
        policy_id: &str,
        revision: u64,
    ) -> ClientResult<ImmutablePolicyRevision> {
        #[derive(Deserialize)]
        struct Resp {
            revision: ImmutablePolicyRevision,
        }
        let rev = revision.to_string();
        let resp: Resp = self
            .request_json::<(), _>(
                Method::GET,
                &["v1", "policies", policy_id, "revisions", &rev],
                &[],
                None,
            )
            .await?;
        Ok(resp.revision)
    }

    pub async fn ack_policy(
        &self,
        policy_id: &str,
        ack: &NodeAckRequest,
    ) -> ClientResult<AckResponse> {
        self.request_json(Method::POST, &["v1", "policies", policy_id, "ack"], &[], Some(ack))
            .await
    }

    pub async fn revoke_policy(&self, policy_id: &str) -> ClientResult<ReplicationStatus> {
        #[derive(Deserialize)]
        struct Resp {
            replication_status: ReplicationStatus,
        }
        let resp: Resp = self
            .request_json::<(), _>(
                Method::POST,
                &["v1", "policies", policy_id, "revoke"],
                &[],
                None,
            )
            .await?;
        Ok(resp.replication_status)
    }
}
