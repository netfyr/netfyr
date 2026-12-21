# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this
project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

This file records what users and packagers see change, including changes from dependency
updates. Routine dependency refreshes, build scaffolding, test infrastructure, and
contributor tooling do not appear here; the commit log and the specs they name carry that
history. Entries cite their governing spec, if any, in parentheses.

## [Unreleased]

- License netfyr under Apache-2.0; earlier MIT grants remain available under
  their original terms (meta/000-project-setup).

- Add `netfyr-engine`, a Rust API for querying the current network namespace and
  previewing or applying static policies, with text and JSON execution reports.
  Apply does not arm a checkpoint or provide rollback (core/008-engine).

- Preview and apply named runtime IPv4 and MTU updates on one Ethernet or
  veth device. Partial planning reports retained addresses and rejects unrelated
  drift. Linux partial MTU changes require the opt-in kernel topology observer
  and a device with the generic kernel MTU setter. Rust callers using struct
  literals for `StateDiff` or `AddressObservation` must supply the new partial
  precondition, IPv4 broadcast and prefix route metric fields
  (core/013-partial-configuration-updates).

- Query namespace-bound interface state and execute explicit Ethernet/veth MTU,
  administrative-state, and IPv4 operations with dry-run validation and
  per-operation failure reports. Apply and preview also report backend request
  failures on empty plans, and a lost apply reply leaves individual outcomes
  unknown (core/004-network-backend).

- Decode YAML values from their schema path instead of globally inferring IP
  types from string contents (core/002-schema-validation).
- Add `netfyr-reconcile`: pure reconciliation that binds policy
  contributions to backend observations, merges the fields of every
  policy matching a device by priority, and plans backend-executable
  operations with diagnostics and contribution provenance. Duplicate IPv4
  addresses are not reported as conflicts when only attribute order differs.
  Programmatic contributions accept IPv4 CIDR strings as well as typed network
  values, merging equivalent addresses without losing host bits or winning
  provenance (core/005-reconciliation).
- Add tiered policy loading: `load_policy_tiers` selects policy
  definitions by name across an ordered search path
  (`DEFAULT_POLICY_PATHS`), with the highest-precedence tier shadowing a
  same-named policy (core/005-reconciliation).
- Load visible YAML file symlinks without traversing directory symlinks.
  An existing policy tier root that is not a directory is an error
  (core/003-policies).
