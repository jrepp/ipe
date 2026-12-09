//! Versioned domain records. Raw provider JSON is evidence, never an implicit rule.
use super::{digest, Result};
use rmcp::schemars;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub(super) const VERSION: u16 = 1;
pub(super) const KINDS: &[&str] = &[
    "definition",
    "evidence",
    "constraint",
    "invocation",
    "fact",
    "outcome",
    "association",
    "governance",
];

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Model {
    #[schemars(range(min = 1, max = 2))]
    pub schema_version: u16,
    pub scope: String,
    pub claim: Claim,
    pub entity: Entity,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Claim {
    Declared,
    ProviderReported,
    Inferred,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct DefinitionId {
    pub namespace: String,
    pub resource: String,
    pub path: String,
}
impl DefinitionId {
    pub fn key(&self) -> String {
        format!("definition:{}", json!([self.namespace, self.resource, self.path]))
    }
    fn validate(&self) -> bool {
        text(&self.namespace) && text(&self.resource) && text(&self.path)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Source {
    pub definition: DefinitionId,
    pub revision: String,
    pub pointer: String,
}
impl Source {
    pub(super) fn validate(&self) -> bool {
        self.definition.validate() && text(&self.revision) && pointer(&self.pointer)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ControlId {
    pub namespace: String,
    pub resource: String,
    pub operation: String,
    pub local_id: String,
}
impl ControlId {
    pub fn key(&self) -> String {
        format!(
            "control:{}",
            json!([self.namespace, self.resource, self.operation, self.local_id])
        )
    }
    fn validate(&self) -> bool {
        text(&self.namespace)
            && text(&self.resource)
            && text(&self.operation)
            && text(&self.local_id)
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecutionId {
    pub namespace: String,
    pub resource: String,
    pub run: String,
    pub attempt: u32,
    pub job: Option<String>,
    pub step: Option<u32>,
}
impl ExecutionId {
    pub fn key(&self) -> String {
        format!(
            "execution:{}",
            json!([self.namespace, self.resource, self.run, self.attempt, self.job, self.step])
        )
    }
    fn validate(&self) -> bool {
        text(&self.namespace)
            && text(&self.resource)
            && text(&self.run)
            && self.attempt > 0
            && self.job.as_ref().is_none_or(|s| text(s))
            && self.step.is_none_or(|s| s > 0 && self.job.is_some())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Input {
    pub name: String,
    pub required: Option<bool>,
    pub default: Option<Value>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Condition {
    pub dialect: String,
    pub expression: Option<String>,
    /// Omitted expressions do not grant applicability; provider defaults need context.
    pub default_behavior: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct FactQuery {
    pub subject: String,
    pub predicate: String,
    pub expected: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NextObservation {
    pub operation: String,
    pub reason: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Obligation {
    pub id: String,
    pub description: String,
    pub requirement: Requirement,
    pub next_observation: Option<NextObservation>,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Requirement {
    Fact { query: FactQuery },
    Opaque { reason: String },
    Permission { requested: Value },
    Environment { reference: Value },
    Dependency { control: ControlId },
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub name: String,
    pub origin: BindingOrigin,
    pub value: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum BindingOrigin {
    Caller,
    DeclaredDefault,
    Absent,
    Expression,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Resolution {
    Resolved,
    Candidate,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ExecutionStatus {
    Queued,
    InProgress,
    Completed,
    Unknown,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum EvidenceMethod {
    ProviderDocument,
    LexicalClue,
    SourceExcerpt,
}

// Governance description records. Source-backed external descriptions;
// they never grant authority.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Id {
    pub namespace: String,
    pub authority: String,
    pub local_id: String,
}
impl Id {
    fn validate(&self) -> bool {
        text(&self.namespace) && text(&self.authority) && text(&self.local_id)
    }
}

macro_rules! enumeration {
    ($name:ident { $($variant:ident),+ }) => {
        #[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
        #[serde(rename_all = "snake_case")]
        pub(super) enum $name { $($variant),+ }
    };
}
enumeration!(Kind {
    Policy,
    Contract,
    Control,
    Handoff,
    Principal,
    RoleAssignment,
    ContactMethod
});
enumeration!(PrincipalKind { Human, Service, Group, Role, Unknown });
enumeration!(Relationship {
    Membership,
    Responsibility,
    ApprovalAuthority,
    Delegation
});
enumeration!(ContactKind {
    Email,
    ProviderProfile,
    TeamChannel,
    TicketQueue,
    OnCall
});
enumeration!(Availability { Available, Unavailable, Unknown });

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    pub kind: Kind,
    pub id: Id,
    pub source_revision: Option<String>,
    pub resolution: Resolution,
}
impl Reference {
    fn validate(&self) -> bool {
        self.id.validate()
            && self.source_revision.as_ref().is_none_or(|s| text(s))
            && (self.resolution != Resolution::Resolved || self.source_revision.is_some())
    }
    pub fn matches(&self, target: &GovernanceRecord) -> bool {
        self.kind == target.kind()
            && self.id == *target.id()
            && self.source_revision.as_deref() == Some(target.source().revision.as_str())
    }
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct NamedRequirement {
    pub id: String,
    pub description: String,
    pub specification: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum GovernanceRecord {
    Policy {
        id: Id,
        source: Source,
        title: String,
        authority: Reference,
        subjects: Vec<String>,
        requirements: Vec<NamedRequirement>,
    },
    Contract {
        id: Id,
        source: Source,
        title: String,
        parties: Vec<Reference>,
        subjects: Vec<String>,
        requirements: Vec<NamedRequirement>,
    },
    Control {
        id: Id,
        source: Source,
        title: String,
        governing_rules: Vec<Reference>,
        mechanism: String,
    },
    Handoff {
        id: Id,
        source: Source,
        title: String,
        policy: Reference,
        from: Reference,
        to: Reference,
        trigger: String,
        required_action: String,
        completion: String,
        continuation: String,
    },
    Principal {
        id: Id,
        source: Source,
        title: String,
        principal_kind: PrincipalKind,
    },
    RoleAssignment {
        id: Id,
        source: Source,
        principal: Reference,
        role: Reference,
        relationship: Relationship,
        valid_from: Option<u64>,
        valid_until: Option<u64>,
    },
    ContactMethod {
        id: Id,
        source: Source,
        owner: Reference,
        channel: ContactKind,
        endpoint: Option<String>,
        availability: Availability,
        purpose: String,
        valid_until: Option<u64>,
    },
}
impl GovernanceRecord {
    pub fn kind(&self) -> Kind {
        match self {
            Self::Policy { .. } => Kind::Policy,
            Self::Contract { .. } => Kind::Contract,
            Self::Control { .. } => Kind::Control,
            Self::Handoff { .. } => Kind::Handoff,
            Self::Principal { .. } => Kind::Principal,
            Self::RoleAssignment { .. } => Kind::RoleAssignment,
            Self::ContactMethod { .. } => Kind::ContactMethod,
        }
    }
    pub fn id(&self) -> &Id {
        match self {
            Self::Policy { id, .. }
            | Self::Contract { id, .. }
            | Self::Control { id, .. }
            | Self::Handoff { id, .. }
            | Self::Principal { id, .. }
            | Self::RoleAssignment { id, .. }
            | Self::ContactMethod { id, .. } => id,
        }
    }
    pub fn source(&self) -> &Source {
        match self {
            Self::Policy { source, .. }
            | Self::Contract { source, .. }
            | Self::Control { source, .. }
            | Self::Handoff { source, .. }
            | Self::Principal { source, .. }
            | Self::RoleAssignment { source, .. }
            | Self::ContactMethod { source, .. } => source,
        }
    }
    pub fn logical_key(&self) -> String {
        let id = self.id();
        format!("governance:{}", json!([self.kind(), id.namespace, id.authority, id.local_id]))
    }
    pub fn valid_until(&self) -> Option<u64> {
        match self {
            Self::RoleAssignment { valid_until, .. } | Self::ContactMethod { valid_until, .. } => {
                *valid_until
            },
            _ => None,
        }
    }
    pub fn is_temporal(&self) -> bool {
        matches!(self, Self::RoleAssignment { .. } | Self::ContactMethod { .. })
    }
    pub fn references(&self) -> Vec<&Reference> {
        match self {
            Self::Policy { authority, .. } => vec![authority],
            Self::Contract { parties, .. } => parties.iter().collect(),
            Self::Control { governing_rules, .. } => governing_rules.iter().collect(),
            Self::Handoff { policy, from, to, .. } => vec![policy, from, to],
            Self::Principal { .. } => vec![],
            Self::RoleAssignment { principal, role, .. } => vec![principal, role],
            Self::ContactMethod { owner, .. } => vec![owner],
        }
    }
    pub fn validate(&self) -> bool {
        let refs = self.references();
        self.id().validate()
            && self.source().validate()
            && refs.len() <= 128
            && refs.iter().all(|r| r.validate())
            && match self {
                Self::Policy {
                    title, authority, subjects, requirements, ..
                } => {
                    valid_subjects(subjects)
                        && text(title)
                        && authority.kind == Kind::Principal
                        && valid_requirements(requirements)
                },
                Self::Contract {
                    title, parties, subjects, requirements, ..
                } => {
                    valid_subjects(subjects)
                        && text(title)
                        && parties.len() >= 2
                        && {
                            let mut seen = std::collections::HashSet::new();
                            parties.iter().all(|r| {
                                seen.insert(serde_json::to_string(&r.id).unwrap_or_default())
                            })
                        }
                        && parties.iter().all(|r| r.kind == Kind::Principal)
                        && valid_requirements(requirements)
                },
                Self::Control { title, governing_rules, mechanism, .. } => {
                    text(title)
                        && text(mechanism)
                        && governing_rules
                            .iter()
                            .all(|r| matches!(r.kind, Kind::Policy | Kind::Contract))
                },
                Self::Handoff {
                    title,
                    policy,
                    from,
                    to,
                    trigger,
                    required_action,
                    completion,
                    continuation,
                    ..
                } => {
                    text(title)
                        && policy.kind == Kind::Policy
                        && from.kind == Kind::Principal
                        && to.kind == Kind::Principal
                        && [trigger, required_action, completion, continuation]
                            .iter()
                            .all(|s| text(s))
                },
                Self::Principal { title, .. } => text(title),
                Self::RoleAssignment {
                    principal, role, valid_from, valid_until, ..
                } => {
                    principal.kind == Kind::Principal
                        && role.kind == Kind::Principal
                        && valid_from.zip(*valid_until).is_none_or(|(a, b)| a < b)
                },
                Self::ContactMethod {
                    owner, endpoint, availability, purpose, ..
                } => {
                    owner.kind == Kind::Principal
                        && text(purpose)
                        && (*availability != Availability::Available || endpoint.is_some())
                        && endpoint.as_ref().is_none_or(|s| valid_endpoint(s))
                },
            }
    }
}
fn valid_requirements(items: &[NamedRequirement]) -> bool {
    let mut ids = std::collections::HashSet::new();
    items.len() <= 128
        && items.iter().all(|r| {
            text(&r.id) && ids.insert(&r.id) && text(&r.description) && text(&r.specification)
        })
}
fn valid_endpoint(s: &str) -> bool {
    if !text(s) || s.chars().any(char::is_whitespace) {
        return false;
    }
    if s.contains("://") {
        reqwest::Url::parse(s).is_ok_and(|u| {
            u.scheme() == "https"
                && u.username().is_empty()
                && u.password().is_none()
                && u.query().is_none()
                && u.fragment().is_none()
        })
    } else {
        !s.contains(':') && !s.starts_with("//")
    }
}

fn valid_subjects(items: &[String]) -> bool {
    let mut seen = std::collections::HashSet::new();
    items.len() <= 128 && items.iter().all(|s| text(s) && seen.insert(s))
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Entity {
    Governance {
        record: Box<GovernanceRecord>,
    },
    Definition {
        source: Source,
        title: String,
        inputs: Vec<Input>,
        outputs: Vec<String>,
    },
    Evidence {
        source: Source,
        method: EvidenceMethod,
        description: String,
    },
    Constraint {
        control: ControlId,
        source: Source,
        title: String,
        actor_context: String,
        applicability: Condition,
        obligations: Vec<Obligation>,
        dependencies: Vec<ControlId>,
        enforcer: String,
    },
    Invocation {
        parent: Source,
        callee: Option<Source>,
        requested: String,
        resolution: Resolution,
        bindings: Vec<Binding>,
    },
    Fact {
        subject: String,
        predicate: String,
        value: Value,
        authority: String,
        execution: Option<ExecutionId>,
    },
    Association {
        subject: String,
        predicate: String,
        target: String,
        context: std::collections::BTreeMap<String, String>,
        authority: String,
        resolution: Resolution,
    },
    Outcome {
        execution: ExecutionId,
        definition: Source,
        title: String,
        status: ExecutionStatus,
        conclusion: Option<String>,
        duration_ms: Option<u64>,
        started_at: Option<String>,
        completed_at: Option<String>,
        declaration_candidates: Vec<ControlId>,
        correlation: Resolution,
    },
}
fn text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 2048 && !s.chars().any(char::is_control)
}
fn pointer(s: &str) -> bool {
    s.is_empty() || s.starts_with('/') && text(s)
}
fn unique<'a>(items: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = std::collections::HashSet::new();
    items.into_iter().all(|s| text(s) && seen.insert(s))
}
impl Model {
    pub fn kind(&self) -> &'static str {
        match self.entity {
            Entity::Governance { .. } => "governance",
            Entity::Definition { .. } => "definition",
            Entity::Evidence { .. } => "evidence",
            Entity::Constraint { .. } => "constraint",
            Entity::Invocation { .. } => "invocation",
            Entity::Fact { .. } => "fact",
            Entity::Association { .. } => "association",
            Entity::Outcome { .. } => "outcome",
        }
    }
    pub fn logical_key(&self) -> String {
        match &self.entity {
            Entity::Governance { record } => record.logical_key(),
            Entity::Definition { source, .. } => source.definition.key(),
            Entity::Evidence { source, method, .. } => {
                format!("evidence:{}", json!([source.definition, source.pointer, method]))
            },
            Entity::Constraint { control, .. } => control.key(),
            Entity::Invocation { parent, .. } => {
                format!("invocation:{}", json!([parent.definition, parent.pointer]))
            },
            Entity::Fact { subject, predicate, .. } => {
                format!("fact:{}", json!([subject, predicate]))
            },
            Entity::Association {
                subject,
                predicate,
                target,
                context,
                authority,
                ..
            } => {
                format!("association:{}", json!([subject, predicate, target, context, authority]))
            },
            Entity::Outcome { execution, .. } => execution.key(),
        }
    }
    pub fn key(&self) -> String {
        let source = match &self.entity {
            Entity::Governance { record } => Some(record.source()),
            Entity::Definition { source, .. }
            | Entity::Evidence { source, .. }
            | Entity::Constraint { source, .. } => Some(source),
            Entity::Invocation { parent, .. } => Some(parent),
            _ => None,
        };
        source.map_or_else(
            || self.logical_key(),
            |s| format!("revision:{}", json!([self.logical_key(), s.revision])),
        )
    }
    pub fn revision(&self, adapter_digest: &str) -> Result<String> {
        let bytes =
            serde_json::to_vec(&json!([adapter_digest, self])).map_err(|_| "invalid_model")?;
        Ok(digest(&bytes))
    }
    pub fn validate(&self) -> Result<()> {
        let version = if matches!(self.entity, Entity::Governance { .. }) { 2 } else { VERSION };
        if self.schema_version != version || !text(&self.scope) {
            return Err("unsupported_model_schema");
        }
        let valid = match &self.entity {
            Entity::Governance { record } => {
                record.validate() && matches!(self.claim, Claim::Declared | Claim::ProviderReported)
            },
            Entity::Definition { source, title, inputs, outputs } => {
                source.validate()
                    && source.pointer.is_empty()
                    && text(title)
                    && inputs.len() <= 128
                    && outputs.len() <= 128
                    && unique(inputs.iter().map(|i| i.name.as_str()))
                    && unique(outputs.iter().map(String::as_str))
                    && self.claim == Claim::Declared
            },
            Entity::Evidence { source, description, .. } => {
                source.validate()
                    && text(description)
                    && matches!(
                        self.claim,
                        Claim::Declared | Claim::Inferred | Claim::ProviderReported
                    )
            },
            Entity::Constraint {
                control,
                source,
                title,
                actor_context,
                applicability,
                obligations,
                dependencies,
                enforcer,
            } => {
                control.validate()
                    && source.validate()
                    && text(title)
                    && text(actor_context)
                    && text(enforcer)
                    && text(&applicability.dialect)
                    && text(&applicability.default_behavior)
                    && applicability.expression.as_ref().is_none_or(|s| text(s))
                    && obligations.len() <= 128
                    && dependencies.len() <= 64
                    && dependencies.iter().all(ControlId::validate)
                    && unique(obligations.iter().map(|o| o.id.as_str()))
                    && obligations.iter().all(|o| {
                        text(&o.description)
                            && o.next_observation
                                .as_ref()
                                .is_none_or(|n| super::name(&n.operation) && text(&n.reason))
                            && match &o.requirement {
                                Requirement::Fact { query } => {
                                    text(&query.subject) && text(&query.predicate)
                                },
                                Requirement::Opaque { reason } => text(reason),
                                Requirement::Permission { requested } => {
                                    requested.is_object()
                                        || requested.is_string()
                                        || requested.is_null()
                                },
                                Requirement::Environment { reference } => {
                                    reference.is_object() || reference.is_string()
                                },
                                Requirement::Dependency { control } => control.validate(),
                            }
                    })
                    && matches!(
                        self.claim,
                        Claim::Declared | Claim::ProviderReported | Claim::Unknown
                    )
            },
            Entity::Invocation {
                parent,
                callee,
                requested,
                resolution,
                bindings,
            } => {
                parent.validate()
                    && text(requested)
                    && !parent.pointer.is_empty()
                    && callee.as_ref().is_none_or(Source::validate)
                    && (*resolution != Resolution::Resolved || callee.is_some())
                    && bindings.len() <= 128
                    && unique(bindings.iter().map(|b| b.name.as_str()))
                    && matches!(self.claim, Claim::Declared | Claim::Inferred | Claim::Unknown)
            },
            Entity::Fact {
                subject, predicate, authority, execution, ..
            } => {
                text(subject)
                    && text(predicate)
                    && text(authority)
                    && execution.as_ref().is_none_or(|e| e.validate() && e.key() == *subject)
                    && self.claim == Claim::ProviderReported
            },
            Entity::Association {
                subject,
                predicate,
                target,
                context,
                authority,
                resolution,
            } => {
                text(subject)
                    && text(predicate)
                    && text(target)
                    && text(authority)
                    && context.len() <= 8
                    && context.iter().all(|(k, v)| text(k) && text(v))
                    && matches!(self.claim, Claim::ProviderReported | Claim::Inferred)
                    && (*resolution != Resolution::Resolved
                        || self.claim == Claim::ProviderReported)
            },
            Entity::Outcome {
                execution,
                definition,
                title,
                status,
                conclusion,
                started_at,
                completed_at,
                declaration_candidates,
                correlation,
                ..
            } => {
                execution.validate() && definition.validate() && text(title)
                    && conclusion.as_ref().is_none_or(|s|text(s))
                    && (*status == ExecutionStatus::Completed || conclusion.is_none())
                    && started_at.as_ref().is_none_or(|s|text(s)) && completed_at.as_ref().is_none_or(|s|text(s))
                    && declaration_candidates.len() <= 64 && declaration_candidates.iter().all(ControlId::validate)
                    // A provider-specific display-name join is never silently upgraded.
                    && *correlation != Resolution::Resolved && self.claim == Claim::ProviderReported
            },
        };
        if !valid || self.key().len() > 8192 {
            return Err("invalid_model");
        }
        Ok(())
    }
}

/// A resolved call must link to a definition actually captured in this transaction.
pub(super) fn validate_graph(records: &[super::Record]) -> Result<()> {
    for record in records {
        if let Some(Model {
            entity: Entity::Governance { record: governance },
            ..
        }) = &record.model
        {
            if let GovernanceRecord::RoleAssignment { role, .. } = governance.as_ref() {
                if role.resolution == Resolution::Resolved && records.iter().any(|r| matches!(&r.model,
                    Some(Model { entity: Entity::Governance { record: target }, .. })
                    if role.matches(target) && !matches!(target.as_ref(), GovernanceRecord::Principal { principal_kind: PrincipalKind::Role | PrincipalKind::Group, .. }))) {
                    return Err("invalid_governance_role_target");
                }
            }
            for reference in governance.references() {
                if reference.resolution == Resolution::Resolved && !records.iter().any(|r| matches!(&r.model, Some(Model {entity: Entity::Governance {record: target}, ..}) if reference.matches(target))) {
                    return Err("resolved_governance_missing");
                }
            }
        }
        if let Some(Model {
            entity:
                Entity::Invocation {
                    callee: Some(callee),
                    resolution: Resolution::Resolved,
                    ..
                },
            ..
        }) = &record.model
        {
            if !records.iter().any(|r|matches!(&r.model,Some(Model {entity:Entity::Definition {source,..},..}) if source.definition==callee.definition && source.revision==callee.revision)) {
                return Err("resolved_definition_missing");
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn source(revision: &str, pointer: &str) -> Source {
        Source {
            definition: DefinitionId {
                namespace: "github".into(),
                resource: "org/repo".into(),
                path: ".github/workflows/docs.yml".into(),
            },
            revision: revision.into(),
            pointer: pointer.into(),
        }
    }
    #[test]
    fn stable_controls_have_distinct_revisions_and_calls_have_distinct_identities() {
        let first = Model {
            schema_version: 1,
            scope: "docs".into(),
            claim: Claim::Declared,
            entity: Entity::Invocation {
                parent: source("commit-a", "/jobs/build/steps/0"),
                callee: Some(source("action-sha", "")),
                requested: "action@v1".into(),
                resolution: Resolution::Resolved,
                bindings: vec![],
            },
        };
        first.validate().unwrap();
        let mut next = first.clone();
        if let Entity::Invocation { parent, .. } = &mut next.entity {
            parent.revision = "commit-b".into();
        }
        assert_eq!(first.logical_key(), next.logical_key());
        assert_ne!(first.key(), next.key());
        assert_ne!(first.revision("mapping-a").unwrap(), next.revision("mapping-a").unwrap());
        assert_ne!(first.revision("mapping-a").unwrap(), first.revision("mapping-b").unwrap());
        if let Entity::Invocation { parent, .. } = &mut next.entity {
            parent.pointer = "/jobs/build/steps/1".into();
        }
        assert_ne!(first.key(), next.key());
        let execution = ExecutionId {
            namespace: "github".into(),
            resource: "org/repo".into(),
            run: "42".into(),
            attempt: 1,
            job: Some("7".into()),
            step: None,
        };
        let mut retry = execution.clone();
        retry.attempt = 2;
        assert_ne!(execution.key(), retry.key());
    }
    #[test]
    fn schema_rejects_unknown_fields_unsupported_versions_and_inferred_facts() {
        let value = json!({"schema_version":1,"scope":"test","claim":"provider_reported","entity":{"kind":"fact","subject":"job:1","predicate":"conclusion","value":"success","authority":"github","execution":null}});
        let valid: Model = serde_json::from_value(value.clone()).unwrap();
        valid.validate().unwrap();
        let mut bad = value.clone();
        bad["entity"]["secret_override"] = json!(true);
        assert!(serde_json::from_value::<Model>(bad).is_err());
        let mut bad = valid.clone();
        bad.schema_version = 2;
        assert!(bad.validate().is_err());
        let mut bad = valid;
        bad.claim = Claim::Inferred;
        assert!(bad.validate().is_err());
    }
}

#[cfg(test)]
mod governance_tests {
    use super::*;
    use super::{validate_graph, Claim, Entity, Model};
    fn principal() -> serde_json::Value {
        json!({"type":"principal","id":{"namespace":"fixture","authority":"directory","local_id":"reviewer"},"source":{"definition":{"namespace":"fixture","resource":"directory","path":"roles"},"revision":"r1","pointer":"/0"},"title":"Release reviewer","principal_kind":"role"})
    }
    fn model(record: serde_json::Value) -> Model {
        serde_json::from_value(json!({"schema_version":2,"scope":"release","claim":"provider_reported","entity":{"kind":"governance","record":record}})).unwrap()
    }
    fn reference() -> serde_json::Value {
        json!({"kind":"principal","id":principal()["id"],"source_revision":"r1","resolution":"resolved"})
    }
    fn policy() -> serde_json::Value {
        json!({"type":"policy","id":{"namespace":"fixture","authority":"policy","local_id":"release"},"source":principal()["source"],"title":"Release approval","authority":reference(),"subjects":["provider:release"],"requirements":[{"id":"approval","description":"Reviewer approval","specification":"One reviewer must approve"}]})
    }
    fn stored(model: Model) -> super::super::Record {
        super::super::Record {
            kind: model.kind().into(),
            key: model.key(),
            revision_id: model.revision("collector").unwrap(),
            model: Some(model),
            data: json!({}),
            receipts: vec!["receipt".into()],
            source_evidence: vec![],
            observed_at: 1,
            expires_at: None,
            run_id: 1,
            adapter_digest: "collector".into(),
        }
    }
    #[test]
    fn unknown_principal_kind_does_not_assert_a_human_identity() {
        let mut account = principal();
        account["principal_kind"] = json!("unknown");
        let account = model(account);
        account.validate().unwrap();
        assert_eq!(
            serde_json::to_value(account).unwrap()["entity"]["record"]["principal_kind"],
            json!("unknown")
        );
    }
    #[test]
    fn governance_versions_and_source_revisions_remain_explicit() {
        let a = model(policy());
        a.validate().unwrap();
        let mut changed = policy();
        changed["source"]["revision"] = json!("r2");
        let b = model(changed);
        assert_eq!(a.logical_key(), b.logical_key());
        assert_ne!(a.key(), b.key());
        let mut old = a.clone();
        old.schema_version = 1;
        assert_eq!(old.validate(), Err("unsupported_model_schema"));
        let mut inferred = a;
        inferred.claim = Claim::Inferred;
        assert_eq!(inferred.validate(), Err("invalid_model"));
        let mut unknown = policy();
        unknown["secret"] = json!(true);
        assert!(serde_json::from_value::<GovernanceRecord>(unknown).is_err());
    }
    #[test]
    fn resolved_references_require_exact_captured_source_revision() {
        let owner = stored(model(principal()));
        let rule = stored(model(policy()));
        assert!(validate_graph(&[owner.clone(), rule.clone()]).is_ok());
        assert_eq!(validate_graph(std::slice::from_ref(&rule)), Err("resolved_governance_missing"));
        let mut stale = principal();
        stale["source"]["revision"] = json!("r2");
        assert_eq!(
            validate_graph(&[stored(model(stale)), rule]),
            Err("resolved_governance_missing")
        );
        let mut candidate = policy();
        candidate["authority"]["resolution"] = json!("candidate");
        candidate["authority"]["source_revision"] = serde_json::Value::Null;
        let candidate = model(candidate);
        candidate.validate().unwrap();
        assert!(validate_graph(&[stored(candidate)]).is_ok());
        let mut unpinned = policy();
        unpinned["authority"]["source_revision"] = serde_json::Value::Null;
        assert_eq!(model(unpinned).validate(), Err("invalid_model"));
    }
    #[test]
    fn contact_routes_are_data_with_safe_bounds_and_no_credential_urls() {
        for endpoint in
            ["reviewer@example.test", "https://example.test/teams/reviewers", "queue/release"]
        {
            assert!(valid_endpoint(endpoint));
        }
        for endpoint in [
            "https://token@example.test/profile",
            "https://example.test/profile?token=secret",
            "javascript:alert(1)",
            "//token@example.test",
            "a\nb",
        ] {
            assert!(!valid_endpoint(endpoint));
        }
        let contact = json!({"type":"contact_method","id":principal()["id"],"source":principal()["source"],"owner":reference(),"channel":"email","endpoint":null,"availability":"available","purpose":"Approval request","valid_until":null});
        assert!(model(contact.clone()).validate().is_err());
        let mut unknown = contact;
        unknown["availability"] = json!("unknown");
        let unknown = model(unknown);
        unknown.validate().unwrap();
        if let Entity::Governance { record } = unknown.entity {
            assert!(record.is_temporal());
        } else {
            panic!("governance expected");
        }
    }
    #[test]
    fn parties_are_distinct_and_role_targets_are_roles_or_groups() {
        let contract = json!({"type":"contract","id":principal()["id"],"source":principal()["source"],"title":"Release contract","subjects":[],"parties":[reference(),reference()],"requirements":[]});
        assert!(model(contract).validate().is_err());
        let assignment = json!({"type":"role_assignment","id":principal()["id"],"source":principal()["source"],"principal":reference(),"role":reference(),"relationship":"membership","valid_from":1,"valid_until":20});
        let assignment = model(assignment);
        assignment.validate().unwrap();
        if let Entity::Governance { record } = &assignment.entity {
            assert_eq!(record.valid_until(), Some(20));
        }
        assert!(validate_graph(&[stored(assignment.clone()), stored(model(principal()))]).is_ok());
        let mut human = principal();
        human["principal_kind"] = json!("human");
        assert_eq!(
            validate_graph(&[stored(assignment), stored(model(human))]),
            Err("invalid_governance_role_target")
        );
    }
    #[test]
    fn duplicate_requirements_and_inverted_validity_are_rejected() {
        let mut rule = policy();
        let duplicate = rule["requirements"][0].clone();
        rule["requirements"].as_array_mut().unwrap().push(duplicate);
        assert!(model(rule).validate().is_err());
        let assignment = json!({"type":"role_assignment","id":principal()["id"],"source":principal()["source"],"principal":reference(),"role":reference(),"relationship":"approval_authority","valid_from":20,"valid_until":10});
        assert!(model(assignment).validate().is_err());
    }
}
