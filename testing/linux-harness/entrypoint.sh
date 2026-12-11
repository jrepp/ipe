#!/usr/bin/env bash
set -euo pipefail

CP_URL="${CP_URL:-http://127.0.0.1:9100}"
CP_TOKEN="${IPE_CP_TOKEN:?IPE_CP_TOKEN must be set}"
PHASE="${HARNESS_PHASE:-main}"
PIN_DIR="/sys/fs/bpf/ipe_harness"
PROG_PIN="${PIN_DIR}/ipe_l7_connect4"
OBJ="/tmp/l7_socket_probe.bpf.o"
CGROUP_PATH=""

cleanup() {
    if [[ -n "${CGROUP_PATH}" && -e "${PROG_PIN}" ]]; then
        bpftool cgroup detach "${CGROUP_PATH}" connect4 pinned "${PROG_PIN}" 2>/dev/null || true
    fi
    rm -rf "${PIN_DIR}" "${OBJ}" 2>/dev/null || true
}
trap cleanup EXIT

for _ in $(seq 1 60); do
    if curl -s -o /dev/null -H "Authorization: Bearer ${CP_TOKEN}" "${CP_URL}/v1/policies"; then
        break
    fi
    sleep 0.25
done
curl -sf -H "Authorization: Bearer ${CP_TOKEN}" "${CP_URL}/v1/policies" >/dev/null

if [[ "${PHASE}" == "main" ]]; then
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
fi

exec python3 /opt/ipe-harness/harness.py
