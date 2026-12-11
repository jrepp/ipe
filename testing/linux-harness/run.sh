#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
CP_IMAGE="ipe-control-plane-e2e:local"
HARNESS_IMAGE="ipe-linux-harness:local"
POD_NAME="ipe-harness-pod-$$"
CP_TOKEN="harness-control-plane-token-0123456789abcdef"

if command -v podman >/dev/null 2>&1; then
    ENGINE=(podman)
    if [[ "$(uname -s)" == "Darwin" ]]; then
        if podman system connection list --format '{{.Name}}' 2>/dev/null | grep -qx 'podman-machine-default-root'; then
            ENGINE=(podman --connection podman-machine-default-root)
        fi
    fi
else
    echo "error: podman is required to run the Linux test harness pod" >&2
    exit 1
fi

cleanup() {
    "${ENGINE[@]}" pod rm -f "${POD_NAME}" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "=== Building Linux Test Harness Images ==="
"${ENGINE[@]}" build -q -t "${CP_IMAGE}" -f "${REPO_ROOT}/testing/control-plane-e2e/Containerfile.control-plane" "${REPO_ROOT}"
"${ENGINE[@]}" build -q -t "${HARNESS_IMAGE}" -f "${SCRIPT_DIR}/Containerfile" "${REPO_ROOT}"

echo "=== Starting Podman Pod (${POD_NAME}) with Real ipe-integration Control Plane ==="
"${ENGINE[@]}" pod create --name "${POD_NAME}" >/dev/null
"${ENGINE[@]}" run -d --pod "${POD_NAME}" --name "${POD_NAME}-cp" \
    -e "IPE_CP_TOKEN=${CP_TOKEN}" \
    "${CP_IMAGE}" >/dev/null

echo "=== Phase 1: Policy Lifecycle, Replication, Security, L7 Sink, and Kernel eBPF ==="
"${ENGINE[@]}" run --rm --pod "${POD_NAME}" --name "${POD_NAME}-runner" \
    --privileged \
    -v /sys/fs/bpf:/sys/fs/bpf \
    -e "IPE_CP_TOKEN=${CP_TOKEN}" \
    -e "CP_URL=http://127.0.0.1:9100" \
    -e "HARNESS_PHASE=main" \
    "${HARNESS_IMAGE}"

echo "=== Phase 2: Restarting Control-Plane Container for TP-FAULT-RESTART-001 ==="
"${ENGINE[@]}" restart "${POD_NAME}-cp" >/dev/null
"${ENGINE[@]}" run --rm --pod "${POD_NAME}" --name "${POD_NAME}-restart-verify" \
    -e "IPE_CP_TOKEN=${CP_TOKEN}" \
    -e "CP_URL=http://127.0.0.1:9100" \
    -e "HARNESS_PHASE=restart-verify" \
    "${HARNESS_IMAGE}"

echo "=== ALL LINUX HARNESS SUITES PASSED ==="
