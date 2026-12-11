/**
 * Literate, type-safe TypeScript SDK for the IPE control plane and L7 fact sink.
 */

export type PolicyMode = "shadow" | "enforce";

export type ReplicationStatus =
  | "draft"
  | "proposed"
  | "approved"
  | "published"
  | "active"
  | "superseded"
  | "revoked";

export type ProposalStatus = "draft" | "proposed" | "approved" | "rejected" | "published";

export type PolicySectionRule =
  | { kind: "modeled"; source: string }
  | { kind: "unsupported"; reason: string };

export interface PolicySection {
  id: string;
  title: string;
  source_pointer?: string;
  rule: PolicySectionRule;
}

export interface ExternalPolicyProvenance {
  system: string;
  locator: string;
  source_revision: string;
  source_digest: string;
  observed_at: number;
  valid_until: number;
}

export interface PolicyDocument {
  id: string;
  title: string;
  data: { schema: Record<string, unknown>; value: Record<string, unknown> };
  external?: ExternalPolicyProvenance;
  sections: PolicySection[];
}

export interface PolicyTargeting {
  target_tags: Record<string, string>;
  sample_rate_bps: number;
  mode: PolicyMode;
}

export interface ImmutablePolicyRevision {
  policy_id: string;
  revision: number;
  published_at: number;
  document_digest: string;
  targeting: PolicyTargeting;
  replication_status: ReplicationStatus;
  document: PolicyDocument;
}

export interface ChangeProposal {
  id: string;
  policy_id: string;
  base_revision: number;
  author: string;
  rationale: string;
  created_at: number;
  status: ProposalStatus;
  candidate: PolicyDocument;
  candidate_digest: string;
  diff_summary: Record<string, unknown>;
}

export interface NodeAckRequest {
  node_id: string;
  tags: Record<string, string>;
  revision: number;
  document_digest: string;
  mode: PolicyMode;
  sampled_count: number;
  allow_count: number;
  deny_count: number;
}

export interface FactSinkEvent {
  seq: number;
  observed_at: number;
  mode: PolicyMode;
  caller: string;
  target: string;
  method: string;
  path: string;
  decision: "allow" | "deny" | "indeterminate";
  evidence_deadline: number | null;
}

export class ControlPlaneApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string) {
    super(`control-plane API error (${status}): ${code}`);
    this.status = status;
    this.code = code;
  }
}

export class PolicyDocumentBuilder {
  private readonly id: string;
  private readonly title: string;
  private data: { schema: Record<string, unknown>; value: Record<string, unknown> } = {
    schema: { type: "record", fields: {} },
    value: {},
  };
  private external?: ExternalPolicyProvenance;
  private readonly sections: PolicySection[] = [];

  constructor(id: string, title: string) {
    this.id = id;
    this.title = title;
  }

  withData(schema: Record<string, unknown>, value: Record<string, unknown>): this {
    this.data = { schema, value };
    return this;
  }

  withExternalProvenance(provenance: ExternalPolicyProvenance): this {
    this.external = provenance;
    return this;
  }

  modeledSection(id: string, title: string, source: string, sourcePointer?: string): this {
    this.sections.push({
      id,
      title,
      ...(sourcePointer !== undefined ? { source_pointer: sourcePointer } : {}),
      rule: { kind: "modeled", source },
    });
    return this;
  }

  unsupportedSection(id: string, title: string, reason: string, sourcePointer?: string): this {
    this.sections.push({
      id,
      title,
      ...(sourcePointer !== undefined ? { source_pointer: sourcePointer } : {}),
      rule: { kind: "unsupported", reason },
    });
    return this;
  }

  build(): PolicyDocument {
    return {
      id: this.id,
      title: this.title,
      data: this.data,
      ...(this.external !== undefined ? { external: this.external } : {}),
      sections: [...this.sections],
    };
  }
}

export class PolicyTargetingBuilder {
  private readonly tags: Record<string, string> = {};
  private bps = 10_000;
  private readonly mode: PolicyMode;

  private constructor(mode: PolicyMode) {
    this.mode = mode;
  }

  static shadow(): PolicyTargetingBuilder {
    return new PolicyTargetingBuilder("shadow");
  }

  static enforce(): PolicyTargetingBuilder {
    return new PolicyTargetingBuilder("enforce");
  }

  tag(key: string, value: string): this {
    this.tags[key] = value;
    return this;
  }

