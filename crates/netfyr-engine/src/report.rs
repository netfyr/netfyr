use std::collections::BTreeMap;
use std::fmt::Write as _;

use netfyr_backend::{
    ApplyReport, BackendError, BackendErrorKind, DryRunReport, OperationContext, PlannedStatus,
    SkipReason,
};
use netfyr_reconcile::ReconcilePlan;
use netfyr_state::Warning;
use netfyr_state::plan::{Diagnostic, InterfaceId, Observation};
use serde_json::{Value as Json, json};

/// An executed plan, including its original diagnostics and any partial completion.
#[derive(Clone, Debug)]
pub struct Applied {
    pub plan: ReconcilePlan,
    pub execution: ApplyReport,
    /// The observation used to plan, including query diagnostics and completeness.
    pub observation: Observation,
    pub warnings: Vec<Warning>,
}

impl Applied {
    /// Whether no operation failed or was blocked by a failed dependency.
    pub fn is_success(&self) -> bool {
        self.execution.is_success()
    }

    /// Render the plan and its outcome without writing to an output stream.
    pub fn render_text(&self) -> String {
        self.report().render_text()
    }

    /// Render the plan and ordered outcomes in the versioned report format.
    pub fn render_json(&self) -> Json {
        self.report().render_json()
    }

    fn report(&self) -> Report<'_> {
        let outcomes = self
            .execution
            .succeeded
            .iter()
            .map(|context| (context, Outcome::Succeeded))
            .chain(
                self.execution
                    .failed
                    .iter()
                    .map(|entry| (&entry.context, Outcome::Failed(Some(&entry.error)))),
            )
            .chain(
                self.execution
                    .skipped
                    .iter()
                    .map(|entry| (&entry.context, Outcome::Skipped(&entry.reason))),
            )
            .collect();
        Report::new(
            "Apply",
            self.is_success(),
            &self.plan,
            outcomes,
            &self.execution.diagnostics,
            &self.observation.diagnostics,
            &self.warnings,
        )
    }
}

/// A plan and the result of validating it without writes.
#[derive(Clone, Debug)]
pub struct Preview {
    pub plan: ReconcilePlan,
    pub execution: DryRunReport,
    /// The observation used to plan, including query diagnostics and completeness.
    pub observation: Observation,
    pub warnings: Vec<Warning>,
}

impl Preview {
    /// Whether no operation failed validation or would be blocked.
    pub fn is_success(&self) -> bool {
        self.execution.is_success()
    }

    /// Render planned changes and their validation outcomes without writing to a stream.
    pub fn render_text(&self) -> String {
        self.report().render_text()
    }

    /// Render planned changes and ordered validation outcomes in the versioned report format.
    pub fn render_json(&self) -> Json {
        self.report().render_json()
    }

    fn report(&self) -> Report<'_> {
        let errors: BTreeMap<_, _> = self
            .execution
            .failed
            .iter()
            .map(|entry| (entry.context.index, &entry.error))
            .collect();
        let outcomes = self
            .execution
            .operations
            .iter()
            .map(|entry| {
                let outcome = match &entry.status {
                    PlannedStatus::Write => Outcome::WouldWrite,
                    PlannedStatus::Skip(reason) => Outcome::Skipped(reason),
                    PlannedStatus::Fail => {
                        Outcome::Failed(errors.get(&entry.context.index).copied())
                    }
                };
                (&entry.context, outcome)
            })
            .collect();
        Report::new(
            "Preview",
            self.is_success(),
            &self.plan,
            outcomes,
            &self.execution.diagnostics,
            &self.observation.diagnostics,
            &self.warnings,
        )
    }
}

#[derive(Clone, Copy)]
enum Outcome<'a> {
    Succeeded,
    WouldWrite,
    Failed(Option<&'a BackendError>),
    Skipped(&'a SkipReason),
}

impl Outcome<'_> {
    fn name(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::WouldWrite => "would-write",
            Self::Failed(_) => "failed",
            Self::Skipped(_) => "skipped",
        }
    }
}

struct Report<'a> {
    title: &'static str,
    success: bool,
    plan: &'a ReconcilePlan,
    outcomes: Vec<(&'a OperationContext, Outcome<'a>)>,
    backend_diagnostics: &'a [Diagnostic],
    query_diagnostics: &'a [Diagnostic],
    warnings: &'a [Warning],
}

