# eBPF + L7 Container Self-Test

Self-contained container harness that compiles, loads, and attaches a real Linux
eBPF `cgroup/connect4` program (`l7_socket_probe.bpf.c`), sends Layer 7 policy
checks over loopback TCP, and verifies that the Linux kernel eBPF map captures
the live connections.

## Run

```sh
./testing/ebpf-l7/run.sh
```

Works with Podman (using `podman-machine-default-root` on macOS) or Docker on
Linux with `CAP_BPF` / `--privileged`.
