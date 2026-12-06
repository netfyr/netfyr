use std::{fmt, io};

use netfyr_backend::BackendError;
use netfyr_policy::{PolicyError, PolicyLoadError};
use netfyr_reconcile::ReconcileError;
use netfyr_state::{Error as StateError, Match, plan::NamespaceId};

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
    PolicyProduction {
        policy: String,
        source: PolicyError,
    },
    DynamicProvider {
        policy: String,
        provider: DynamicProvider,
    },
    Reconciliation(ReconcileError),
    CurrentNamespace(io::Error),
    NamespaceMismatch {
        current: NamespaceId,
        backend: NamespaceId,
    },
    BackendQuery {
        selector: Box<Match>,
        source: BackendError,
    },
    /// The backend executed the plan but could not complete every operation.
    BackendApply(Box<Applied>),
    /// The backend could not validate every operation without writes.
    BackendDryRun(Box<Preview>),
    QueryRendering(StateError),
    UnexpectedContributionSource,
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PolicyLoad(error) => write!(f, "could not load policies: {error}"),
            Self::PolicyProduction { policy, source } => {
                write!(f, "could not produce policy {policy:?}: {source}")
            }
            Self::DynamicProvider { policy, provider } => write!(
                f,
                "policy {policy:?} uses dynamic provider {provider}, which is unavailable in one-shot operations"
            ),
            Self::Reconciliation(error) => write!(f, "could not reconcile policies: {error}"),
            Self::CurrentNamespace(error) => {
                write!(
                    f,
                    "could not identify the current network namespace: {error}"
                )
            }
            Self::NamespaceMismatch { current, backend } => write!(
                f,
                "backend namespace {backend:?} is not the current namespace {current:?}"
            ),
            Self::BackendQuery { selector, source } => {
                write!(f, "backend query for {selector:?} failed: {source}")
            }
            Self::BackendApply(_) => f.write_str("backend apply did not complete the plan"),
            Self::BackendDryRun(_) => f.write_str("backend dry run did not validate the plan"),
            Self::QueryRendering(error) => write!(f, "could not render queried state: {error}"),
            Self::UnexpectedContributionSource => f.write_str(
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
            Self::Reconciliation(source) => Some(source),
            Self::CurrentNamespace(source) => Some(source),
            Self::BackendQuery { source, .. } => Some(source),
            Self::BackendApply(report) => report
                .execution
                .failed
                .first()
                .map(|entry| &entry.error as _),
            Self::BackendDryRun(report) => report
                .execution
                .failed
                .first()
                .map(|entry| &entry.error as _),
            Self::QueryRendering(source) => Some(source),
            Self::DynamicProvider { .. }
            | Self::NamespaceMismatch { .. }
            | Self::UnexpectedContributionSource => None,
        }
    }
}