  sampleRateBps(bps: number): this {
    this.bps = bps;
    return this;
  }

  build(): PolicyTargeting {
    return {
      target_tags: { ...this.tags },
      sample_rate_bps: this.bps,
      mode: this.mode,
    };
  }
}

export class ControlPlaneClient {
  private readonly baseUrl: string;
  private readonly token: string;

  constructor(baseUrl: string, token: string) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
    this.token = token;
  }

  private async request<T>(method: string, path: string, body?: unknown): Promise<T> {
    const res = await fetch(`${this.baseUrl}${path}`, {
      method,
      headers: {
        Authorization: `Bearer ${this.token}`,
        ...(body !== undefined ? { "Content-Type": "application/json" } : {}),
      },
      ...(body !== undefined ? { body: JSON.stringify(body) } : {}),
    });
    const text = await res.text();
    const parsed = text ? (JSON.parse(text) as Record<string, unknown>) : {};
    if (!res.ok) {
      const code = typeof parsed.code === "string" ? parsed.code : `http_${res.status}`;
      throw new ControlPlaneApiError(res.status, code);
    }
    return parsed as T;
  }

  async upsertTestPolicy(
    document: PolicyDocument,
    targeting: PolicyTargeting,
  ): Promise<{ policy: Record<string, unknown>; max_test_policies: number }> {
    return this.request("PUT", `/v1/test-policies/${encodeURIComponent(document.id)}`, {
      document,
      targeting,
    });
  }

  async proposeChange(input: {
    policyId: string;
    baseRevision: number;
    author: string;
    rationale: string;
    candidate: PolicyDocument;
    submit?: boolean;
  }): Promise<ChangeProposal> {
    const resp = await this.request<{ proposal: ChangeProposal }>("POST", "/v1/proposals", {
      policy_id: input.policyId,
      base_revision: input.baseRevision,
      author: input.author,
      rationale: input.rationale,
      candidate: input.candidate,
      submit: input.submit ?? true,
    });
    return resp.proposal;
  }

  async approveProposal(proposalId: string, reviewer: string, comment: string): Promise<ChangeProposal> {
    const resp = await this.request<{ proposal: ChangeProposal }>(
      "POST",
      `/v1/proposals/${encodeURIComponent(proposalId)}/approve`,
      { reviewer, comment },
    );
    return resp.proposal;
  }

  async releaseProposal(
    proposalId: string,
    targeting: PolicyTargeting,
  ): Promise<{ proposal: ChangeProposal; immutable_revision: ImmutablePolicyRevision }> {
    return this.request("POST", `/v1/proposals/${encodeURIComponent(proposalId)}/release`, {
      targeting,
    });
  }

  async fetchPoliciesForTags(tags: Record<string, string>): Promise<ImmutablePolicyRevision[]> {
    const query = Object.entries(tags)
      .map(([k, v]) => `${encodeURIComponent(k)}:${encodeURIComponent(v)}`)
      .join(",");
    const path = query ? `/v1/policies/fetch?tags=${query}` : "/v1/policies/fetch";
    const resp = await this.request<{ policies: ImmutablePolicyRevision[] }>("GET", path);
    return resp.policies;
  }

  async ackPolicy(
    policyId: string,
    ack: NodeAckRequest,
  ): Promise<{ policy_id: string; replication_status: ReplicationStatus }> {
    return this.request("POST", `/v1/policies/${encodeURIComponent(policyId)}/ack`, ack);
  }
}

export class FactSinkClient {
  private readonly baseUrl: string;

  constructor(baseUrl: string) {
    this.baseUrl = baseUrl.replace(/\/+$/, "");
  }

  async scrapeNdjson(sinceSeq = 0): Promise<FactSinkEvent[]> {
    const res = await fetch(`${this.baseUrl}/v1/l7/sink?since_seq=${sinceSeq}`);
    if (!res.ok) {
      throw new ControlPlaneApiError(res.status, `sink_scrape_failed_${res.status}`);
    }
    const text = (await res.text()).trim();
    if (!text) return [];
    return text.split("\n").map((line) => JSON.parse(line) as FactSinkEvent);
  }

  async scrapeMetrics(): Promise<string> {
    const res = await fetch(`${this.baseUrl}/metrics`);
    if (!res.ok) {
      throw new ControlPlaneApiError(res.status, `metrics_scrape_failed_${res.status}`);
    }
    return res.text();
  }
}
