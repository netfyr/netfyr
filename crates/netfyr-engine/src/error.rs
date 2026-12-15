use std::{fmt, io};

use netfyr_backend::BackendError;
use netfyr_policy::{PolicyError, PolicyLoadError};
use netfyr_reconcile::ReconcileError;
use netfyr_state::{
    Error as StateError, Match, Warning,
    plan::{NamespaceId, Observation},
};

use crate::{Applied, Preview};

/// The dynamic provider rejected by a one-shot operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DynamicProvider {
    Declaration { kind: String, location: String },
    Vpn,
    Dhcp,
    Ra,
}

impl fmt::Display for DynamicProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Declaration { kind, location } => write!(f, "{kind} at {location}"),
            Self::Vpn => f.write_str("VPN"),
            Self::Dhcp => f.write_str("DHCP"),
            Self::Ra => f.write_str("router advertisement"),
        }
    }
}

/// An operation failure with its originating error or complete backend report.
#[derive(Debug)]
pub enum EngineError {
    PolicyLoad(PolicyLoadError),
    PartialNameCollision {
        name: String,
        warnings: Vec<Warning>,
    },
    PartialAdminState {
        target: String,
        observation: Box<Observation>,
        warnings: Vec<Warning>,
    },
    PolicyProduction {
        policy: String,
        source: PolicyError,
        warnings: Vec<Warning>,
    },
    DynamicProvider {
        policy: String,
        provider: DynamicProvider,
        warnings: Vec<Warning>,
    },
    Reconciliation {
        source: ReconcileError,
        observation: Box<Observation>,
        warnings: Vec<Warning>,
    },
    CurrentNamespace {
        source: io::Error,
        warnings: Vec<Warning>,
    },
    NamespaceMismatch {
        current: NamespaceId,
        backend: NamespaceId,
        warnings: Vec<Warning>,
    },
    BackendQuery {
        selector: Box<Match>,
        source: BackendError,
        warnings: Vec<Warning>,
    },
    /// The backend failed to complete the plan, possibly before any write.
    BackendApply(Box<Applied>),
    BackendDryRun(Box<Preview>),
    QueryRendering {
        source: StateError,
        observation: Box<Observation>,
    },
    UnexpectedContributionSource {
        warnings: Vec<Warning>,
    },
}

impl EngineError {
    /// Preparation warnings from policy tiers that finished loading.
    pub fn warnings(&self) -> &[Warning] {
        match self {
            Self::PolicyProduction { warnings, .. }
            | Self::PartialNameCollision { warnings, .. }
            | Self::PartialAdminState { warnings, .. }
            | Self::DynamicProvider { warnings, .. }
            | Self::Reconciliation { warnings, .. }
            | Self::CurrentNamespace { warnings, .. }
            | Self::NamespaceMismatch { warnings, .. }
            | Self::BackendQuery { warnings, .. }
            | Self::UnexpectedContributionSource { warnings } => warnings,
            Self::BackendApply(report) => &report.warnings,
            Self::BackendDryRun(report) => &report.warnings,
            Self::PolicyLoad(_) | Self::QueryRendering { .. } => &[],
        }
    }

    /// The pre-execution observation, if the backend query succeeded.
    pub fn observation(&self) -> Option<&Observation> {
        match self {
            Self::Reconciliation { observation, .. }
            | Self::QueryRendering { observation, .. }
            | Self::PartialAdminState { observation, .. } => Some(observation),
            Self::BackendApply(report) => Some(&report.observation),
            Self::BackendDryRun(report) => Some(&report.observation),
            _ => None,
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PolicyLoad(error) => write!(f, "could not load policies: {error}"),
            Self::PartialNameCollision { name, .. } => {
                write!(
                    f,
                    "partial request {name:?} matches the name of a selected policy"
                )
            }
            Self::PartialAdminState { target, .. } => write!(
                f,
                "The query input's 'enabled' field differs from the current administrative state of {target}"
            ),
            Self::PolicyProduction { policy, source, .. } => {
                write!(f, "could not produce policy {policy:?}: {source}")
            }
            Self::DynamicProvider {
                policy, provider, ..
            } => write!(
                f,
                "policy {policy:?} uses dynamic provider {provider}, which is unavailable in one-shot operations"
            ),
            Self::Reconciliation { source, .. } => {
                write!(f, "could not reconcile policies: {source}")
            }
            Self::CurrentNamespace { source, .. } => {
                write!(
                    f,
                    "could not identify the current network namespace: {source}"
                )
            }
            Self::NamespaceMismatch {
                current, backend, ..
            } => write!(
                f,
                "backend namespace {backend:?} is not the current namespace {current:?}"
            ),
            Self::BackendQuery {
                selector, source, ..
            } => {
                write!(f, "backend query for {selector:?} failed: {source}")
            }
            Self::BackendApply(_) => f.write_str("backend apply did not complete the plan"),
            Self::BackendDryRun(_) => f.write_str("backend dry run did not validate the plan"),
            Self::QueryRendering { source, .. } => {
                write!(f, "could not render queried state: {source}")
            }
            Self::UnexpectedContributionSource { .. } => f.write_str(
                "policy production returned a kernel observation instead of a contribution",
            ),
        }
    }
}

impl std::error::Error for EngineError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::PolicyLoad(source) => Some(source),
            Self::PolicyProduction { source, .. } => Some(source),
            Self::Reconciliation { source, .. } => Some(source),
            Self::CurrentNamespace { source, .. } => Some(source),
            Self::BackendQuery { source, .. } => Some(source),
            Self::BackendApply(report) => report
                .execution
                .request_error
                .as_ref()
                .or_else(|| report.execution.failed.first().map(|entry| &entry.error))
                .map(|error| error as _),
            Self::BackendDryRun(report) => report
                .execution
                .request_error
                .as_ref()
                .or_else(|| report.execution.failed.first().map(|entry| &entry.error))
                .map(|error| error as _),
            Self::QueryRendering { source, .. } => Some(source),
            Self::DynamicProvider { .. }
            | Self::PartialNameCollision { .. }
            | Self::PartialAdminState { .. }
            | Self::NamespaceMismatch { .. }
            | Self::UnexpectedContributionSource { .. } => None,
        }
    }
}
