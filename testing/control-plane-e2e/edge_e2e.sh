#!/usr/bin/env bash
set -euo pipefail

CP_URL="${CP_URL:-http://127.0.0.1:9100}"
CP_TOKEN="${IPE_CP_TOKEN:?IPE_CP_TOKEN must be set}"
NODE_ID="ebpf-edge-node-1"
NODE_TAGS="env:prod,tier:edge"
L7_PORT=18080

PIN_DIR="/sys/fs/bpf/ipe_e2e"
PROG_PIN="${PIN_DIR}/ipe_l7_connect4"
MAP_PIN="${PIN_DIR}/connect_counts"
OBJ="/tmp/l7_socket_probe.bpf.o"
SERVER_PID=""
CGROUP_PATH=""

cleanup() {
    if [[ -n "${SERVER_PID}" ]]; then
        kill "${SERVER_PID}" 2>/dev/null || true
    fi
    if [[ -n "${CGROUP_PATH}" && -e "${PROG_PIN}" ]]; then
        bpftool cgroup detach "${CGROUP_PATH}" connect4 pinned "${PROG_PIN}" 2>/dev/null || true
    fi
    rm -rf "${PIN_DIR}" "${OBJ}" 2>/dev/null || true
}
trap cleanup EXIT

echo "[1/8] Waiting for real ipe-integration control-plane container at ${CP_URL}"
for _ in $(seq 1 60); do
    if curl -s -o /dev/null -H "Authorization: Bearer ${CP_TOKEN}" "${CP_URL}/v1/policies"; then
        break
    fi
    sleep 0.25
done
curl -sf -H "Authorization: Bearer ${CP_TOKEN}" "${CP_URL}/v1/policies" >/dev/null
echo "Control plane reachable."

echo "[2/8] Compiling, loading, and attaching Linux eBPF cgroup/connect4 hook"
if ! mountpoint -q /sys/fs/bpf; then
    mount -t bpf bpf /sys/fs/bpf
fi
rm -rf "${PIN_DIR}"
mkdir -p "${PIN_DIR}"
clang -O2 -g -target bpf -c l7_socket_probe.bpf.c -o "${OBJ}"
bpftool prog load "${OBJ}" "${PROG_PIN}" pinmaps "${PIN_DIR}"
CGROUP_REL="$(awk -F: '$1 == "0" {print $3}' /proc/self/cgroup)"
if [[ -d "/sys/fs/cgroup${CGROUP_REL}" ]]; then
    CGROUP_PATH="/sys/fs/cgroup${CGROUP_REL}"
else
    CGROUP_PATH="/sys/fs/cgroup"
fi
bpftool cgroup attach "${CGROUP_PATH}" connect4 pinned "${PROG_PIN}"

echo "[3/8] Agent configures fixed test-policy slots + submits unapproved proposal on control plane"
python3 - "${CP_URL}" "${CP_TOKEN}" <<'PY'
import json, sys, urllib.request

cp_url, token = sys.argv[1], sys.argv[2]

