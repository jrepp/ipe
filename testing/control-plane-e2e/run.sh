#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"
CP_IMAGE="ipe-control-plane-e2e:local"
EDGE_IMAGE="ipe-ebpf-edge-e2e:local"
POD_NAME="ipe-e2e-pod-$$"
CP_TOKEN="e2e-control-plane-token-0123456789abcdef"

if command -v podman >/dev/null 2>&1; then
    ENGINE=(podman)
    if [[ "$(uname -s)" == "Darwin" ]]; then
        if podman system connection list --format '{{.Name}}' 2>/dev/null | grep -qx 'podman-machine-default-root'; then
            ENGINE=(podman --connection podman-machine-default-root)
        fi
    fi
else
    echo "error: podman is required to run the shared-loopback 2-container pod self-test" >&2
    exit 1
fi

cleanup() {
    "${ENGINE[@]}" pod rm -f "${POD_NAME}" >/dev/null 2>&1 || true
}
trap cleanup EXIT

echo "Building control-plane container (${CP_IMAGE})..."
"${ENGINE[@]}" build -t "${CP_IMAGE}" -f "${SCRIPT_DIR}/Containerfile.control-plane" "${REPO_ROOT}"

echo "Building eBPF edge-node container (${EDGE_IMAGE})..."
"${ENGINE[@]}" build -t "${EDGE_IMAGE}" -f "${SCRIPT_DIR}/Containerfile.edge-node" "${REPO_ROOT}"

echo "Creating Podman pod (${POD_NAME}) sharing loopback..."
"${ENGINE[@]}" pod create --name "${POD_NAME}" >/dev/null

echo "Starting Container 1: real ipe-integration control-plane host..."
"${ENGINE[@]}" run -d --pod "${POD_NAME}" --name "${POD_NAME}-cp" \
    -e "IPE_CP_TOKEN=${CP_TOKEN}" \
    "${CP_IMAGE}" >/dev/null

echo "Running Container 2: privileged eBPF L7 shadow/sampling node + FactSink..."
"${ENGINE[@]}" run --rm --pod "${POD_NAME}" --name "${POD_NAME}-edge" \
    --privileged \
    -v /sys/fs/bpf:/sys/fs/bpf \
    -e "IPE_CP_TOKEN=${CP_TOKEN}" \
    -e "CP_URL=http://127.0.0.1:9100" \
    "${EDGE_IMAGE}"
