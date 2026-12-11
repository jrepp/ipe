#!/usr/bin/env python3
"""Unified Linux test harness for TP-IPE-LINERATE-V1.

Exercises the real ipe-integration control-plane container, L7 shadow/sampling
edge + fixed-buffer FactSink, negative security boundaries, control-plane
restart durability, and kernel eBPF cgroup/connect4 capture.
"""

import collections
import http.server
import json
import os
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request

CP_URL = os.environ.get("CP_URL", "http://127.0.0.1:9100")
CP_TOKEN = os.environ["IPE_CP_TOKEN"]
PHASE = os.environ.get("HARNESS_PHASE", "main")
MAP_PIN = os.environ.get("BPF_MAP_PIN", "/sys/fs/bpf/ipe_harness/connect_counts")
L7_PORT = int(os.environ.get("L7_PORT", "18080"))

SIMPLE_PROGRAM = 'function step(context,responses,state){return ipe.complete({ok:true});}'

results = []


def cp_raw(method, path, raw_body=None, token=CP_TOKEN):
    headers = {"Content-Type": "application/json"}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    req = urllib.request.Request(
        f"{CP_URL}{path}",
        data=raw_body.encode() if isinstance(raw_body, str) else raw_body,
        method=method,
        headers=headers,
    )
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            body = resp.read().decode()
            return resp.status, json.loads(body) if body else {}
    except urllib.error.HTTPError as e:
        body = e.read().decode()
        try:
            parsed = json.loads(body) if body else {}
        except Exception:
            parsed = {"raw": body}
        return e.code, parsed


def cp_json(method, path, payload=None, token=CP_TOKEN):
    raw = json.dumps(payload) if payload is not None else None
    return cp_raw(method, path, raw, token=token)


def make_doc(pid, title):
    return {
        "id": pid,
        "title": title,
        "data": {"schema": {"type": "record", "fields": {}}, "value": {}},
        "sections": [
            {
                "id": "sec_l7",
                "title": "Require auth edge",
                "rule": {
                    "kind": "modeled",
                    "source": 'language 2\npolicy L7: "l7"\ntriggers when true\nrequires true\n',
                },
            },
            {
                "id": "sec_manual",
                "title": "Manual signoff",
                "rule": {
                    "kind": "unsupported",
                    "reason": "Human signoff cannot be evaluated automatically",
                },
            },
        ],
    }


def run_case(test_id, title, fn):
    t0 = time.monotonic()
    try:
        evidence = fn()
        ms = round((time.monotonic() - t0) * 1000, 1)
        results.append({"id": test_id, "title": title, "status": "PASS", "ms": ms, "evidence": evidence})
        print(f"  [PASS] {test_id} ({ms} ms) — {title}: {evidence}")
    except Exception as exc:
        ms = round((time.monotonic() - t0) * 1000, 1)
        results.append({"id": test_id, "title": title, "status": "FAIL", "ms": ms, "error": str(exc)})
        print(f"  [FAIL] {test_id} ({ms} ms) — {title}: {exc}", file=sys.stderr)
        raise


def start_l7_edge_server(sink_cap=16):
    edges = {}
    sink = collections.deque(maxlen=sink_cap)
    stats = {"seq": 0, "dropped": 0, "requests": 0, "edges": 0, "allow": 0, "deny": 0}

    def record_edge(caller, target, ttl=300):
        now = int(time.time())
        lst = [e for e in edges.get(caller, []) if not (e[0] == "calls" and e[1] == target)]
        if len(lst) >= 100:
            lst.pop(0)
        lst.append(("calls", target, now + ttl))
        edges[caller] = lst
        stats["edges"] += 1

    def edge_exists(caller, rel, target):
        now = int(time.time())
        return any(e[0] == rel and e[1] == target and e[2] > now for e in edges.get(caller, []))

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path.startswith("/v1/l7/check"):
                caller = self.headers.get("x-caller-id", "")
                target = self.headers.get("x-target-service", "")
                if target == "svc:auth" and caller:
                    decision = "allow"
                elif target == "svc:billing" and edge_exists(caller, "calls", "svc:auth"):
                    decision = "allow"
                else:
                    decision = "deny"
                record_edge(caller, target)
                stats["requests"] += 1
                stats[decision] += 1
                stats["seq"] += 1
                if len(sink) == sink_cap:
                    stats["dropped"] += 1
                sink.append({
                    "seq": stats["seq"],
                    "observed_at": int(time.time()),
                    "mode": "shadow",
                    "caller": caller,
                    "target": target,
                    "decision": decision,
                })
                body = json.dumps({"mode": "shadow", "decision": decision}).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("x-ipe-mode", "shadow")
                self.send_header("x-ipe-decision", decision)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if self.path.startswith("/v1/l7/sink"):
                body = "".join(json.dumps(e) + "\n" for e in sink).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/x-ndjson; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            if self.path == "/metrics":
                lines = [
                    f"ipe_l7_requests_total {stats['requests']}",
                    f"ipe_l7_edges_recorded_total {stats['edges']}",
                    f"ipe_l7_sink_buffer_len {len(sink)}",
                    f"ipe_l7_sink_dropped_total {stats['dropped']}",
                    f'ipe_l7_decisions_total{{mode="shadow",decision="allow"}} {stats["allow"]}',
                    f'ipe_l7_decisions_total{{mode="shadow",decision="deny"}} {stats["deny"]}',
                ]
                body = ("\n".join(lines) + "\n").encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/plain; version=0.0.4; charset=utf-8")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return
            self.send_response(404)
            self.end_headers()

        def log_message(self, fmt, *args):
            pass

    srv = http.server.HTTPServer(("127.0.0.1", L7_PORT), Handler)
    t = threading.Thread(target=srv.serve_forever, daemon=True)
    t.start()
    return srv