impl<'a> Report<'a> {
    fn new(
        title: &'static str,
        success: bool,
        plan: &'a ReconcilePlan,
        mut outcomes: Vec<(&'a OperationContext, Outcome<'a>)>,
        backend_diagnostics: &'a [Diagnostic],
        query_diagnostics: &'a [Diagnostic],
        warnings: &'a [Warning],
    ) -> Self {
        outcomes.sort_by_key(|(context, _)| context.index);
        // The backend copies these plan diagnostics before adding its own.
        let backend_diagnostics = backend_diagnostics
            .strip_prefix(plan.diff().diagnostics.as_slice())
            .unwrap_or(backend_diagnostics);
        Self {
            title,
            success,
            plan,
            outcomes,
            backend_diagnostics,
            query_diagnostics,
            warnings,
        }
    }

    fn render_text(&self) -> String {
        let status = match (self.success, self.outcomes.is_empty()) {
            (true, true) => "succeeded (no operations)",
            (true, false) => "succeeded",
            (false, _) => "failed",
        };
        let mut text = format!("{} {status}\n", self.title);
        let plan = netfyr_reconcile::render_text(self.plan);
        if !plan.is_empty() {
            text.push_str("Plan by field (operation numbers show execution order)\n");
            text.push_str(&plan);
        }

        let mut devices = BTreeMap::new();
        for (context, outcome) in &self.outcomes {
            devices
                .entry(device_key(&context.target))
                .or_insert_with(|| DeviceReport::new(&context.target))
                .outcomes
                .push((*context, *outcome));
        }
        for (source, diagnostics) in [
            ("Query", self.query_diagnostics),
            ("Backend", self.backend_diagnostics),
        ] {
            for diagnostic in diagnostics {
                if let Some(target) = &diagnostic.target {
                    devices
                        .entry(device_key(target))
                        .or_insert_with(|| DeviceReport::new(target))
                        .diagnostics
                        .push((source, diagnostic));
                } else {
                    append_diagnostic(&mut text, "", source, diagnostic);
                }
            }
        }
        if !devices.is_empty() {
            text.push_str("Outcomes and diagnostics by device\n");
        }
        for device in devices.into_values() {
            let target = device.target;
            let mac = target
                .mac
                .as_deref()
                .map(|value| format!(", MAC {value}"))
                .unwrap_or_default();
            let _ = writeln!(
                text,
                "{} ({}, namespace {}/{}, ifindex {}, generation {}{mac})",
                target.name,
                target.device_type,
                target.namespace.device,
                target.namespace.inode,
                target.index,
                target.generation
            );
            for (context, outcome) in device.outcomes {
                let operation = context.kind.kind_name();
                let _ = write!(text, "  #{} {operation}", context.index);
                if let Some(address) = address_target(context) {
                    let _ = write!(text, " {address}");
                } else if let Some(field) = context.kind.field() {
                    let _ = write!(text, " {field}");
                }
                let _ = write!(text, " {}", outcome.name());
                match outcome {
                    Outcome::Failed(Some(error)) => {
                        let _ = write!(text, " ({error})");
                    }
                    Outcome::Skipped(reason) => {
                        let _ = write!(text, " ({})", skip_name(reason));
                        if let SkipReason::DependencyFailed { operations } = reason {
                            let _ = write!(text, ", blocked by operations {operations:?}");
                        }
                    }
                    _ => {}
                }
                text.push('\n');
            }
            for (source, diagnostic) in device.diagnostics {
                append_diagnostic(&mut text, "  ", source, diagnostic);
            }
        }
        for warning in self.warnings {
            let _ = writeln!(text, "Policy warning: {warning}");
        }
        text
    }

