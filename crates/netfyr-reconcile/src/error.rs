use std::fmt;

use netfyr_state::plan::{FieldChange, InterfaceId};
use netfyr_state::{IndexedValidationError, Match};

use crate::ValueConflict;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReconcileError {
    Validation(Vec<IndexedValidationError>),
    DuplicateContributionKeys(Vec<String>),
    IncompleteAddressInventory {
        target: Box<InterfaceId>,
    },
    UnsafeAddressGroup {
        target: Box<InterfaceId>,
        message: String,
    },
    InvalidAddress {
        target: Box<InterfaceId>,
        message: String,
    },
    /// A contribution supplied an invalid IPv4 address object. Reported
    /// by contribution key, as the contribution may bind to no device.
    InvalidContributionAddress {
        key: String,
        message: String,
    },
    ValueConflicts(Vec<ValueConflict>),
    UnsupportedPartialFields(Vec<String>),
    PartialTargetCount {
        selector: Box<Match>,
        matches: Vec<InterfaceId>,
    },
    UnsupportedPartialTarget(Box<InterfaceId>),
    UnrelatedChanges {
        changes: Vec<FieldChange>,
        conflicts: Vec<ValueConflict>,
    },
}

impl fmt::Display for ReconcileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation(_) => f.write_str("contributions failed schema validation"),
            Self::DuplicateContributionKeys(keys) => {
                write!(f, "duplicate contribution keys: {}", keys.join(", "))
            }
            Self::IncompleteAddressInventory { target } => {
                write!(f, "{}: IPv4 inventory is incomplete", target.name)
            }
            Self::UnsafeAddressGroup { target, message } => {
                write!(f, "{}: unsafe address group: {message}", target.name)
            }
            Self::InvalidAddress { target, message } => {
                write!(f, "{}: invalid IPv4 address: {message}", target.name)
            }
            Self::InvalidContributionAddress { key, message } => {
                write!(f, "contribution {key}: invalid IPv4 address: {message}")
            }
            Self::ValueConflicts(conflicts) => write!(f, "{} value conflict(s)", conflicts.len()),
            Self::UnsupportedPartialFields(fields) => {
                write!(f, "partial updates do not support {}", fields.join(", "))
            }
            Self::PartialTargetCount { selector, matches } => {
                write!(
                    f,
                    "partial update selector {selector} must match one interface. It matched {}",
                    matches.len(),
                )?;
                if !matches.is_empty() {
                    let names: Vec<_> = matches.iter().map(|target| target.name.as_str()).collect();
                    write!(f, " ({})", names.join(", "))?;
                }
                Ok(())
            }
            Self::UnsupportedPartialTarget(target) => write!(
                f,
                "{} has type {}. Partial updates require physical Ethernet or veth",
                target.name, target.device_type,
            ),
            Self::UnrelatedChanges { changes, .. } => {
                f.write_str("reconciliation would also change")?;
                for (index, change) in changes.iter().enumerate() {
                    if index != 0 {
                        f.write_str(",")?;
                    }
                    write!(f, " {} {}", change.target.name, change.field)?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for ReconcileError {}
