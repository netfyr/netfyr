//! Observe a Linux network namespace and execute explicit, ordered operations.

mod executor;
mod linux;
mod registry;
mod report;
mod worker;

use std::future::Future;
use std::pin::Pin;

use netfyr_state::Match;
use netfyr_state::plan::{InterfaceId, NamespaceId, Observation, OperationKind, StateDiff};

pub use registry::BackendRegistry;
pub use report::{
    ApplyReport, BackendError, BackendErrorKind, DryRunReport, FailedOperation, OperationContext,
    PlannedOperation, PlannedStatus, SkipReason, SkippedOperation,
};
pub use worker::NetlinkBackend;

pub const ETHERNET: &str = "ethernet";

pub type BackendFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait NetworkBackend: Send + Sync {
    /// The network namespace every query and write of this backend uses.
    fn namespace(&self) -> NamespaceId;

    /// Device types this backend may modify.
    fn supported_entities(&self) -> &'static [&'static str];

    fn supports_operation(&self, kind: &OperationKind) -> bool {
        !matches!(kind, OperationKind::AddEntity | OperationKind::RemoveEntity)
    }

    /// A selector naming an interface that does not exist returns `NotFound`;
    /// any other miss, including a named interface failing another
    /// criterion, returns an empty observation.
    fn query<'a>(
        &'a self,
        selector: &'a Match,
    ) -> BackendFuture<'a, Result<Observation, BackendError>>;

    fn query_all(&self) -> BackendFuture<'_, Result<Observation, BackendError>> {
        Box::pin(async move { self.query(&Match::default()).await })
    }

    /// Execute the plan in order and report the outcomes. If the worker's
    /// reply is lost, the report carries a request error rather than guessing
    /// which operations took effect. Dropping the future stops before the next
    /// write; a write already submitted can still complete without being reported.
    fn apply<'a>(&'a self, diff: &'a StateDiff) -> BackendFuture<'a, ApplyReport>;

    /// Validate against projected state without writing. Request errors are
    /// reported even when there are no operations to validate.
    fn dry_run<'a>(&'a self, diff: &'a StateDiff) -> BackendFuture<'a, DryRunReport>;

    /// Validate a one-shot update on one existing Ethernet or veth device.
    /// Backends must opt into writes by checking resource-specific side effects.
    fn dry_run_partial<'a>(
        &'a self,
        target: &'a InterfaceId,
        diff: &'a StateDiff,
    ) -> BackendFuture<'a, DryRunReport> {
        Box::pin(async move {
            match executor::validate_partial(self, target, diff).await {
                Ok(()) => self.dry_run(diff).await,
                Err(error) => {
                    executor::preview_report(diff, executor::partial_request_failed(diff, error))
                }
            }
        })
    }

    /// Apply a one-shot update after validating all its operations. Backends
    /// must recheck dependencies before writing.
    fn apply_partial<'a>(
        &'a self,
        target: &'a InterfaceId,
        diff: &'a StateDiff,
    ) -> BackendFuture<'a, ApplyReport> {
        Box::pin(async move {
            if let Err(error) = executor::validate_partial(self, target, diff).await {
                return executor::partial_request_failed(diff, error);
            }
            let preview = self.dry_run(diff).await;
            match executor::preflight_failure(preview) {
                Some(report) => report,
                None => self.apply(diff).await,
            }
        })
    }
}
