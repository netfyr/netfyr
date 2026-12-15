//! Pure reconciliation from policy contributions to backend-executable plans.

mod address;
mod bind;
mod diff;
mod error;
mod merge;
mod partial;
mod render;
mod types;

pub use error::ReconcileError;
pub use render::{diagnostic_text, render_changes_text, render_json, render_text};
pub use types::*;

use std::collections::{BTreeMap, BTreeSet};
use std::time::SystemTime;

use netfyr_state::plan::{
    Diagnostic as BackendDiagnostic, InterfaceId, Observation, OperationKind, StateDiff,
};
use netfyr_state::{IndexedValidationError, SchemaRegistry, State, StateMetadata};
use uuid::Uuid;

/// Reconcile policy contributions against an observation. Every executable
/// target is copied from the observation, including namespace, index, and
/// generation; callers pass `plan.diff()` directly to the backend.
pub fn reconcile(
    contributions: &[Contribution],
    observation: &Observation,
    registry: &SchemaRegistry,
    options: &MergeOptions,
) -> Result<ReconcilePlan, ReconcileError> {
    reconcile_inner(contributions, None, observation, registry, options)
}

/// Add a named static contribution to the ordinary policy inputs. Return a
/// plan only when the request selects one supported device and every change
/// falls within its explicitly supplied fields.
pub fn reconcile_partial(
    contributions: &[Contribution],
    request: &Contribution,
    observation: &Observation,
    registry: &SchemaRegistry,
    options: &MergeOptions,
) -> Result<ReconcilePlan, ReconcileError> {
    reconcile_inner(contributions, Some(request), observation, registry, options)
}

fn reconcile_inner(
    contributions: &[Contribution],
    request: Option<&Contribution>,
    observation: &Observation,
    registry: &SchemaRegistry,
    options: &MergeOptions,
) -> Result<ReconcilePlan, ReconcileError> {
    let contributions = contributions.iter().chain(request);
    let mut seen = BTreeSet::new();
    let mut duplicates = BTreeSet::new();
    for contribution in contributions.clone() {
        if !seen.insert(contribution.key.as_str()) {
            duplicates.insert(contribution.key.clone());
        }
    }
    if !duplicates.is_empty() {
        return Err(ReconcileError::DuplicateContributionKeys(
            duplicates.into_iter().collect(),
        ));
    }

    let mut validation_errors = Vec::new();
    for (state_index, contribution) in contributions.clone().enumerate() {
        for error in registry.validate_writable(&scratch_state(contribution)) {
            validation_errors.push(IndexedValidationError { state_index, error });
        }
    }
    if !validation_errors.is_empty() {
        return Err(ReconcileError::Validation(validation_errors));
    }
    // Invalid input is an error whether or not its selector binds; an
    // unmatched contribution must not let its siblings' plan through.
    for contribution in contributions.clone() {
        address::validate_contribution(contribution)?;
    }

    let binding = bind::bind(contributions, observation);
    let scope = request
        .map(|request| partial::Scope::resolve(request, &binding.devices))
        .transpose()?;

    let mut changes = Vec::new();
    let mut operations = Vec::new();
    let mut provenance = Vec::new();
    let mut value_conflicts = Vec::new();
    let mut retained_addresses = Vec::new();
    for device in &binding.devices {
        let merged = merge::merge(
            &device.observation.identity,
            &device.contributions,
            &device.observation.state.fields,
        );
        if let Some(scope) = &scope {
            retained_addresses
                .extend(scope.retained_addresses(&device.observation.identity, &merged));
        }
        value_conflicts.extend(merged.conflicts);
        let source_by_key: BTreeMap<_, _> = device
            .contributions
            .iter()
            .map(|contribution| (contribution.key.as_str(), contribution.source.clone()))
            .collect();
        let output = diff::diff_device(
            device.observation,
            &merged.fields,
            &merged.leaf_sources,
            &merged.list_elements,
            &source_by_key,
            registry,
            scope.is_some(),
        )?;
        let base = operations.len();
        changes.extend(output.changes);
        provenance.extend(output.provenance);
        for mut operation in output.operations {
            operation
                .depends_on
                .iter_mut()
                .for_each(|dependency| *dependency += base);
            operations.push(operation);
        }
    }

    value_conflicts.sort_by_key(|conflict| {
        (
            conflict.target.namespace.device,
            conflict.target.namespace.inode,
            conflict.target.index,
            format!("{:?}", conflict.identity),
        )
    });
    if let Some(scope) = &scope {
        let unrelated: Vec<_> = changes
            .iter()
            .filter(|change| !scope.includes(change))
            .cloned()
            .collect();
        if !unrelated.is_empty() {
            return Err(ReconcileError::UnrelatedChanges {
                changes: unrelated,
                conflicts: value_conflicts,
            });
        }
        if let Some(mtu) = operations
            .iter()
            .position(|operation| matches!(operation.kind, OperationKind::SetMtu(_)))
        {
            for operation in &mut operations[mtu + 1..] {
                // The partial request must stop writing if MTU dependency
                // validation discovers that its plan needs to be rebuilt.
                if operation.kind.ipv4_address().is_some() {
                    operation.depends_on.insert(0, mtu);
                }
            }
        }
    }
    if options.conflict_policy == ConflictPolicy::Reject && !value_conflicts.is_empty() {
        return Err(ReconcileError::ValueConflicts(value_conflicts));
    }
    let mut diagnostics: Vec<_> = value_conflicts
        .into_iter()
        .map(Diagnostic::ValueConflict)
        .collect();
    diagnostics.extend(
        binding
            .unmatched
            .into_iter()
            .map(Diagnostic::UnmatchedPolicy),
    );
    diagnostics.extend(retained_addresses);
    let mut diff = StateDiff {
        changes,
        operations,
        diagnostics: Vec::new(),
        partial_preconditions: scope.as_ref().map(partial::Scope::preconditions),
    };
    diff.diagnostics = diagnostics
        .iter()
        .map(|diagnostic| BackendDiagnostic {
            target: diagnostic_target(diagnostic),
            field: diagnostic_field(diagnostic),
            message: render::diagnostic_text(diagnostic),
        })
        .collect();
    Ok(ReconcilePlan::new(
        diff,
        diagnostics,
        provenance,
        scope.map(|scope| scope.update()),
    ))
}

fn scratch_state(contribution: &Contribution) -> State {
    State {
        device_type: contribution.device_type.clone(),
        match_spec: contribution.match_spec.clone(),
        fields: contribution.fields.clone(),
        source: contribution.source.clone(),
        priority: contribution.priority,
        metadata: StateMetadata {
            id: Uuid::nil(),
            created_at: SystemTime::UNIX_EPOCH,
        },
    }
}

fn diagnostic_target(diagnostic: &Diagnostic) -> Option<InterfaceId> {
    match diagnostic {
        Diagnostic::ValueConflict(conflict) => Some(conflict.target.clone()),
        Diagnostic::RetainedIpv4Address { target, .. } => Some(target.clone()),
        Diagnostic::UnmatchedPolicy(_) => None,
    }
}

fn diagnostic_field(diagnostic: &Diagnostic) -> Option<String> {
    match diagnostic {
        Diagnostic::ValueConflict(ValueConflict {
            identity: ConflictIdentity::Field { path },
            ..
        }) => Some(path.clone()),
        Diagnostic::RetainedIpv4Address { .. } => Some(address::ADDRESS_PATH.into()),
        _ => None,
    }
}
