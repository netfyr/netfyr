# Backend and engine acceptance coverage

The backend suite exercises SPEC-004 through `NetworkBackend`, driven by the
`backend-probe` binary in `probe/`. The probe keeps queried identities and
observations so tests can change the kernel before executing a stale plan.
The same binary drives the `core/008-engine` one-shot API in engine cases. The harness
starts it inside the fixture namespace using `ip netns exec`, and engine mode
checks that namespace before opening the current backend. It loads policies
from test-owned directories and does not use a netfyr frontend.

Build explicitly, then copy the probe and this suite into a disposable VM:

```sh
cargo build -p netfyr-backend-probe --features mtu-topology-bpf --locked
python3 -m pytest tests/integration \
  --backend-probe=/absolute/path/to/backend-probe \
  --disposable-environment --junitxml=/absolute/path/to/results.xml
```

Prerequisites: a virtual machine (`systemd-detect-virt --vm` must report one);
Linux network namespaces, veth, bridge, dummy, VLAN and IPvlan kernel support; root
with namespace and network administration capabilities; Python, pytest,
iproute2 (`ip`), `sysctl`, `setpriv` and `systemd-detect-virt`. Missing
prerequisites fail. Each case declares exactly one tier (`tier1` or `tier2`),
and unexpected skips or empty collection fail the run.

Cases marked `mtu_topology` also require the feature-enabled probe, guest
kernel BTF, the initial PID namespace, and the privileges and kernel support to attach the MTU topology
observer. The observer reads device relationships across network namespaces.
A probe built without the feature can exercise the other cases using
`-m 'not mtu_topology'`.

The selected probe is resolved, copied once per session into a root-owned 0700
temporary directory, and only that copy is executed. The resolved original
path, the copy's SHA-256 and the kernel release are printed in the terminal
summary and, with `--junitxml`, recorded as test suite properties.

Fixtures create veth pairs directly inside unique namespaces. Setup and cleanup
use `ip`; the candidate never restores the fixture. Keep an outer VM snapshot
so an interrupted run can discard the environment independently. Never run
these privileged tests on a workstation's ordinary filesystem.

Assertions about kernel state come from independent `ip -j` observations
taken by the harness. The tests separately check probe responses for the
public report, error and query output contracts.

## Requirements and executable cases

Names below omit the common `test_` prefix. Both `test_backend.py` and
`test_backend_challenges.py` are required for a complete run; shared helpers
live in `backend_harness.py` and fixtures in `conftest.py`.

| SPEC-004 requirement | Cases |
|---|---|
| FR-001 namespace binding | `namespace_binding_and_unmanaged_preservation`, `second_backend_apply_lands_in_its_namespace`, `joined_queries_on_two_backends_return_distinct_namespace_results` |
| FR-002, FR-006, FR-007 device types | `unsupported_links_keep_type_and_reject_mutation`, `query_inventory_selectors_and_optional_fields` |
| FR-003, FR-005 error/report context | `stale_address_group_blocks_dependents_preserves_independent_progress`, `permission_error_retains_operation_context_and_blocks_dependency` |
| FR-004, FR-018 dry run | `dry_run_exposes_operations_and_never_mutates` |
| FR-008 selectors | `query_inventory_selectors_and_optional_fields` (name, MAC, `type=ethernet`, `driver=veth`, non-matching driver, MAC and PCI path) |
| FR-009 address inventory | `query_inventory_selectors_and_optional_fields` (address order, lifetimes, `addresses_complete` true for veth and false for `lo`), `deprecated_finite_address_add_and_exact_idempotence` |
| FR-010 | Not exercised by this harness. |
| FR-011 target/group freshness | `replaced_target_not_mutated_and_independent_work_continues` (`NotFound`), `reused_index_name_and_mac_does_not_reuse_identity` (`StaleState`), `stale_address_group_blocks_dependents_preserves_independent_progress`, `stale_lifetime_attributes_block_removal` |
| FR-012 explicit execution order | `explicit_same_prefix_rebuild_preserves_other_groups`, `explicit_primary_first_rebuild_accounts_for_kernel_cascade` |
| FR-013 idempotence and replacement | `apply_idempotence_and_field_preservation`, `different_existing_lifetimes_require_explicit_replacement`, `deprecated_finite_address_add_and_exact_idempotence` |
| FR-014 independent progress | `stale_address_group_blocks_dependents_preserves_independent_progress`, `replaced_target_not_mutated_and_independent_work_continues` |
| FR-015 narrow removal | `remove_secondary_preserves_device_admin_and_other_prefix`, `primary_removal_cannot_cascade_to_unplanned_secondary`, `peer_prefix_cascade_cannot_remove_another_local_group`, `unrelated_peer_and_scope_attributes_survive` |
| FR-016 defensive fields | `read_only_skip_unknown_writable_failure_and_administrative_state` |
| FR-017 same-prefix semantics | `explicit_same_prefix_rebuild_preserves_other_groups` (secondary removed first, so `promote_secondaries` does not apply) and `explicit_primary_first_rebuild_accounts_for_kernel_cascade[0]` / `[1]` (the only cases parametrized over `promote_secondaries`); `primary_removal_cannot_cascade_to_unplanned_secondary` and `peer_prefix_cascade_cannot_remove_another_local_group` pin `promote_secondaries=0` |

