#!/usr/bin/env bash
set -euo pipefail

PIN_DIR="/sys/fs/bpf/ipe_selftest"
PROG_PIN="${PIN_DIR}/ipe_l7_connect4"
MAP_PIN="${PIN_DIR}/connect_counts"
OBJ="/tmp/l7_socket_probe.bpf.o"
PORT=18080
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

echo "[1/6] Kernel & BPF environment"
uname -a
bpftool version
if ! mountpoint -q /sys/fs/bpf; then
    mount -t bpf bpf /sys/fs/bpf
fi
rm -rf "${PIN_DIR}"
mkdir -p "${PIN_DIR}"

echo "[2/6] Compiling eBPF program (l7_socket_probe.bpf.c -> BPF ELF)"
clang -O2 -g -target bpf -c l7_socket_probe.bpf.c -o "${OBJ}"
llvm-objdump -h "${OBJ}" | grep -E "cgroup/connect4|\.maps"

echo "[3/6] Loading eBPF program into kernel & pinning map"
bpftool prog load "${OBJ}" "${PROG_PIN}" pinmaps "${PIN_DIR}"
bpftool prog show pinned "${PROG_PIN}"

# Resolve container's cgroupv2 directory
CGROUP_REL="$(awk -F: '$1 == "0" {print $3}' /proc/self/cgroup)"
if [[ -d "/sys/fs/cgroup${CGROUP_REL}" ]]; then
    CGROUP_PATH="/sys/fs/cgroup${CGROUP_REL}"
else
    CGROUP_PATH="/sys/fs/cgroup"
fi
echo "[4/6] Attaching cgroup/connect4 eBPF hook to ${CGROUP_PATH}"
bpftool cgroup attach "${CGROUP_PATH}" connect4 pinned "${PROG_PIN}"
bpftool cgroup show "${CGROUP_PATH}"

echo "[5/6] Running L7 policy + rolling adjacency traffic through eBPF hook on 127.0.0.1:${PORT}"
python3 - <<'PY' &
import http.server
import json
import time

MAX_EDGES = 100
edges = {}  # subject -> list of (relation, object, expires_at)

def record_edge(caller, target, ttl=300):
    now = int(time.time())
    lst = [e for e in edges.get(caller, []) if not (e[0] == "calls" and e[1] == target)]
    if len(lst) >= MAX_EDGES:
        lst.pop(0)
    lst.append(("calls", target, now + ttl))
    edges[caller] = lst

def edge_exists(caller, rel, target):
    now = int(time.time())
    return any(e[0] == rel and e[1] == target and e[2] > now for e in edges.get(caller, []))

class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        caller = self.headers.get("x-caller-id", "")
        target = self.headers.get("x-target-service", "")
        if self.path == "/v1/l7/check":
            if target == "svc:auth" and caller:
                record_edge(caller, target)
                self._reply(200, {"decision": "allow"})
            elif target == "svc:billing" and edge_exists(caller, "calls", "svc:auth"):
                record_edge(caller, target)
                self._reply(200, {"decision": "allow"})
            else:
                record_edge(caller, target)
                self._reply(403, {"decision": "deny"})
            return
        self._reply(404, {"error": "not_found"})

    def _reply(self, code, body):
        payload = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, fmt, *args):
        pass

http.server.HTTPServer(("127.0.0.1", 18080), Handler).serve_forever()
PY
SERVER_PID=$!

# Wait for server
for _ in $(seq 1 30); do
    if curl -s -o /dev/null "http://127.0.0.1:${PORT}/v1/l7/check"; then
        break
    fi
    sleep 0.1
done

CODE1="$(curl -s -o /dev/null -w '%{http_code}' -H 'x-caller-id: svc:api' -H 'x-target-service: svc:billing' "http://127.0.0.1:${PORT}/v1/l7/check")"
CODE2="$(curl -s -o /dev/null -w '%{http_code}' -H 'x-caller-id: svc:api' -H 'x-target-service: svc:auth' "http://127.0.0.1:${PORT}/v1/l7/check")"
CODE3="$(curl -s -o /dev/null -w '%{http_code}' -H 'x-caller-id: svc:api' -H 'x-target-service: svc:billing' "http://127.0.0.1:${PORT}/v1/l7/check")"

echo "L7 check responses: pre-auth billing=${CODE1}, auth=${CODE2}, post-auth billing=${CODE3}"
test "${CODE1}" = "403"
test "${CODE2}" = "200"
test "${CODE3}" = "200"

echo "[6/6] Verifying kernel eBPF map captured live TCP connects to port ${PORT}"
MAP_JSON="$(bpftool -j map dump pinned "${MAP_PIN}")"
echo "BPF map dump: ${MAP_JSON}"
python3 - "${MAP_JSON}" "${PORT}" <<'PY'
import json, sys
entries = json.loads(sys.argv[1])
target_port = int(sys.argv[2])
found = 0
for entry in entries:
    if "formatted" in entry:
        key = entry["formatted"]["key"]
        val = entry["formatted"]["value"]
    else:
        key = int.from_bytes(bytes(int(b, 16) for b in entry["key"]), "little")
        val = int.from_bytes(bytes(int(b, 16) for b in entry["value"]), "little")
    if key == target_port:
        found = val
assert found >= 3, f"expected >= 3 eBPF-captured connects on port {target_port}, got {found}"
print(f"PASS: Linux kernel eBPF cgroup/connect4 captured {found} connections on port {target_port}")
PY
