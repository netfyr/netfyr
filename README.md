# netfyr

Declarative network configuration for Linux, applied over netlink.

You describe the network state you want in YAML. netfyr reads the current state from
the kernel, works out the difference, and applies it over netlink. The query and apply
paths need no daemon.

YAML values are decoded using the embedded schema at each property path. For
example, an address-looking interface name remains a string, while an
`ipv4.addresses[].ip` value uses the declared CIDR format.

Core features follow the merged requirements in [netfyr/specs](https://github.com/netfyr/specs).
See [Contributing to netfyr](CONTRIBUTING.md) for the development and review workflow.

## Engine library

Use `netfyr_engine::Engine` with a backend bound to the current network namespace.
`apply` loads and reconciles static policies before executing changes. `preview`
validates the same plan without writes, and `diff` and `plan` are aliases.
`query` returns observed state and its YAML representation from a single query.
Callers can choose policy roots and conflict handling, and render apply and preview
reports as text or versioned JSON.
Execution and dry-run errors carry the full available report, including any
confirmed operation outcomes. If a submitted apply has an unknown outcome,
query the current state before retrying.

When using query YAML as policy, select the interfaces you intend to manage.
For example, an unfiltered query can include loopback with MTU `65536`, above
the policy schema limit of `65535`. Omit that interface from the policy input.

For a runtime-only update, pass a named `PartialRequest` to
`Engine::preview_partial` or `Engine::apply_partial`. Supply one native YAML
state selecting a physical Ethernet or veth interface. Pass this state to
`PartialRequest::from_yaml` with a name distinct from the selected policies.

```yaml
match:
  name: eth0
ipv4:
  addresses:
    - ip: 192.0.2.10/24
```

Omitting `ipv4.addresses` leaves addresses outside the request. An explicit
list manages addresses on the interface. The effective list combines the
address contributions from the request and all selected policies. An empty
list contributes no addresses. Apply adds missing addresses from the effective
list and removes observed addresses outside it. When the request supplies an
empty list, preview names the policies whose addresses stay in the effective list.
Preview reports which generated IPv4 routes each address operation installs
or withdraws, including the preferred source. A rebuild removes secondaries
before their primary. The Linux backend rejects address operations that could
change configured routes or lose configured ARP neighbors or proxy entries.
It also checks the scheduled removal when an address receives a finite
lifetime. Preview describes expiry against the projected configuration.
Concurrent changes to routes, addresses or neighbors can affect what happens
when that lifetime ends. Removing an address can interrupt masqueraded
connections that use it. Predicting subnet broadcast routes for new addresses
requires Linux 5.14 or newer.

An untagged `NOARP` entry with the kernel's exact Ethernet broadcast or
multicast mapping is treated as cache. Linux exposes the same neighbor fields
for a manually added entry with those attributes.

The request merges with selected static policies at the normal static
priority. Use `with_priority` to choose another priority. Planning rejects
changes outside the requested fields and changes with unsupported dependencies.
Edited query YAML can include `enabled` if it matches the current administrative
state.

For partial MTU changes on Linux, build the backend with the
`mtu-topology-bpf` feature and open it with
`NetlinkBackend::current_with_mtu_topology` or
`NetlinkBackend::open_with_mtu_topology`. Building the probe requires Clang
with a BPF target, Linux and libbpf development headers, and libelf and zlib
development files. The running kernel needs BTF and fentry support. Run the
observer in the initial PID namespace with permission to load and attach
tracing BPF and with access to procfs. The observer uses the
`linkwatch_sync_dev` hook during an exact link query. Applying changes also
requires network administration permission in the target namespace.

The observer reads the kernel's link relationships, including dependents
hidden from namespace-local netlink. Partial MTU changes require a link
with no upper or lower links and the generic kernel MTU setter. The backend
also rejects device-bound kernel protocol handlers, PPPoE sessions in the target
namespace, and loaded or built-in RXE and eRDMA drivers whose link bindings
cannot be proven. The checks cover the stock Linux dependencies described here.

Preview shows the IPv6 MTU effect. The backend requires existing IPv6 device
configuration and a target MTU of at least 1280, and rejects changes that
would overwrite independently configured MTUs. The default backend rejects a
changed MTU in partial requests. The optional BPF program is unpinned and
released when the namespace worker closes.

Policy files remain available for the next invocation, which can reassert
stored intent. The Rust library rejects one-shot requests when selected
policies declare dynamic providers. Apply has no checkpoint or rollback.
Other resources, persistent updates, and nmstate translation depend on their
own contracts.

## Build and test

```
cargo build                    # compile the workspace
cargo test                     # Rust workspace tests
make test                      # build and run host shell checks
```

For live-kernel checks, follow the [kernel acceptance guide](tests/integration/coverage.md)
to run the probe and pytest suite in a disposable VM.

## API documentation

Run `make docs` to generate the library API reference. Open
`target/doc/netfyr_engine/index.html`; use the Crates sidebar to switch libraries.
User guides and configuration reference are at [docs.netfyr.io](https://docs.netfyr.io/).

## License

Licensed under the Apache License, Version 2.0. See [LICENSE](LICENSE) and
[NOTICE](NOTICE).
