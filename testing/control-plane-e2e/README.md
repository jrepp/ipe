# Control-Plane + eBPF L7 2-Container End-to-End Self-Test

Runs two containers in a shared Podman pod (preserving `ipe-integration`'s
`listen_must_be_loopback` invariant):

1. **Container 1 (`ipe-control-plane-e2e:local`)**: compiles and runs the real
   `ipe-integration --host` control plane.
2. **Container 2 (`ipe-ebpf-edge-e2e:local`)**: attaches a real Linux eBPF
   `cgroup/connect4` hook, pulls immutable tag-matched policies from Container 1,
   runs L7 traffic in shadow/record mode with a fixed-buffer `FactSink`
   (scrapable in NDJSON and Prometheus/OpenMetrics formats), verifies proposal
   approval and replication lifecycle (`published -> active`), and confirms the
   kernel eBPF map captured both L7 and control-plane traffic.

## Run

```sh
./testing/control-plane-e2e/run.sh
```
