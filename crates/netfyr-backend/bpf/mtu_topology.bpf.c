// SPDX-License-Identifier: Apache-2.0 OR GPL-2.0-only

/* Fixed-width Linux BPF UAPI types used by the libbpf headers. */
typedef unsigned char __u8;
typedef unsigned short __u16;
typedef unsigned int __u32;
typedef unsigned long long __u64;
typedef signed int __s32;
typedef signed long long __s64;
typedef __u16 __be16;
typedef __u32 __be32;
typedef __u32 __wsum;

enum { BPF_MAP_TYPE_ARRAY = 2 };

#include <bpf/bpf_core_read.h>
#include <bpf/bpf_helpers.h>
#include <bpf/bpf_tracing.h>

struct list_head {
    struct list_head *next;
} __attribute__((preserve_access_index));

struct net;

struct packet_type {
    struct net *af_packet_net;
    void *af_packet_priv;
    struct list_head list;
} __attribute__((preserve_access_index));

struct ns_common {
    unsigned int inum;
} __attribute__((preserve_access_index));

struct net {
    struct ns_common ns;
} __attribute__((preserve_access_index));

struct net_device;
struct tipc_bearer;

/* CO-RE can detect built-in RDMA drivers by their type names. */
struct rxe_dev {};
struct erdma_dev {};

struct net_device_ops {
    int (*ndo_change_mtu)(struct net_device *, int);
} __attribute__((preserve_access_index));

struct net_device {
    int ifindex;
    unsigned int mtu;
    const struct net_device_ops *netdev_ops;
    struct list_head ptype_specific;
    struct tipc_bearer *tipc_ptr;
    struct {
        struct list_head upper;
        struct list_head lower;
    } adj_list;
    struct {
        struct net *net;
    } nd_net;
} __attribute__((preserve_access_index));

struct snapshot {
    __u32 tid;
    __s32 ifindex;
    __u32 netns_inum;
    __u32 hits;
    __u32 mtu;
    __u32 flags;
};

enum {
    UPPER_NONEMPTY = 1,
    LOWER_NONEMPTY = 2,
    DRIVER_CHANGE_MTU = 4,
    TIPC_BEARER = 8,
    DEVICE_PROTOCOL_HANDLERS = 16,
    KERNEL_RDMA_MTU_CONSUMERS = 32,
};

struct {
    __uint(type, BPF_MAP_TYPE_ARRAY);
    __uint(max_entries, 1);
    __type(key, __u32);
    __type(value, struct snapshot);
} observation SEC(".maps");

static __always_inline int has_unverified_protocol_handlers(struct net_device *dev, struct net *net)
{
    const struct list_head *head = __builtin_preserve_access_index(&dev->ptype_specific);
    struct list_head *entry;

    if (BPF_CORE_READ_INTO(&entry, dev, ptype_specific.next) || !entry)
        return 1;
    if (entry == head)
        return 0;
    if (!bpf_core_field_exists(struct packet_type, list) ||
        !bpf_core_field_exists(struct packet_type, af_packet_net) ||
        !bpf_core_field_exists(struct packet_type, af_packet_priv))
        return 1;

    /* AF_PACKET sockets and fanout hooks set both fields. Their notifier
     * ignores MTU changes. Some driver selftests also set af_packet_priv.
     */
#pragma clang loop unroll(disable)
    for (int i = 0; i < 32; i++) {
        const struct packet_type *packet = (const void *)((char *)entry -
            bpf_core_field_offset(struct packet_type, list));
        struct net *packet_net;
        void *packet_priv;

        if (BPF_CORE_READ_INTO(&packet_net, packet, af_packet_net) || packet_net != net ||
            BPF_CORE_READ_INTO(&packet_priv, packet, af_packet_priv) || !packet_priv ||
            BPF_CORE_READ_INTO(&entry, entry, next) || !entry)
            return 1;
        if (entry == head)
            return 0;
    }
    return 1;
}

/*
 * A synchronous, single-link RTM_GETLINK from the observing thread calls
 * linkwatch_sync_dev with RTNL held. The adjacency lists include devices
 * whose network namespace differs from that of the link being queried.
 */
SEC("fentry/linkwatch_sync_dev")
int BPF_PROG(observe_adjacency, struct net_device *dev)
{
    __u32 key = 0;
    struct snapshot *result = bpf_map_lookup_elem(&observation, &key);
    int (*change_mtu)(struct net_device *, int);
    const struct net_device_ops *ops;
    struct tipc_bearer *tipc = 0;
    struct list_head *upper, *lower;
    unsigned int mtu, inum;
    struct net *net;
    int ifindex;

    if (!result || result->tid != (__u32)bpf_get_current_pid_tgid())
        return 0;
    if (BPF_CORE_READ_INTO(&ifindex, dev, ifindex) || ifindex != result->ifindex)
        return 0;
    if (BPF_CORE_READ_INTO(&net, dev, nd_net.net) || !net ||
        BPF_CORE_READ_INTO(&inum, net, ns.inum) || inum != result->netns_inum)
        return 0;
    if (BPF_CORE_READ_INTO(&mtu, dev, mtu) || !mtu ||
        BPF_CORE_READ_INTO(&upper, dev, adj_list.upper.next) || !upper ||
        BPF_CORE_READ_INTO(&lower, dev, adj_list.lower.next) || !lower)
        return 0;
    if (BPF_CORE_READ_INTO(&ops, dev, netdev_ops) || !ops ||
        BPF_CORE_READ_INTO(&change_mtu, ops, ndo_change_mtu))
        return 0;
    /* The kernel includes this field only in builds with TIPC enabled. */
    if (bpf_core_field_exists(dev->tipc_ptr) &&
        BPF_CORE_READ_INTO(&tipc, dev, tipc_ptr))
        return 0;

    result->mtu = mtu;
    result->flags =
        (upper != __builtin_preserve_access_index(&dev->adj_list.upper) ? UPPER_NONEMPTY : 0) |
        (lower != __builtin_preserve_access_index(&dev->adj_list.lower) ? LOWER_NONEMPTY : 0) |
        (change_mtu ? DRIVER_CHANGE_MTU : 0) |
        (tipc ? TIPC_BEARER : 0) |
        (has_unverified_protocol_handlers(dev, net) ? DEVICE_PROTOCOL_HANDLERS : 0) |
        (bpf_core_type_exists(struct rxe_dev) || bpf_core_type_exists(struct erdma_dev) ?
            KERNEL_RDMA_MTU_CONSUMERS : 0);
    result->hits++;
    return 0;
}

char LICENSE[] SEC("license") = "GPL v2";