The backend suite collects 22 cases: 6 `tier1` and 16 `tier2`.

These live-kernel checks complement Rust tests for malformed inventory,
unsupported optional enrichment, invalid dependencies, transport failure and
cancellation. Unconfirmed writes (`OutcomeUnknown`) are not exercised here.
Those failure modes
require controlled injection; an ordinary successful kernel dump is not
evidence that its malformed counterpart is safe.

The harness does not make the guest filesystem immutable against a privileged
candidate. Results are authoritative only when retained outside the VM.

## Engine coverage

For `core/008-engine`, select the live cases in `test_engine.py` with `-m engine`. The
in-process cases below live in `crates/netfyr-engine/tests/operations.rs`
and `crates/netfyr-engine/src/report/tests.rs` unless noted.

| Requirement | Cases or structural check |
|---|---|
| FR-001, FR-002, SC-001, SC-002, SC-007 operations and lifecycle | `engine_preview_apply_and_reapply`, `preview_aliases_validate_the_apply_sequence_without_writing`, `empty_policy_tiers_succeed_and_new_policies_are_loaded_on_the_next_call`, `query_form_policy_uses_caller_match_strategy_and_preserves_warnings`. |
| FR-002, FR-004, SC-009 tier selection | `tier_selection_discards_shadowed_static_fields_and_dynamic_declarations`, `valid_higher_precedence_definition_does_not_mask_lower_tier_errors`, `resolve_applies_the_winner_and_reject_reports_conflicts_without_applying`. Policy defaults and load context also have focused cases in `crates/netfyr-policy/tests/tiers.rs`. |
| FR-003 conversion | `reversing_tiers_does_not_change_distinct_policy_keys_or_conflict_winners`, `conversion_keeps_static_origin_and_content` in `crates/netfyr-engine/src/lib.rs`. Dynamic keys are deferred. |
| FR-004, SC-005 dynamic rejection | `load_production_and_dynamic_policy_errors_precede_backend_query`, `conversion_rejects_provider_output_as_well_as_declarations` in `crates/netfyr-engine/src/lib.rs`. |
| FR-005, FR-007, SC-004 current namespace and query | `engine_query_matches_kernel_and_selector_contract`, `query_returns_yaml_and_observation_from_one_backend_call`, `query_failure_and_namespace_mismatch_prevent_execution`, `incomplete_observation_is_kept_separate_from_yaml_and_execution`. |
| FR-006, SC-008 reports | `apply_reports_each_outcome_with_original_context_and_diagnostics`, `preview_keeps_plan_order_and_surfaces_validation_errors`, `preview_aliases_validate_the_apply_sequence_without_writing`. |
| FR-008, SC-003 no-write preview | `engine_preview_apply_and_reapply`, `engine_preview_reports_failure_and_apply_continues`, `preview_aliases_validate_the_apply_sequence_without_writing`, `backend_validation_and_partial_completion_keep_typed_operation_errors`. |
| FR-009, SC-006 typed errors | `engine_preview_reports_failure_and_apply_continues`, `invalid_provider_only_domain_fails_before_backend_query`, `query_failure_and_namespace_mismatch_prevent_execution`, `unsafe_address_plan_preserves_observation_diagnostics_and_warnings`, `backend_validation_and_partial_completion_keep_typed_operation_errors`, `empty_plans_preserve_backend_request_failure_as_the_error_source`, `request_failures_render_without_fabricating_operation_outcomes`. |
| FR-010, FR-011 frontend boundary and checkpoints | `dropping_apply_drops_the_in_flight_backend_future`. Inspect the engine crate manifest and `Engine` for the absence of runtime, process, output, global mutable state, and checkpoint ownership. |