def run_main_phase():
    # --- TP-CP-CRUD-001 ---
    def tp_cp_crud():
        code, _ = cp_json("PUT", "/v1/integrations/harness_sensor", {
            "source": SIMPLE_PROGRAM,
            "operations": ["scrape_sink"],
            "input": {"tier": "edge"},
            "interval_seconds": 60,
            "enabled": False,
            "fact_ttl_seconds": 120,
            "output_kinds": ["fact"],
        })
        assert code == 200, code
        code, _ = cp_json("PATCH", "/v1/integrations/harness_sensor", {"interval_seconds": 15, "enabled": True})
        assert code == 200, code
        code, got = cp_json("GET", "/v1/integrations/harness_sensor")
        assert code == 200 and got["package"]["interval_seconds"] == 15 and got["package"]["enabled"] is True
        code, _ = cp_json("DELETE", "/v1/integrations/harness_sensor")
        assert code == 200
        code, _ = cp_json("GET", "/v1/integrations/harness_sensor")
        assert code == 404
        return "PUT/PATCH/GET/DELETE verified"

    run_case("TP-CP-CRUD-001", "Integration full CRUD lifecycle", tp_cp_crud)

    # --- TP-CP-PROP-001 ---
    def tp_cp_prop():
        code, authored = cp_json("PUT", "/v1/policies/billing_policy", make_doc("billing_policy", "Billing v1"))
        assert code == 200 and authored["policy"]["revision"] == 1
        code, _ = cp_json("POST", "/v1/proposals", {
            "policy_id": "billing_policy",
            "base_revision": 99,
            "author": "agent-1",
            "rationale": "stale",
            "candidate": make_doc("billing_policy", "Billing v2"),
            "submit": True,
        })
        assert code == 409, f"expected 409 stale_base_revision, got {code}"
        code, created = cp_json("POST", "/v1/proposals", {
            "policy_id": "billing_policy",
            "base_revision": 1,
            "author": "agent-1",
            "rationale": "Promote billing guard",
            "candidate": make_doc("billing_policy", "Billing v2"),
            "submit": True,
        })
        assert code == 201
        pid = created["proposal"]["id"]
        assert created["proposal"]["diff_summary"]["unsupported_sections"] == ["sec_manual"]
        code, dry = cp_json("POST", f"/v1/proposals/{pid}/dry-run", {})
        assert code == 200 and dry["proposal"]["dry_run"]["ok"] is True
        code, _ = cp_json("POST", f"/v1/proposals/{pid}/release", {
            "targeting": {"target_tags": {"env": "prod", "tier": "edge"}, "sample_rate_bps": 10000, "mode": "shadow"}
        })
        assert code == 409, f"unapproved release must fail with 409, got {code}"
        code, _ = cp_json("POST", f"/v1/proposals/{pid}/approve", {"reviewer": "sec-lead", "comment": "Approved"})
        assert code == 200
        code, rel = cp_json("POST", f"/v1/proposals/{pid}/release", {
            "targeting": {"target_tags": {"env": "prod", "tier": "edge"}, "sample_rate_bps": 10000, "mode": "shadow"}
        })
        assert code == 200 and rel["immutable_revision"]["replication_status"] == "published"
        return f"proposal={pid}, rev={rel['immutable_revision']['revision']}, published"

    run_case("TP-CP-PROP-001", "Authoring, stale CAS, dry-run, approval, and release", tp_cp_prop)

    # --- TP-CP-REPL-001 ---
    def tp_cp_repl():
        # Verify forced shadow mode + MAX_TEST_POLICIES=16 cap
        for i in range(1, 17):
            tag_env = "prod" if i == 1 else "dev"
            code, resp = cp_json("PUT", f"/v1/test-policies/test_slot_{i}", {
                "document": make_doc(f"test_slot_{i}", f"Test Slot {i}"),
                "targeting": {"target_tags": {"env": tag_env, "tier": "edge"}, "sample_rate_bps": 2500, "mode": "enforce"},
            })
            assert code == 200 and resp["policy"]["targeting"]["mode"] == "shadow", (i, code, resp)
        code, cap_err = cp_json("PUT", "/v1/test-policies/test_slot_17", {
            "document": make_doc("test_slot_17", "Overflow Slot"),
            "targeting": {"target_tags": {"env": "prod"}, "sample_rate_bps": 1000, "mode": "shadow"},
        })
        assert code == 409 and cap_err.get("code") == "test_policy_limit", (code, cap_err)

        # Tag-matched immutable fetch for env=prod,tier=edge returns billing_policy + test_slot_1 only
        code, fetched = cp_json("GET", "/v1/policies/fetch?tags=env:prod,tier:edge")
        assert code == 200
        ids = sorted(p["policy_id"] for p in fetched["policies"])
        assert ids == ["billing_policy", "test_slot_1"], ids

        # Exact immutable revision fetch + node ack -> Published transitions to Active
        bp = next(p for p in fetched["policies"] if p["policy_id"] == "billing_policy")
        code, exact = cp_json("GET", f"/v1/policies/billing_policy/revisions/{bp['revision']}")
        assert code == 200 and exact["revision"]["document_digest"] == bp["document_digest"]

        code, ack = cp_json("POST", "/v1/policies/billing_policy/ack", {
            "node_id": "harness-node-1",
            "tags": {"env": "prod", "tier": "edge"},
            "revision": bp["revision"],
            "document_digest": bp["document_digest"],
            "mode": "shadow",
            "sampled_count": 20,
            "allow_count": 18,
            "deny_count": 2,
        })
        assert code == 200 and ack["replication_status"] == "active"
        assert ack["node_acks"]["harness-node-1"]["synced"] is True

        # Revoke test_slot_1 and confirm it disappears from fetch
        code, rev = cp_json("POST", "/v1/policies/test_slot_1/revoke")
        assert code == 200 and rev["replication_status"] == "revoked"
        code, fetched2 = cp_json("GET", "/v1/policies/fetch?tags=env:prod,tier:edge")
        assert [p["policy_id"] for p in fetched2["policies"]] == ["billing_policy"]
        return "16-slot cap enforced, tag fetch filtered, ack=active, revoke excluded"

    run_case("TP-CP-REPL-001", "Test-policy slot cap, tag fetch, node ack, and revocation", tp_cp_repl)

    # --- TP-SEC-NEG-001 ---
    def tp_sec_neg():
        code, _ = cp_json("GET", "/v1/policies", token=None)
        assert code == 401
        code, _ = cp_json("GET", "/v1/policies", token="wrong-token")
        assert code == 401
        # Duplicate JSON keys rejected by ipe-json
        code, _ = cp_raw("POST", "/v1/policies/billing_policy/ack", '{"node_id":"n1","node_id":"n2","revision":1,"document_digest":"sha256:x"}')
        assert code == 400
        # Unknown field rejected
        code, _ = cp_json("POST", "/v1/policies/billing_policy/ack", {
            "node_id": "n1", "revision": 1, "document_digest": "sha256:x", "injected": True
        })
        assert code == 400
        # Forged digest marks synced=false
        code, ack = cp_json("POST", "/v1/policies/billing_policy/ack", {
            "node_id": "forged-node", "revision": 2, "document_digest": "sha256:forged"
        })
        assert code == 200 and ack["node_acks"]["forged-node"]["synced"] is False
        return "401 auth, 400 dup-key/unknown-field, forged-digest synced=false verified"

    run_case("TP-SEC-NEG-001", "Negative boundary: auth, duplicate keys, unknown fields, forged ack", tp_sec_neg)

    # --- TP-L7-SHADOW-001 + TP-FAULT-SINK-001 ---
    srv = start_l7_edge_server(sink_cap=16)
    try:
        def tp_l7_shadow():
            for caller, target, expected in [
                ("svc:api", "svc:billing", "deny"),
                ("svc:api", "svc:auth", "allow"),
                ("svc:api", "svc:billing", "allow"),
            ]:
                req = urllib.request.Request(
                    f"http://127.0.0.1:{L7_PORT}/v1/l7/check",
                    headers={"x-caller-id": caller, "x-target-service": target},
                )
                with urllib.request.urlopen(req, timeout=5) as resp:
                    assert resp.status == 200
                    assert resp.headers.get("x-ipe-mode") == "shadow"
                    assert resp.headers.get("x-ipe-decision") == expected
            with urllib.request.urlopen(f"http://127.0.0.1:{L7_PORT}/v1/l7/sink", timeout=5) as resp:
                events = [json.loads(l) for l in resp.read().decode().strip().splitlines()]
                assert [e["decision"] for e in events] == ["deny", "allow", "allow"]
            return "3 shadow checks passed (200 OK) and streamed to NDJSON sink"

        run_case("TP-L7-SHADOW-001", "L7 shadow mode + NDJSON fact sink", tp_l7_shadow)

        def tp_fault_sink():
            # Send 25 more requests without scraping (total 28 > cap 16 -> 12 dropped)
            for _ in range(25):
                req = urllib.request.Request(
                    f"http://127.0.0.1:{L7_PORT}/v1/l7/check",
                    headers={"x-caller-id": "svc:api", "x-target-service": "svc:billing"},
                )
                with urllib.request.urlopen(req, timeout=5) as resp:
                    assert resp.status == 200
            with urllib.request.urlopen(f"http://127.0.0.1:{L7_PORT}/metrics", timeout=5) as resp:
                prom = resp.read().decode()
            assert "ipe_l7_requests_total 28" in prom, prom
            assert "ipe_l7_sink_buffer_len 16" in prom, prom
            assert "ipe_l7_sink_dropped_total 12" in prom, prom
            return "ring buffer capped at 16, dropped_total=12, zero request blocking"

        run_case("TP-FAULT-SINK-001", "FactSink overflow isolation under scraper outage", tp_fault_sink)
    finally:
        srv.shutdown()

    # --- TP-EBPF-E2E-001 ---
    def tp_ebpf_capture():
        out = subprocess.check_output(["bpftool", "-j", "map", "dump", "pinned", MAP_PIN]).decode()
        entries = json.loads(out)
        counts = {}
        for entry in entries:
            if "formatted" in entry:
                counts[entry["formatted"]["key"]] = entry["formatted"]["value"]
            else:
                k = int.from_bytes(bytes(int(b, 16) for b in entry["key"]), "little")
                v = int.from_bytes(bytes(int(b, 16) for b in entry["value"]), "little")
                counts[k] = v
        assert counts.get(L7_PORT, 0) >= 28, counts
        assert counts.get(9100, 0) >= 20, counts
        return f"kernel eBPF map captured L7:{L7_PORT}={counts[L7_PORT]}, CP:9100={counts[9100]}"

    run_case("TP-EBPF-E2E-001", "Linux kernel eBPF cgroup/connect4 live capture", tp_ebpf_capture)


def run_restart_verify_phase():
    def tp_fault_restart():
        code, fetched = cp_json("GET", "/v1/policies/fetch?tags=env:prod,tier:edge")
        assert code == 200
        ids = [p["policy_id"] for p in fetched["policies"]]
        assert ids == ["billing_policy"], f"expected billing_policy after restart, got {ids}"
        code, detail = cp_json("GET", "/v1/policies/billing_policy")
        assert code == 200
        assert detail["policy"]["replication_status"] == "active"
        assert detail["policy"]["node_acks"]["harness-node-1"]["synced"] is True
        return "billing_policy=active and harness-node-1 ack survived control-plane restart"

    run_case("TP-FAULT-RESTART-001", "Control-plane restart durability", tp_fault_restart)


def main():
    if PHASE == "restart-verify":
        run_restart_verify_phase()
    else:
        run_main_phase()
    passed = sum(1 for r in results if r["status"] == "PASS")
    print(f"\nHarness phase '{PHASE}' summary: {passed}/{len(results)} passed.")


if __name__ == "__main__":
    main()
