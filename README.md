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

The engine is a Rust library. It does not provide a CLI, run dynamic providers,
or arm a checkpoint or rollback for apply.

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
