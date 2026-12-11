#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
IMAGE_NAME="ipe-ebpf-l7-selftest:local"

if command -v podman >/dev/null 2>&1; then
    ENGINE=(podman)
    if [[ "$(uname -s)" == "Darwin" ]]; then
        if podman system connection list --format '{{.Name}}' 2>/dev/null | grep -qx 'podman-machine-default-root'; then
            ENGINE=(podman --connection podman-machine-default-root)
        fi
    fi
elif command -v docker >/dev/null 2>&1; then
    ENGINE=(docker)
else
    echo "error: neither podman nor docker found in PATH" >&2
    exit 1
fi

echo "Building ${IMAGE_NAME} with ${ENGINE[*]}..."
"${ENGINE[@]}" build -t "${IMAGE_NAME}" -f "${SCRIPT_DIR}/Containerfile" "${SCRIPT_DIR}"

echo "Running privileged eBPF + L7 self-test..."
"${ENGINE[@]}" run --rm --privileged \
    -v /sys/fs/bpf:/sys/fs/bpf \
    "${IMAGE_NAME}"
