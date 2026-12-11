import assert from "node:assert/strict";
import http from "node:http";
import test from "node:test";
import {
  ControlPlaneClient,
  FactSinkClient,
  PolicyDocumentBuilder,
  PolicyTargetingBuilder,
} from "./control-plane-sdk.ts";

test("literate builders produce valid PolicyDocument and PolicyTargeting shapes", () => {
  const doc = new PolicyDocumentBuilder("shadow_billing", "Shadow Billing")
    .modeledSection(
      "sec_auth",
      "Require auth edge",
      'language 2\npolicy Billing: "billing"\ntriggers when true\nrequires true\n',
      "/rules/0",
    )
    .unsupportedSection("sec_manual", "Manual signoff", "Human review required", "/rules/1")
    .build();

  assert.equal(doc.id, "shadow_billing");
  assert.equal(doc.sections.length, 2);
  assert.equal(doc.sections[0].rule.kind, "modeled");
  assert.equal(doc.sections[1].rule.kind, "unsupported");

  const targeting = PolicyTargetingBuilder.shadow()
    .tag("env", "prod")
    .tag("tier", "edge")
    .sampleRateBps(2500)
    .build();

  assert.deepEqual(targeting, {
    target_tags: { env: "prod", tier: "edge" },
    sample_rate_bps: 2500,
    mode: "shadow",
  });
});

test("ControlPlaneClient and FactSinkClient speak the wire protocol over HTTP", async () => {
  const server = http.createServer((req, res) => {
    if (req.url === "/v1/policies/fetch?tags=env:prod,tier:edge") {
      assert.equal(req.headers.authorization, "Bearer test-token");
      res.writeHead(200, { "Content-Type": "application/json" });
      res.end(
        JSON.stringify({
          policies: [
            {
              policy_id: "shadow_billing",
              revision: 1,
              published_at: 1000,
              document_digest: "sha256:abc",
              targeting: {
                target_tags: { env: "prod", tier: "edge" },
                sample_rate_bps: 2500,
                mode: "shadow",
              },
              replication_status: "published",
              document: { id: "shadow_billing", title: "Shadow", data: {}, sections: [] },
            },
          ],
        }),
      );
      return;
    }
    if (req.url === "/v1/l7/sink?since_seq=0") {
      res.writeHead(200, { "Content-Type": "application/x-ndjson; charset=utf-8" });
      res.end(
        `${JSON.stringify({
          seq: 1,
          observed_at: 1000,
          mode: "shadow",
          caller: "svc:api",
          target: "svc:billing",
          method: "GET",
          path: "/v1/l7/check",
          decision: "allow",
          evidence_deadline: null,
        })}\n`,
      );
      return;
    }
    if (req.url === "/metrics") {
      res.writeHead(200, { "Content-Type": "text/plain; version=0.0.4; charset=utf-8" });
      res.end("ipe_l7_requests_total 1\n");
      return;
    }
    res.writeHead(404);
    res.end();
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address();
  assert(address && typeof address === "object");
  const baseUrl = `http://127.0.0.1:${address.port}`;

  try {
    const cp = new ControlPlaneClient(baseUrl, "test-token");
    const policies = await cp.fetchPoliciesForTags({ env: "prod", tier: "edge" });
    assert.equal(policies.length, 1);
    assert.equal(policies[0].policy_id, "shadow_billing");

    const sink = new FactSinkClient(baseUrl);
    const events = await sink.scrapeNdjson(0);
    assert.equal(events.length, 1);
    assert.equal(events[0].decision, "allow");

    const metrics = await sink.scrapeMetrics();
    assert.match(metrics, /ipe_l7_requests_total 1/);
  } finally {
    await new Promise<void>((resolve) => server.close(() => resolve()));
  }
});