def req(method, path, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    r = urllib.request.Request(
        f"{cp_url}{path}",
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(r, timeout=5) as resp:
        return resp.status, json.loads(resp.read().decode())

def make_doc(pid, title):
    return {
        "id": pid,
        "title": title,
        "data": {"schema": {"type": "record", "fields": {}}, "value": {}},
        "sections": [
            {
                "id": "sec_1",
                "title": "Require auth edge before billing",
                "rule": {
                    "kind": "modeled",
                    "source": 'language 2\npolicy Billing: "billing"\ntriggers when true\nrequires true\n',
                },
            }
        ],
    }

# 1. Agent installs shadow test policy for env=prod, tier=edge (requests enforce -> host forces shadow)
code, body = req("PUT", "/v1/test-policies/shadow_billing", {
    "document": make_doc("shadow_billing", "Shadow Billing Sampling"),
    "targeting": {"target_tags": {"env": "prod", "tier": "edge"}, "sample_rate_bps": 10000, "mode": "enforce"},
})
assert code == 200 and body["policy"]["targeting"]["mode"] == "shadow", body
assert body["policy"]["replication_status"] == "published", body

# 2. Agent installs dev-only test policy (must not match prod/edge node)
code, _ = req("PUT", "/v1/test-policies/shadow_dev", {
    "document": make_doc("shadow_dev", "Shadow Dev Sampling"),
    "targeting": {"target_tags": {"env": "dev"}, "sample_rate_bps": 10000, "mode": "shadow"},
})
assert code == 200

# 3. Agent proposes a promoted policy (unapproved -> must not replicate yet)
code, prop = req("POST", "/v1/proposals", {
    "policy_id": "prod_billing_guard",
    "base_revision": 0,
    "author": "agent-observer",
    "rationale": "Promote billing guard after shadow sampling",
    "candidate": make_doc("prod_billing_guard", "Prod Billing Guard v1"),
    "submit": True,
})
assert code == 201, prop
with open("/tmp/proposal_id", "w") as f:
    f.write(prop["proposal"]["id"])
print(f"Created shadow_billing (forced shadow), shadow_dev, and unapproved proposal {prop['proposal']['id']}")
PY

echo "[4/8] Edge node pulls immutable tag-matched policies (env:prod,tier:edge)"
FETCH1="$(curl -sf -H "Authorization: Bearer ${CP_TOKEN}" "${CP_URL}/v1/policies/fetch?tags=${NODE_TAGS}")"
python3 - "${FETCH1}" <<'PY'
import json, sys
data = json.loads(sys.argv[1])
ids = [p["policy_id"] for p in data["policies"]]
assert ids == ["shadow_billing"], f"expected only shadow_billing, got {ids}"
assert data["policies"][0]["targeting"]["mode"] == "shadow"
with open("/tmp/shadow_rev", "w") as f:
    json.dump(data["policies"][0], f)
print(f"Fetched immutable policy: shadow_billing rev={data['policies'][0]['revision']} digest={data['policies'][0]['document_digest'][:20]}...")
PY

echo "[5/8] Starting L7 shadow-sampling node + fixed-buffer FactSink (NDJSON + Prometheus) on 127.0.0.1:${L7_PORT}"
python3 - <<'PY' &
import collections, http.server, json, time, urllib.parse

MAX_EDGES = 100
SINK_CAP = 64
edges = {}
sink = collections.deque(maxlen=SINK_CAP)
stats = {"seq": 0, "dropped": 0, "requests": 0, "edges": 0, "allow": 0, "deny": 0}

def record_edge(caller, target, ttl=300):
    now = int(time.time())
    lst = [e for e in edges.get(caller, []) if not (e[0] == "calls" and e[1] == target)]
    if len(lst) >= MAX_EDGES:
        lst.pop(0)
    lst.append(("calls", target, now + ttl))
    edges[caller] = lst
    stats["edges"] += 1

def edge_exists(caller, rel, target):
    now = int(time.time())
    return any(e[0] == rel and e[1] == target and e[2] > now for e in edges.get(caller, []))

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path == "/v1/l7/check":
            caller = self.headers.get("x-caller-id", "")
            target = self.headers.get("x-target-service", "")
            # Record + shadow test mode: never block traffic (always 200 OK).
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
            if len(sink) == SINK_CAP:
                stats["dropped"] += 1
            sink.append({
                "seq": stats["seq"],
                "observed_at": int(time.time()),
                "mode": "shadow",
                "caller": caller,
                "target": target,
                "decision": decision,
            })
            payload = json.dumps({"mode": "shadow", "decision": decision}).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("x-ipe-mode", "shadow")
            self.send_header("x-ipe-decision", decision)
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)
            return
        if parsed.path == "/v1/l7/sink":
            body = "".join(json.dumps(e) + "\n" for e in sink).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/x-ndjson; charset=utf-8")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        if parsed.path == "/metrics":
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

http.server.HTTPServer(("127.0.0.1", 18080), Handler).serve_forever()
PY
SERVER_PID=$!

for _ in $(seq 1 30); do
    if curl -s -o /dev/null "http://127.0.0.1:${L7_PORT}/metrics"; then
        break
    fi
    sleep 0.1
done

# Drive 3 L7 shadow requests through the kernel eBPF hook (all pass with 200 OK in shadow mode)
for pair in "svc:api svc:billing" "svc:api svc:auth" "svc:api svc:billing"; do
    read -r caller target <<< "${pair}"
    code="$(curl -s -o /dev/null -w '%{http_code}' -H "x-caller-id: ${caller}" -H "x-target-service: ${target}" "http://127.0.0.1:${L7_PORT}/v1/l7/check")"
    test "${code}" = "200"
done

echo "[6/8] Scraping FactSink in NDJSON and Prometheus (OpenMetrics) formats"
NDJSON="$(curl -sf "http://127.0.0.1:${L7_PORT}/v1/l7/sink")"
PROM="$(curl -sf "http://127.0.0.1:${L7_PORT}/metrics")"
python3 - "${NDJSON}" "${PROM}" <<'PY'
import json, sys
events = [json.loads(line) for line in sys.argv[1].strip().splitlines()]
assert len(events) == 3, events
assert [e["decision"] for e in events] == ["deny", "allow", "allow"], events
prom = sys.argv[2]
assert 'ipe_l7_requests_total 3' in prom, prom
assert 'ipe_l7_decisions_total{mode="shadow",decision="allow"} 2' in prom, prom
assert 'ipe_l7_decisions_total{mode="shadow",decision="deny"} 1' in prom, prom
print("FactSink NDJSON (3 streamed events) and Prometheus scrape verified.")
PY

echo "[7/8] Node acks shadow_billing; control plane approves & releases prod_billing_guard; node pulls & acks"
python3 - "${CP_URL}" "${CP_TOKEN}" "${NODE_ID}" <<'PY'
import json, sys, urllib.request

cp_url, token, node_id = sys.argv[1], sys.argv[2], sys.argv[3]
with open("/tmp/shadow_rev") as f:
    shadow = json.load(f)
with open("/tmp/proposal_id") as f:
    prop_id = f.read().strip()

def req(method, path, payload=None):
    data = json.dumps(payload).encode() if payload is not None else None
    r = urllib.request.Request(
        f"{cp_url}{path}",
        data=data,
        method=method,
        headers={
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
        },
    )
    with urllib.request.urlopen(r, timeout=5) as resp:
        return resp.status, json.loads(resp.read().decode())

# Node acks shadow_billing -> Published transitions to Active
code, ack = req("POST", "/v1/policies/shadow_billing/ack", {
    "node_id": node_id,
    "tags": {"env": "prod", "tier": "edge"},
    "revision": shadow["revision"],
    "document_digest": shadow["document_digest"],
    "mode": "shadow",
    "sampled_count": 3,
    "allow_count": 2,
    "deny_count": 1,
})
assert code == 200 and ack["replication_status"] == "active", ack
assert ack["node_acks"][node_id]["synced"] is True

# Control plane approves & releases prod_billing_guard
code, _ = req("POST", f"/v1/proposals/{prop_id}/approve", {"reviewer": "sec-admin", "comment": "Approved"})
assert code == 200
code, rel = req("POST", f"/v1/proposals/{prop_id}/release", {
    "targeting": {"target_tags": {"env": "prod", "tier": "edge"}, "sample_rate_bps": 10000, "mode": "shadow"}
})
assert code == 200
imm = rel["immutable_revision"]

# Node fetches again -> now sees both shadow_billing and prod_billing_guard
code, fetched = req("GET", "/v1/policies/fetch?tags=env:prod,tier:edge")
ids = sorted(p["policy_id"] for p in fetched["policies"])
assert ids == ["prod_billing_guard", "shadow_billing"], ids

# Node fetches exact immutable revision and acks it -> Active + synced
code, exact = req("GET", f"/v1/policies/prod_billing_guard/revisions/{imm['revision']}")
assert code == 200 and exact["revision"]["document_digest"] == imm["document_digest"]

code, ack2 = req("POST", "/v1/policies/prod_billing_guard/ack", {
    "node_id": node_id,
    "tags": {"env": "prod", "tier": "edge"},
    "revision": imm["revision"],
    "document_digest": imm["document_digest"],
    "mode": "shadow",
    "sampled_count": 3,
    "allow_count": 2,
    "deny_count": 1,
})
assert code == 200 and ack2["replication_status"] == "active", ack2
print("Replication lifecycle verified: shadow_billing=active, prod_billing_guard=active (synced).")
PY

echo "[8/8] Verifying Linux kernel eBPF map captured both L7 (${L7_PORT}) and control-plane (9100) traffic"
MAP_JSON="$(bpftool -j map dump pinned "${MAP_PIN}")"
echo "BPF map dump: ${MAP_JSON}"
python3 - "${MAP_JSON}" "${L7_PORT}" <<'PY'
import json, sys
entries = json.loads(sys.argv[1])
l7_port = int(sys.argv[2])
counts = {}
for entry in entries:
    if "formatted" in entry:
        counts[entry["formatted"]["key"]] = entry["formatted"]["value"]
    else:
        k = int.from_bytes(bytes(int(b, 16) for b in entry["key"]), "little")
        v = int.from_bytes(bytes(int(b, 16) for b in entry["value"]), "little")
        counts[k] = v
assert counts.get(l7_port, 0) >= 3, f"expected >= 3 eBPF connects on L7 port {l7_port}, got {counts}"
assert counts.get(9100, 0) >= 5, f"expected >= 5 eBPF connects on control-plane port 9100, got {counts}"
print(f"PASS: 2-container e2e verified! Kernel eBPF captured L7:{l7_port}={counts[l7_port]} and CP:9100={counts[9100]} connections.")
PY
