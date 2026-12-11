// Minimal verifier-clean eBPF cgroup/connect4 program for IPE L7 self-test.
// Intercepts IPv4 socket connect() calls in the attached cgroup and counts
// connections per destination port (network byte order -> host byte order).

#include <linux/bpf.h>
#include <bpf/bpf_endian.h>
#include <bpf/bpf_helpers.h>

struct {
    __uint(type, BPF_MAP_TYPE_HASH);
    __uint(max_entries, 1024);
    __type(key, __u32);
    __type(value, __u64);
} connect_counts SEC(".maps");

SEC("cgroup/connect4")
int ipe_l7_connect4(struct bpf_sock_addr *ctx) {
    __u32 port = bpf_ntohs(ctx->user_port);
    __u64 *count = bpf_map_lookup_elem(&connect_counts, &port);
    if (count) {
        __sync_fetch_and_add(count, 1);
    } else {
        __u64 init = 1;
        bpf_map_update_elem(&connect_counts, &port, &init, BPF_ANY);
    }
    // Return 1 to permit the socket connection to proceed.
    return 1;
}

char LICENSE[] SEC("license") = "Dual MIT/GPL";
