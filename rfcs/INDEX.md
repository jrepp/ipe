# IPE RFCs (Request for Comments)

**Design documents and technical specifications for IPE features**

## What are RFCs?

RFCs (Request for Comments) are design documents that describe major features, architectural decisions, and technical specifications for the Idempotent Predicate Engine. Each RFC goes through a review process before implementation.

## New design documents

New RFCs use [docs-cms/rfcs](../docs-cms/README.md) with Docuchango metadata and requirement traceability.
Continue this main RFC number sequence. Existing files and their historical status terms remain unchanged.
Use the [RFC template](../docs-cms/templates/rfc-000-template.md) for new designs; the older process below describes existing RFCs.

- [RFC 018: Evidence system map and temporary authority](../docs-cms/rfcs/rfc-018-evidence-system-map.md) — Draft; implements the design scope of [PRD 001](../docs-cms/prd/prd-001-evidence-system-map.md).

## RFC Process

```
Draft → Review → Accepted → Implemented → Final
```

- **Draft:** Initial proposal, open for feedback
- **Review:** Under active discussion
- **Accepted:** Approved for implementation
- **Implemented:** Feature completed
- **Final:** Documentation updated, RFC archived

## Active RFCs

### Core Engine (Original Architecture)

The original RFC.md has been superseded by focused RFCs below. See the [original RFC](../RFC.md) for historical reference.

### Predicate Service (New Architecture)

| RFC | Title | Status | Summary |
|-----|-------|--------|---------|
| [001](001-predicate-service-architecture.md) | Predicate Service Architecture | Draft | Minimal Rust service with data/control plane separation, <50MB footprint |
| [002](002-sse-json-protocol.md) | SSE/JSON Protocol | Draft | MCP-inspired protocol using Server-Sent Events and JSON-RPC |
| [003](003-policy-tree-storage.md) | Policy Tree Storage | Draft | Content-addressable tree structure with cryptographic hashing, RocksDB backend |
| [004](004-low-overhead-execution-tracing.md) | Low-Overhead Execution Tracing | Draft | <5% overhead tracing with flat buffers, captures full execution context and branch decisions |
| [005](005-control-plane.md) | Control Plane Architecture | Draft | GitOps-based policy synchronization with filesystem-to-tree mapping |
| [006](006-data-plane.md) | Data Plane Architecture | Draft | AP storage for dynamic data, message plane distribution, high write throughput |
| [009](009-runtime-facts-and-policy-language.md) | Runtime Facts and Policy Language | Draft | Authenticated push and pull ingestion, mandatory fact expiry, local consistency, typed policy queries, and execution prerequisites |
| [010](010-remediation-adapters-and-external-policy-discovery.md) | Integration Architecture and End to End MVP | Draft discovery | Two workloads, design ownership, ServiceNow onboarding/discovery first, and milestone proof |
| [011](011-agent-integration-toolkit.md) | Agent Integration Toolkit and Deployment Lifecycle | Draft discovery | Agent-neutral probing, replay tests, isolated staging, deployment plans, safe upgrades, and operational signals |
| [012](012-integration-runtime-and-discovery.md) | Integration Runtime and Connection Discovery | Draft discovery | Credential onboarding, first-class bounded discovery, native broker and adapter execution |
| [013](013-domain-constraints-and-projections.md) | Domain Constraints and Policy Projections | Draft discovery | Observations, externally enforced constraints, outcomes and shared descriptions |
| [014](014-fact-publication-and-synchronization.md) | Fact Publication and Synchronization | Draft discovery | Change feed, notification/pull, expiry, ordering and receiver recovery |
| [015](015-policy-access-and-identities.md) | Policy Access and Opaque Identities | Draft discovery | Information release, masking, opaque references and elevation |
| [016](016-integration-signals-and-audit.md) | Integration Signals and Forensic Audit | Draft discovery | Operational health, delivery visibility, protected evidence and retention |
| [017](017-enforcement-mcp-surface.md) | Enforcement MCP Surface | Draft design | Rust MCP inspection, evaluation and traces with unified identity, cancellation, disclosure, retention and open deployment decisions |


## Planned RFCs