Worker disconnects are tested by controlled injection, not by killing a live
worker in pytest. A request-level `OutcomeUnknown` after submission can leave
no per-operation outcomes. Neither the empty outcome list nor the plan rows
confirm any individual result. Query the current state before retrying.

## Partial configuration updates

Select the native runtime cases in `test_partial.py` with `-m engine -k partial`.
The external profile cases also require `nmcli` with offline keyfile support.
It uses NetworkManager to create and read back a profile for the test device
with DNS settings, EAP-TLS settings and a PKCS#11 reference. The profile is
read offline, so this case covers preservation of stored settings without
requiring an active 802.1X session, DNS service or credential material.

| `core/013-partial-configuration-updates` behavior | Independent case |
|---|---|
| An already satisfied MTU request is a no-op and preserves addresses for both omitted IPv4 and an empty IPv4 map | `partial_satisfied_mtu_preserves_addresses` |
| An MTU change updates only the selected device, previews its IPv6 MTU effect, preserves IPv4 and IPv6 addresses and the owning profile, and is a no-op on repeat | `partial_changes_mtu_and_preserves_external_settings` |
| One request previews and applies an MTU change and managed IPv4 replacement on the same device | `partial_changes_mtu_and_manages_ipv4_together` |
| An IPv4 change preserves DNS settings, authentication settings and the credential reference in the owning profile | `partial_preserves_external_profile_settings` |
| An ordinary apply after a one-shot IPv4 update reasserts the stored intent | `partial_address_contribution_does_not_persist` |
| A query document still manages the explicit address list when the observed addresses change | `partial_query_document_keeps_explicit_addresses_managed` |
| Empty address list clears addresses, preserves interfaces, and lists removals in preview | `partial_empty_addresses_clears_only_the_target` |
| Preview shows the removal and replacement sequence for a same-prefix rebuild, and apply preserves other prefixes | `partial_rebuild_orders_one_prefix_and_preserves_another` with both settings of `promote_secondaries` |
| A rebuild that would lose a retained address's prefix route metric, broadcast address, label, or address protocol fails before writing | `partial_rebuild_rejects_loss_of_retained_address_attributes` |
| Preview reports generated route changes across a prefix change, an addition followed by a removal, and a rebuild that changes the preferred source | `partial_prefix_change_preserves_same_ip_local_route`, `partial_projects_addition_before_removing_previous_address`, `partial_rebuild_reports_connected_route_preferred_source_change` |
| Removing the last IPv4 address rejects configured ARP neighbors and proxy entries. Removing an address with another still present preserves a configured neighbor | `partial_last_ipv4_clear_rejects_configured_neighbor_loss`, `partial_removing_one_address_preserves_permanent_neighbor` |
| Removing the last IPv4 address can flush a kernel broadcast ARP entry, including one whose route was withdrawn earlier in the same request | `partial_last_address_clear_allows_kernel_broadcast_neighbor` |
| A finite address lifetime previews scheduled route withdrawal and ARP cache flush. The request is rejected if expiry could remove configured state or if multiple expiries could change each other's effects | `partial_previews_scheduled_ipv4_expiry_and_cache_effects`, `partial_rejects_address_expiry_with_configured_dependents`, `partial_rejects_interacting_address_expiries_before_writing` |
| Linux rejects an infinite valid lifetime with a finite preferred lifetime before writing. Adding a loopback-prefix address on veth verifies the scope Linux actually sets | `partial_rejects_finite_preferred_lifetime_on_permanent_ipv4_address`, `partial_adds_loopback_prefix_ipv4_with_global_scope_on_veth` |
| Empty address contribution reports a retained CIDR and its source; the effective list removes an address installed by another writer | `partial_empty_addresses_retains_policy_address_and_removes_external_address` |
| An unsupported IPv6 shutdown or VLAN MTU dependency prevents writes | `partial_mtu_rejects_unhandled_dependencies` |
| MTU changes fail without the observer or when the kernel reports a dependent device in another namespace | `partial_rejects_changed_mtu_without_topology_observation`, `partial_rejects_mtu_that_could_affect_other_namespaces` |
| An MTU change preserves a device-bound packet socket and its protocol binding | `partial_mtu_preserves_device_bound_packet_socket` |
| Applying a saved MTU plan rechecks topology and leaves both devices unchanged if a foreign IPvlan was attached after preview | `saved_partial_mtu_plan_rechecks_new_foreign_ipvlan` |
| A caller without `CAP_NET_ADMIN` can preview an MTU operation. The kernel rejects its write and preserves the link | `partial_mtu_requires_network_administration_privilege` |
| An MTU request that would overwrite an independently configured IPv6 interface or route MTU fails before writing | `partial_preserves_independently_configured_ipv6_mtu` |
| Other policy drift or indirect configured route loss prevents writes | `partial_rejects_unrelated_policy_drift`, `partial_address_removal_rejects_configured_route_loss` |
| Apply reports a removal rejected during preflight and marks an independently valid addition as skipped | `partial_address_removal_rejects_configured_route_loss` |
| Execution rejects an interface replaced after preview even when its index, name and MAC address match | `partial_previewed_removal_rejects_replacement_target` |
| Saved plans reject a changed broadcast or route metric and revalidate an initially satisfied address clear before writing MTU | `saved_partial_removal_rejects_recreated_address_attributes`, `saved_partial_mtu_revalidates_initially_satisfied_address_clear` |
| Changes that make an existing expiry destructive, and a new finite lifetime that would remove a pre-existing configured route, fail before writing | `partial_revalidates_existing_ipv4_expiry`, `partial_rejects_making_secondary_permanent_under_finite_primary`, `partial_expiry_preserves_preexisting_kernel_protocol_route` |
| With carrier down, a same-prefix rebuild requiring multiple additions fails before removing any address. A same-prefix replacement with one addition can proceed when link-down routes remain usable | `partial_rejects_linkdown_rebuild_before_removal`, `partial_replaces_one_address_when_carrier_is_down` |
| Preview models the connected and broadcast routes for a nonzero `0/8` subnet | `partial_zero_first_octet_projects_connected_and_broadcast_routes` |

