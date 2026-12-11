//! Control-plane policy authoring, change proposals, dry-run reports, and
//! controlled data-plane publication tracking.
//!
//! Review or proposal creation never activates enforcement. Only an explicitly
//! `Approved` proposal can be published to a data-plane scope.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};

const MAX_POLICIES: usize = 64;
pub(super) const MAX_TEST_POLICIES: usize = 16;
const MAX_PROPOSALS: usize = 128;
const MAX_SECTIONS: usize = 64;
const MAX_DOCUMENT_BYTES: usize = 128 * 1024;
const MAX_NODE_ACKS: usize = 128;
const MAX_TARGET_TAGS: usize = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PolicyMode {
    #[default]
    Shadow,
    Enforce,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReplicationStatus {
    #[default]
    Draft,
    Proposed,
    Approved,
    Published,
    Active,
    Superseded,
    Revoked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyTargeting {
    #[serde(default)]
    pub target_tags: BTreeMap<String, String>,
    /// Basis points (0..=10000; 10000 = 100%).
    #[serde(default = "default_sample_rate_bps")]
    pub sample_rate_bps: u16,
    #[serde(default)]
    pub mode: PolicyMode,
}

const fn default_sample_rate_bps() -> u16 {
    10_000
}

impl Default for PolicyTargeting {
    fn default() -> Self {
        Self {
            target_tags: BTreeMap::new(),
            sample_rate_bps: default_sample_rate_bps(),
            mode: PolicyMode::Shadow,
        }
    }
}

impl PolicyTargeting {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.sample_rate_bps > 10_000 || self.target_tags.len() > MAX_TARGET_TAGS {
            return Err("invalid_targeting");
        }
        for (k, v) in &self.target_tags {
            if k.trim().is_empty() || v.trim().is_empty() || k.len() > 64 || v.len() > 64 {
                return Err("invalid_targeting");
            }
        }
        Ok(())
    }

    pub fn matches(&self, node_tags: &BTreeMap<String, String>) -> bool {
        self.target_tags.iter().all(|(k, v)| node_tags.get(k).is_some_and(|nv| nv == v))
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ImmutablePolicyRevision {
    pub policy_id: String,
    pub revision: u64,
    pub published_at: u64,
    pub document_digest: String,
    pub targeting: PolicyTargeting,
    pub replication_status: ReplicationStatus,
    pub document: PolicyDocumentDraft,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct NodeAck {
    pub node_id: String,
    #[serde(default)]
    pub tags: BTreeMap<String, String>,
    pub revision: u64,
    pub document_digest: String,
    pub mode: PolicyMode,
    #[serde(default)]
    pub sampled_count: u64,
    #[serde(default)]
    pub allow_count: u64,
    #[serde(default)]
    pub deny_count: u64,
    pub last_seen_at: u64,
    pub synced: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum PolicySectionRule {
    Modeled { source: String },
    Unsupported { reason: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicySection {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub source_pointer: Option<String>,
    pub rule: PolicySectionRule,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExternalPolicyProvenance {
    pub system: String,
    pub locator: String,
    pub source_revision: String,
    pub source_digest: String,
    pub observed_at: i64,
    pub valid_until: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PolicyDocumentDraft {
    pub id: String,
    pub title: String,
    pub data: Value,
    #[serde(default)]
    pub external: Option<ExternalPolicyProvenance>,
    pub sections: Vec<PolicySection>,
}

impl PolicyDocumentDraft {
    pub fn validate(&self, expected_id: &str) -> Result<(), &'static str> {
        if self.id != expected_id
            || self.title.trim().is_empty()
            || self.sections.is_empty()
            || self.sections.len() > MAX_SECTIONS
        {
            return Err("invalid_policy_document");
        }
        let mut seen = BTreeSet::new();
        for section in &self.sections {
            if section.id.trim().is_empty()
                || section.title.trim().is_empty()
                || !seen.insert(section.id.as_str())
            {
                return Err("invalid_policy_section");
            }
            if self.external.is_some()
                && section.source_pointer.as_deref().is_none_or(|p| p.trim().is_empty())
            {
                return Err("missing_source_pointer");
            }
            match &section.rule {
                PolicySectionRule::Modeled { source } if source.trim().is_empty() => {
                    return Err("invalid_policy_section");
                },
                PolicySectionRule::Unsupported { reason } if reason.trim().is_empty() => {
                    return Err("invalid_policy_section");
                },
                _ => {},
            }
        }
        if let Some(ext) = &self.external {
            if ext.system.trim().is_empty()
                || ext.locator.trim().is_empty()
                || ext.source_revision.trim().is_empty()
                || ext.source_digest.trim().is_empty()
                || ext.valid_until <= ext.observed_at
            {
                return Err("invalid_external_provenance");
            }
        }
        let bytes = serde_json::to_vec(self).map_err(|_| "invalid_policy_document")?;
        if bytes.len() > MAX_DOCUMENT_BYTES {
            return Err("policy_document_too_large");
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<String, &'static str> {
        let bytes = serde_json::to_vec(self).map_err(|_| "invalid_policy_document")?;
        Ok(format!("sha256:{:x}", Sha256::digest(&bytes)))
    }

    pub fn unsupported_section_ids(&self) -> Vec<String> {
        self.sections
            .iter()
            .filter_map(|s| match s.rule {
                PolicySectionRule::Unsupported { .. } => Some(s.id.clone()),
                PolicySectionRule::Modeled { .. } => None,
            })
            .collect()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct AuthoredPolicy {
    pub id: String,
    pub revision: u64,
    pub updated_at: u64,
    pub document: PolicyDocumentDraft,
    pub document_digest: String,
    #[serde(default)]
    pub published_revision: Option<u64>,
    #[serde(default)]
    pub is_test_policy: bool,
    #[serde(default)]
    pub targeting: PolicyTargeting,
    #[serde(default)]
    pub replication_status: ReplicationStatus,
    #[serde(default)]
    pub immutable_revisions: BTreeMap<u64, ImmutablePolicyRevision>,
    #[serde(default)]
    pub node_acks: BTreeMap<String, NodeAck>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ProposalStatus {
    Draft,
    Proposed,
    Approved,
    Rejected,
    Published,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ReviewDecision {
    pub reviewer: String,
    pub reviewed_at: u64,
    pub comment: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct DryRunReport {
    pub run_at: u64,
    pub mode: String,
    pub unsupported_sections: Vec<String>,
    #[serde(default)]
    pub data_plane_response: Option<Value>,
    pub ok: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct PublishReceipt {
    pub published_at: u64,
    pub target_url: String,
    pub tenant: String,
    pub environment: String,
    #[serde(default)]
    pub data_plane_revision: Option<u64>,
    pub document_digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ChangeProposal {
    pub id: String,
    pub policy_id: String,
    pub base_revision: u64,
    pub author: String,
    pub rationale: String,
    pub created_at: u64,
    pub status: ProposalStatus,
    pub candidate: PolicyDocumentDraft,
    pub candidate_digest: String,
    pub diff_summary: Value,
    #[serde(default)]
    pub dry_run: Option<DryRunReport>,
    #[serde(default)]
    pub review: Option<ReviewDecision>,
    #[serde(default)]
    pub publish_receipt: Option<PublishReceipt>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct ProposalStore {
    #[serde(default)]
    pub next_proposal: u64,
    #[serde(default)]
    pub policies: BTreeMap<String, AuthoredPolicy>,
    #[serde(default)]
    pub proposals: BTreeMap<String, ChangeProposal>,
}

pub(super) struct NewProposal {
    pub policy_id: String,
    pub base_revision: u64,
    pub author: String,
    pub rationale: String,
    pub candidate: PolicyDocumentDraft,
    pub submit: bool,
}

impl ProposalStore {
    pub fn upsert_policy(
        &mut self,
        id: &str,
        document: PolicyDocumentDraft,
        now: u64,
    ) -> Result<AuthoredPolicy, &'static str> {
        document.validate(id)?;
        if !self.policies.contains_key(id) && self.policies.len() >= MAX_POLICIES {
            return Err("policy_capacity");
        }
        let digest = document.digest()?;
        let prior = self.policies.get(id);
        let next_rev = prior.map_or(1, |p| p.revision.saturating_add(1));
        let authored = AuthoredPolicy {
            id: id.to_owned(),
            revision: next_rev,
            updated_at: now,
            document,
            document_digest: digest,
            published_revision: prior.and_then(|p| p.published_revision),
            is_test_policy: prior.is_some_and(|p| p.is_test_policy),
            targeting: prior.map_or_else(PolicyTargeting::default, |p| p.targeting.clone()),
            replication_status: prior.map_or(ReplicationStatus::Draft, |p| p.replication_status),
            immutable_revisions: prior
                .map_or_else(BTreeMap::new, |p| p.immutable_revisions.clone()),
            node_acks: prior.map_or_else(BTreeMap::new, |p| p.node_acks.clone()),
        };
        self.policies.insert(id.to_owned(), authored.clone());
        Ok(authored)
    }

    /// Agent-managed fixed set of shadow/test policies (capped at `MAX_TEST_POLICIES`).
    /// Test policies always run in `PolicyMode::Shadow` and publish immediately for
    /// tag-matched sampling without enabling enforcement.
    pub fn upsert_test_policy(
        &mut self,
        id: &str,
        document: PolicyDocumentDraft,
        mut targeting: PolicyTargeting,
        now: u64,
    ) -> Result<AuthoredPolicy, &'static str> {
        document.validate(id)?;
        targeting.validate()?;
        // Agents cannot self-promote test policies to Enforce.
        targeting.mode = PolicyMode::Shadow;

        let is_new_test = !self.policies.get(id).is_some_and(|p| p.is_test_policy);
        if is_new_test {
            let current_test_count = self.policies.values().filter(|p| p.is_test_policy).count();
            if current_test_count >= MAX_TEST_POLICIES {
                return Err("test_policy_limit");
            }
            if !self.policies.contains_key(id) && self.policies.len() >= MAX_POLICIES {
                return Err("policy_capacity");
            }
        }
        if self.policies.get(id).is_some_and(|p| !p.is_test_policy) {
            return Err("policy_is_not_test_slot");
        }

        let digest = document.digest()?;
        let prior = self.policies.get(id);
        let next_rev = prior.map_or(1, |p| p.revision.saturating_add(1));
        let mut revisions = prior.map_or_else(BTreeMap::new, |p| p.immutable_revisions.clone());
        for rev in revisions.values_mut() {
            if matches!(
                rev.replication_status,
                ReplicationStatus::Published | ReplicationStatus::Active
            ) {
                rev.replication_status = ReplicationStatus::Superseded;
            }
        }
        revisions.insert(
            next_rev,
            ImmutablePolicyRevision {
                policy_id: id.to_owned(),
                revision: next_rev,
                published_at: now,
                document_digest: digest.clone(),
                targeting: targeting.clone(),
                replication_status: ReplicationStatus::Published,
                document: document.clone(),
            },
        );
        let authored = AuthoredPolicy {
            id: id.to_owned(),
            revision: next_rev,
            updated_at: now,
            document,
            document_digest: digest,
            published_revision: Some(next_rev),
            is_test_policy: true,
            targeting,
            replication_status: ReplicationStatus::Published,
            immutable_revisions: revisions,
            node_acks: prior.map_or_else(BTreeMap::new, |p| p.node_acks.clone()),
        };
        self.policies.insert(id.to_owned(), authored.clone());
        Ok(authored)
    }

    /// Release an `Approved` proposal for immutable pull-based replication to
    /// tag-matching nodes.
    pub fn release_proposal(
        &mut self,
        proposal_id: &str,
        targeting: PolicyTargeting,
        now: u64,
    ) -> Result<(ChangeProposal, ImmutablePolicyRevision), &'static str> {
        targeting.validate()?;
        let proposal = self.proposals.get_mut(proposal_id).ok_or("proposal_unavailable")?;
        if proposal.status != ProposalStatus::Approved {
            return Err("proposal_not_approved");
        }
        let policy_id = proposal.policy_id.clone();
        let candidate = proposal.candidate.clone();
        let digest = proposal.candidate_digest.clone();
        proposal.status = ProposalStatus::Published;
        let updated_proposal = proposal.clone();

        let mut authored = self.upsert_policy(&policy_id, candidate.clone(), now)?;
        for rev in authored.immutable_revisions.values_mut() {
            if matches!(
                rev.replication_status,
                ReplicationStatus::Published | ReplicationStatus::Active
            ) {
                rev.replication_status = ReplicationStatus::Superseded;
            }
        }
        let rev_num = authored.revision;
        let immutable = ImmutablePolicyRevision {
            policy_id: policy_id.clone(),
            revision: rev_num,
            published_at: now,
            document_digest: digest,
            targeting: targeting.clone(),
            replication_status: ReplicationStatus::Published,
            document: candidate,
        };
        authored.targeting = targeting;
        authored.published_revision = Some(rev_num);
        authored.replication_status = ReplicationStatus::Published;
        authored.immutable_revisions.insert(rev_num, immutable.clone());
        self.policies.insert(policy_id, authored);
        Ok((updated_proposal, immutable))
    }

    /// Return immutable published/active policy revisions whose `target_tags` match
    /// the requesting node's tags. Unapproved drafts, proposals, and revoked policies
    /// are excluded.
    pub fn fetch_for_tags(
        &self,
        node_tags: &BTreeMap<String, String>,
    ) -> Vec<ImmutablePolicyRevision> {
        self.policies
            .values()
            .filter(|p| {
                matches!(
                    p.replication_status,
                    ReplicationStatus::Published | ReplicationStatus::Active
                )
            })
            .filter_map(|p| p.published_revision.and_then(|r| p.immutable_revisions.get(&r)))
            .filter(|rev| rev.targeting.matches(node_tags))
            .cloned()
            .collect()
    }

    pub fn get_immutable_revision(
        &self,
        policy_id: &str,
        revision: u64,
    ) -> Result<&ImmutablePolicyRevision, &'static str> {
        let policy = self.policies.get(policy_id).ok_or("policy_unavailable")?;
        policy.immutable_revisions.get(&revision).ok_or("revision_unavailable")
    }

    pub fn ack_node(
        &mut self,
        policy_id: &str,
        mut ack: NodeAck,
        now: u64,
    ) -> Result<AuthoredPolicy, &'static str> {
        if ack.node_id.trim().is_empty() || ack.node_id.len() > 128 {
            return Err("invalid_node_id");
        }
        let policy = self.policies.get_mut(policy_id).ok_or("policy_unavailable")?;
        if !policy.node_acks.contains_key(&ack.node_id) && policy.node_acks.len() >= MAX_NODE_ACKS {
            return Err("node_ack_capacity");
        }
        let synced = policy
            .published_revision
            .and_then(|r| policy.immutable_revisions.get(&r))
            .is_some_and(|rev| {
                rev.revision == ack.revision && rev.document_digest == ack.document_digest
            });
        ack.last_seen_at = now;
        ack.synced = synced;
        policy.node_acks.insert(ack.node_id.clone(), ack);
        if synced && policy.replication_status == ReplicationStatus::Published {
            policy.replication_status = ReplicationStatus::Active;
            if let Some(pub_rev) = policy.published_revision {
                if let Some(imm) = policy.immutable_revisions.get_mut(&pub_rev) {
                    imm.replication_status = ReplicationStatus::Active;
                }
            }
        }
        Ok(policy.clone())
    }

    pub fn revoke_policy(&mut self, policy_id: &str) -> Result<AuthoredPolicy, &'static str> {
        let policy = self.policies.get_mut(policy_id).ok_or("policy_unavailable")?;
        policy.replication_status = ReplicationStatus::Revoked;
        for rev in policy.immutable_revisions.values_mut() {
            if matches!(
                rev.replication_status,
                ReplicationStatus::Published | ReplicationStatus::Active
            ) {
                rev.replication_status = ReplicationStatus::Revoked;
            }
        }
        Ok(policy.clone())
    }

    pub fn delete_policy(&mut self, id: &str) -> Result<(), &'static str> {
        let existing = self.policies.get(id).ok_or("policy_unavailable")?;
        if existing.published_revision.is_some() {
            return Err("policy_published");
        }
        self.policies.remove(id);
        Ok(())
    }

    pub fn create_proposal(
        &mut self,
        input: NewProposal,
        now: u64,
    ) -> Result<ChangeProposal, &'static str> {
        let NewProposal {
            policy_id,
            base_revision,
            author,
            rationale,
            candidate,
            submit,
        } = input;
        candidate.validate(&policy_id)?;
        if author.trim().is_empty() || rationale.trim().is_empty() {
            return Err("invalid_proposal");
        }
        if self.proposals.len() >= MAX_PROPOSALS {
            return Err("proposal_capacity");
        }
        let current = self.policies.get(&policy_id);
        let current_rev = current.map_or(0, |p| p.revision);
        if base_revision != current_rev {
            return Err("stale_base_revision");
        }
        let candidate_digest = candidate.digest()?;
        let diff_summary = compute_diff_summary(current.map(|p| &p.document), &candidate);
        self.next_proposal = self.next_proposal.checked_add(1).ok_or("proposal_id_exhausted")?;
        let id = format!("prop_{}", self.next_proposal);
        let proposal = ChangeProposal {
            id: id.clone(),
            policy_id,
            base_revision,
            author,
            rationale,
            created_at: now,
            status: if submit { ProposalStatus::Proposed } else { ProposalStatus::Draft },
            candidate,
            candidate_digest,
            diff_summary,
            dry_run: None,
            review: None,
            publish_receipt: None,
        };
        self.proposals.insert(id, proposal.clone());
        Ok(proposal)
    }

    pub fn decide_proposal(
        &mut self,
        id: &str,
        approve: bool,
        reviewer: String,
        comment: String,
        now: u64,
    ) -> Result<ChangeProposal, &'static str> {
        if reviewer.trim().is_empty() {
            return Err("invalid_reviewer");
        }
        let proposal = self.proposals.get_mut(id).ok_or("proposal_unavailable")?;
        if !matches!(proposal.status, ProposalStatus::Draft | ProposalStatus::Proposed) {
            return Err("proposal_not_reviewable");
        }
        proposal.status = if approve { ProposalStatus::Approved } else { ProposalStatus::Rejected };
        proposal.review = Some(ReviewDecision { reviewer, reviewed_at: now, comment });
        Ok(proposal.clone())
    }

    pub fn record_dry_run(
        &mut self,
        id: &str,
        report: DryRunReport,
    ) -> Result<ChangeProposal, &'static str> {
        let proposal = self.proposals.get_mut(id).ok_or("proposal_unavailable")?;
        proposal.dry_run = Some(report);
        Ok(proposal.clone())
    }

    pub fn mark_published(
        &mut self,
        id: &str,
        receipt: PublishReceipt,
        now: u64,
    ) -> Result<ChangeProposal, &'static str> {
        let proposal = self.proposals.get_mut(id).ok_or("proposal_unavailable")?;
        if proposal.status != ProposalStatus::Approved {
            return Err("proposal_not_approved");
        }
        let policy_id = proposal.policy_id.clone();
        let candidate = proposal.candidate.clone();
        let data_plane_revision = receipt.data_plane_revision;
        proposal.status = ProposalStatus::Published;
        proposal.publish_receipt = Some(receipt);
        let result = proposal.clone();

        // Update control-plane authored record to reflect the published document.
        let mut authored = self.upsert_policy(&policy_id, candidate, now)?;
        authored.published_revision = data_plane_revision.or(Some(authored.revision));
        self.policies.insert(policy_id, authored);
        Ok(result)
    }
}

fn compute_diff_summary(
    prior: Option<&PolicyDocumentDraft>,
    candidate: &PolicyDocumentDraft,
) -> Value {
    let prior_sections: BTreeMap<&str, &PolicySection> = prior
        .map(|doc| doc.sections.iter().map(|s| (s.id.as_str(), s)).collect())
        .unwrap_or_default();
    let cand_sections: BTreeMap<&str, &PolicySection> =
        candidate.sections.iter().map(|s| (s.id.as_str(), s)).collect();

    let added: Vec<&str> = cand_sections
        .keys()
        .copied()
        .filter(|id| !prior_sections.contains_key(id))
        .collect();
    let removed: Vec<&str> = prior_sections
        .keys()
        .copied()
        .filter(|id| !cand_sections.contains_key(id))
        .collect();
    let changed: Vec<&str> = cand_sections
        .iter()
        .filter_map(|(id, sec)| prior_sections.get(id).filter(|old| *old != sec).map(|_| *id))
        .collect();

    json!({
        "is_new_policy": prior.is_none(),
        "title_changed": prior.is_some_and(|p| p.title != candidate.title),
        "data_changed": prior.is_some_and(|p| p.data != candidate.data),
        "sections_added": added,
        "sections_removed": removed,
        "sections_changed": changed,
        "unsupported_sections": candidate.unsupported_section_ids(),
    })
}
