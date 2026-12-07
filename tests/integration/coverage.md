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
cargo build -p netfyr-backend-probe
python3 -m pytest tests/integration \
  --backend-probe=/absolute/path/to/backend-probe \
  --disposable-environment --junitxml=/absolute/path/to/results.xml
```

Prerequisites: a virtual machine (`systemd-detect-virt --vm` must report one);
Linux network namespaces, veth, bridge, dummy and VLAN kernel support; root
with namespace and network administration capabilities; Python, pytest,
iproute2 (`ip`), `sysctl`, `setpriv` and `systemd-detect-virt`. Missing
prerequisites fail. Each case declares exactly one tier (`tier1` or `tier2`),
and unexpected skips or empty collection fail the run.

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