| Number | Title | Target | Description |
|--------|-------|--------|-------------|
| 006 | Client Libraries | TBD | Official clients for Rust, Python, Node.js, Go |
| 007 | Observability | TBD | Metrics, tracing, and monitoring specification |
| 008 | Security Model | TBD | Authentication, authorization, and audit logging |

## RFC Guidelines

### When to Write an RFC

Write an RFC for:

- Major new features or subsystems
- Significant architectural changes
- Public API changes
- Breaking changes to existing behavior
- Complex implementation requiring design review

**Don't** write an RFC for:

- Bug fixes
- Minor improvements
- Internal refactoring
- Documentation updates
- Performance optimizations (unless requiring architectural changes)

### RFC Template

```markdown
# RFC-XXX: Title

**Status:** Draft | Review | Accepted | Implemented | Final
**Created:** YYYY-MM-DD
**Author:** Name
**Depends On:** RFC-XXX (optional)

## Summary
2-3 sentence overview of the proposal.

## Motivation
Why is this needed? What problem does it solve?

## Design Goals
3-5 bullet points of what the design should achieve.

## Detailed Design
The meat of the RFC. Include:
- Architecture diagrams
- API examples
- Data structures
- Algorithms
- Trade-offs

## Implementation Phases
Break down into manageable milestones.

## Alternatives Considered
What other approaches were evaluated and why were they rejected?

## Success Metrics
How will we measure if this is successful?

## References
Links to relevant documentation, papers, prior art.
```

### Writing Tips

1. **Start with motivation** - Make the "why" crystal clear
2. **Use diagrams** - Architecture diagrams, sequence diagrams, flow charts
3. **Show code examples** - Demonstrate the API or usage patterns
4. **Address trade-offs** - No design is perfect, be honest about limitations
5. **Be concise** - Aim for 2000-3000 words for most RFCs
6. **Include metrics** - Define success criteria upfront

## RFC Review Process

1. **Create PR** - Submit RFC as a PR with `[RFC]` prefix
2. **Discussion** - Team reviews and provides feedback (1-2 weeks)
3. **Revisions** - Author addresses feedback
4. **Decision** - Accept, reject, or request more changes
5. **Merge** - Accepted RFCs are merged with status updated

## Reading Guide

**New to IPE?**
1. Start with [SUMMARY.md](../SUMMARY.md) for the vision
2. Read [ARCHITECTURE.md](../docs/ARCHITECTURE.md) for the original design
3. Review RFCs 001-003 for the sidecar architecture

**Implementing a feature?**
1. Find relevant RFC in the table above
2. Read "Detailed Design" section
3. Check "Implementation Phases" for milestones
4. Reference during development

**Want to contribute?**
1. Review [CONTRIBUTING.md](../CONTRIBUTING.md)
2. Check "Planned RFCs" for opportunities
3. Propose new RFCs via GitHub Discussion first

## RFC Status Legend

| Status | Meaning |
|--------|---------|
| 📝 Draft | Initial proposal, actively being written |
| 👀 Review | Under team review, seeking feedback |
| ✅ Accepted | Approved, ready for implementation |
| 🚧 Implementing | Feature in active development |
| ✔️ Implemented | Code complete, testing in progress |
| 📚 Final | Shipped and documented |
| ❌ Rejected | Proposal declined |
| 🔄 Superseded | Replaced by newer RFC |

## Quick Links

- **[Documentation Index](../docs/INDEX.md)** - All IPE documentation
- **[Architecture](../docs/ARCHITECTURE.md)** - System architecture overview
- **[Contributing](../CONTRIBUTING.md)** - How to contribute
- **[GitHub Issues](https://github.com/jrepp/ipe/issues)** - Bug reports and feature requests

---

**Last updated:** 2026-10-18

- [RFC 019: Cohesive monorepo](../docs-cms/rfcs/rfc-019-cohesive-monorepo.md) — Draft repository cleanup design and verification criteria.
- [RFC 020: Kubernetes deployment: Helm chart and operator](../docs-cms/rfcs/rfc-020-kubernetes-deployment.md) — Draft deployment design: runtime image, replacement chart, and a reconciliation operator.