    fn render_json(&self) -> Json {
        let plan = netfyr_reconcile::render_json(self.plan);
        json!({
            "schema_version": 1,
            "success": self.success,
            "changes": plan["changes"],
            "operations": plan["operations"],
            "diagnostics": plan["diagnostics"],
            "outcomes": self.outcomes.iter().map(|(context, outcome)| json!({
                "context": context_json(context),
                "status": outcome.name(),
                "error": match outcome {
                    Outcome::Failed(error) => error.map(error_json),
                    _ => None,
                },
                "reason": match outcome {
                    Outcome::Skipped(reason) => Some(skip_json(reason)),
                    _ => None,
                },
            })).collect::<Vec<_>>(),
            "query_diagnostics": self.query_diagnostics.iter().map(diagnostic_json).collect::<Vec<_>>(),
            "backend_diagnostics": self.backend_diagnostics.iter().map(diagnostic_json).collect::<Vec<_>>(),
            "warnings": self.warnings.iter().map(|warning| json!({
                "key": warning.key,
                "known_read_only": warning.known_read_only,
            })).collect::<Vec<_>>(),
        })
    }
}

struct DeviceReport<'a> {
    target: &'a InterfaceId,
    outcomes: Vec<(&'a OperationContext, Outcome<'a>)>,
    diagnostics: Vec<(&'static str, &'a Diagnostic)>,
}

impl<'a> DeviceReport<'a> {
    fn new(target: &'a InterfaceId) -> Self {
        Self {
            target,
            outcomes: Vec::new(),
            diagnostics: Vec::new(),
        }
    }
}

fn device_key(target: &InterfaceId) -> (&str, u64, u64, u32, u64) {
    (
        &target.name,
        target.namespace.device,
        target.namespace.inode,
        target.index,
        target.generation,
    )
}

fn append_diagnostic(text: &mut String, indent: &str, source: &str, diagnostic: &Diagnostic) {
    let _ = write!(text, "{indent}{source} diagnostic");
    if let Some(field) = &diagnostic.field {
        let _ = write!(text, " ({field})");
    }
    let _ = writeln!(text, ": {}", diagnostic.message);
}

fn diagnostic_json(diagnostic: &Diagnostic) -> Json {
    json!({
        "target": diagnostic.target.as_ref().map(target_json),
        "field": diagnostic.field,
        "message": diagnostic.message,
    })
}

fn target_json(target: &InterfaceId) -> Json {
    json!({
        "namespace": {"device": target.namespace.device, "inode": target.namespace.inode},
        "index": target.index,
        "generation": target.generation,
        "name": target.name,
        "type": target.device_type,
        "mac": target.mac,
    })
}

fn context_json(context: &OperationContext) -> Json {
    json!({
        "index": context.index,
        "target": target_json(&context.target),
        "kind": context.kind.kind_name(),
        "field": context.kind.field(),
        "address": address_target(context),
    })
}

fn address_target(context: &OperationContext) -> Option<String> {
    context
        .kind
        .ipv4_address()
        .map(|address| format!("{}/{}", address.ip, address.prefix_len))
}

fn error_json(error: &BackendError) -> Json {
    let kind = match error.kind {
        BackendErrorKind::UnsupportedEntityType => "UnsupportedEntityType",
        BackendErrorKind::UnsupportedOperation => "UnsupportedOperation",
        BackendErrorKind::QueryFailed => "QueryFailed",
        BackendErrorKind::ApplyFailed => "ApplyFailed",
        BackendErrorKind::OutcomeUnknown => "OutcomeUnknown",
        BackendErrorKind::NotFound => "NotFound",
        BackendErrorKind::PermissionDenied => "PermissionDenied",
        BackendErrorKind::StaleState => "StaleState",
        BackendErrorKind::Conflict => "Conflict",
        BackendErrorKind::Internal => "Internal",
    };
    json!({
        "kind": kind,
        "message": error.message,
        "errno": error.errno,
        "extack": error.extack,
        "context": error.context.as_deref().map(context_json),
    })
}

fn skip_name(reason: &SkipReason) -> &'static str {
    match reason {
        SkipReason::AlreadySatisfied => "already-satisfied",
        SkipReason::ReadOnly => "read-only",
        SkipReason::DependencyFailed { .. } => "dependency-failed",
    }
}

fn skip_json(reason: &SkipReason) -> Json {
    let operations = match reason {
        SkipReason::DependencyFailed { operations } => Some(operations),
        _ => None,
    };
    json!({"kind": skip_name(reason), "operations": operations})
}

#[cfg(test)]
mod tests;
