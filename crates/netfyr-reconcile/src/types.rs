//! Reconciliation-specific inputs, diagnostics, provenance, and plans.

use std::net::Ipv4Addr;

use indexmap::IndexMap;
use netfyr_state::plan::{InterfaceId, StateDiff};
use netfyr_state::{Match, Source, Value};

/// One source contribution to a policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Contribution {
    pub policy: String,
    pub key: String,
    pub device_type: String,
    pub match_spec: Match,
    pub fields: IndexMap<String, Value>,
    pub source: Source,
    pub priority: i32,
}

impl Contribution {
    pub fn new(
        policy: impl Into<String>,
        key: impl Into<String>,
        source: Source,
        device_type: impl Into<String>,
        match_spec: Match,
        fields: IndexMap<String, Value>,
        priority: i32,
    ) -> Self {
        Self {
            policy: policy.into(),
            key: key.into(),
            device_type: device_type.into(),
            match_spec,
            fields,
            source,
            priority,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ConflictPolicy {
    #[default]
    Resolve,
    Reject,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MergeOptions {
    pub conflict_policy: ConflictPolicy,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompetingValue {
    pub source: String,
    pub value: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConflictIdentity {
    Field { path: String },
    Address { ip: Value },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValueConflict {
    pub target: InterfaceId,
    pub identity: ConflictIdentity,
    pub competing: Vec<CompetingValue>,
    pub winner: CompetingValue,
}

/// One selector that matched no device, even if another selector from the
/// same policy matched. Identical selectors within a policy are reported once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnmatchedPolicy {
    pub policy: String,
    pub selector: Match,
}

/// Structured reconciliation diagnostics. These remain separate from the
/// backend's generic diagnostics, which receive a textual mirror.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Diagnostic {
    ValueConflict(ValueConflict),
    UnmatchedPolicy(UnmatchedPolicy),
    /// An empty address contribution did not remove this address from the
    /// merged desired list. The source is the winning contribution key.
    RetainedIpv4Address {
        target: InterfaceId,
        ip: Ipv4Addr,
        prefix_len: u8,
        source: String,
    },
}

/// Contribution-key provenance for one backend field change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangeProvenance {
    pub target: InterfaceId,
    pub field: String,
    pub source: Option<String>,
    pub element_sources: Option<Vec<String>>,
}

/// The caller's explicit input and resolved target for a one-shot update.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartialUpdate {
    pub name: String,
    pub target: InterfaceId,
    pub fields: IndexMap<String, Value>,
}

/// Reconciliation output and its provenance. A plan with a partial target
/// requires the backend's partial apply or dry-run entry point to validate
/// its scope and dependencies.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReconcilePlan {
    diff: StateDiff,
    pub diagnostics: Vec<Diagnostic>,
    pub provenance: Vec<ChangeProvenance>,
    partial_update: Option<PartialUpdate>,
}

impl ReconcilePlan {
    pub(super) fn new(
        diff: StateDiff,
        diagnostics: Vec<Diagnostic>,
        provenance: Vec<ChangeProvenance>,
        partial_update: Option<PartialUpdate>,
    ) -> Self {
        Self {
            diff,
            diagnostics,
            provenance,
            partial_update,
        }
    }

    pub fn diff(&self) -> &StateDiff {
        &self.diff
    }

    pub fn into_diff(self) -> StateDiff {
        self.diff
    }

    pub fn partial_update(&self) -> Option<&PartialUpdate> {
        self.partial_update.as_ref()
    }

    pub fn partial_target(&self) -> Option<&InterfaceId> {
        self.partial_update().map(|update| &update.target)
    }
}