The regular fixture matrix uses veth devices. Physical NIC coverage requires a
disposable fixture with a dedicated NIC. The external address case installs
a finite-lifetime address using `ip` to exercise the kernel state independent
of a live DHCP client. Linux can place VLAN and IPvlan devices in different
namespaces from their lower interfaces. Lowering a VLAN's parent MTU or
changing an IPvlan's parent MTU can change the child's MTU even when the
child is missing from the parent's namespace inventory. Linux partial
updates require a valid observation of a link with no upper or lower
devices and the generic kernel MTU setter before writing its MTU. The backend
also checks for device-bound kernel protocol handlers, PPPoE sessions in the
worker namespace, and RXE or eRDMA support in the running kernel. It rechecks these
dependencies and the affected MTUs during apply. These checks and the write
are separate kernel operations. The backend requires existing IPv6 device
configuration and rejects target MTUs below 1280 because Linux can flush
IPv6 routes and neighbor entries during shutdown.

The first increment defers the following modes and resources.

- Controller membership requires the Linux bridge or OVS port contract.
- IPv6 address management, routes and routing rules require owning schemas
  and providers with independent readback. This increment only observes route
  effects of supported MTU and IPv4 changes.
- DNS, hostname, OVS and OVN mutations require their respective store or
  service contracts. The offline profile checks preservation only.
- VF reset requires driver-defined values and hardware readback.
- Device lifecycle and per-interface OVS metadata are excluded from partial
  updates. They belong to their own contracts.
- The nmstate options and request description belong to the adapter. Durable
  policy edits require a revisioned store. Remote changes and external-rule
  deletion need checkpoints.
