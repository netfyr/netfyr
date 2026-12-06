use std::time::Instant;

use netfyr_backend::{FailedOperation, PlannedOperation, SkippedOperation};
use netfyr_reconcile::{Contribution, MergeOptions, reconcile};
use netfyr_state::plan::{DeviceObservation, NamespaceId, Observation};
use netfyr_state::{Match, SchemaRegistry, Source, State, Value};

use super::*;

fn device(name: &str, index: u32) -> DeviceObservation {
    let mut state = State::new(Source::Kernel);
    state.device_type = "ethernet".into();
    state.match_spec.name = Some(name.into());
    state.fields.insert("mtu".into(), Value::U64(1500));
    state.fields.insert("enabled".into(), Value::Bool(false));
    DeviceObservation {
        identity: InterfaceId {
            namespace: NamespaceId {
                device: 10,
                inode: 42,
            },
            index,
            generation: 7,
            name: name.into(),
            device_type: "ethernet".into(),
            mac: None,
        },
        state,
        addresses: Vec::new(),
        addresses_complete: true,
        observed_at: Instant::now(),
    }
}

fn contribution(
    policy: &str,
    name: &str,
    field: &str,
    value: Value,
    priority: i32,
) -> Contribution {
    Contribution::new(
        policy,
        policy,
        Source::Static {
            policy: policy.into(),
        },
        "",
        Match {
            name: Some(name.into()),
            ..Match::default()
        },
        [(field.into(), value)].into_iter().collect(),
        priority,
    )
}

fn plan() -> ReconcilePlan {
    reconcile(
        &[
            contribution("winner", "a", "mtu", Value::U64(1600), 100),
            contribution("loser", "a", "mtu", Value::U64(1700), 10),
            contribution("absent", "missing", "mtu", Value::U64(1700), 100),
            contribution("mtu", "b", "mtu", Value::U64(1600), 100),
            contribution("up", "b", "enabled", Value::Bool(true), 100),
        ],
        &Observation {
            devices: vec![device("a", 1), device("b", 2)],
            diagnostics: Vec::new(),
        },
        &SchemaRegistry::new(),
        &MergeOptions::default(),
    )
    .unwrap()
}

fn failure(context: OperationContext) -> FailedOperation {
    let mut error = BackendError::new(BackendErrorKind::PermissionDenied, "write rejected");
    error.errno = Some(1);
    error.extack = Some("Netlink error detail".into());
    error.context = Some(Box::new(context.clone()));
    FailedOperation { context, error }
}

#[test]
fn apply_reports_each_outcome_with_original_context_and_diagnostics() {
    let plan = plan();
    let operations = &plan.diff().operations;
    let mut diagnostics = plan.diff().diagnostics.clone();
    diagnostics.push(Diagnostic {
        target: Some(operations[2].target.clone()),
        field: Some("mtu".into()),
        message: "link write detail".into(),
    });
    let report = Applied {
        execution: ApplyReport {
            request_error: None,
            failed: vec![failure(OperationContext::new(0, &operations[0]))],
            skipped: vec![SkippedOperation {
                context: OperationContext::new(1, &operations[1]),
                reason: SkipReason::DependencyFailed {
                    operations: vec![0],
                },
            }],
            succeeded: vec![OperationContext::new(2, &operations[2])],
            diagnostics,
        },
        observation: Observation {
            devices: vec![device("a", 1), device("b", 2)],
            diagnostics: vec![
                Diagnostic {
                    target: Some(operations[0].target.clone()),
                    field: Some("ethernet".into()),
                    message: "driver enrichment unavailable".into(),
                },
                Diagnostic {
                    target: None,
                    field: None,
                    message: "global query detail".into(),
                },
            ],
        },
        warnings: vec![Warning {
            key: "carrier".into(),
            known_read_only: true,
        }],
        plan,
    };
    assert!(!report.is_success());
    let rendered = report.render_json();
    assert_eq!(rendered, report.render_json());
    assert_eq!(rendered["schema_version"], 1);
    assert_eq!(rendered["operation"], "apply");
    assert_eq!(rendered["success"], false);
    assert_eq!(rendered["request_error"], Json::Null);
    assert_eq!(rendered["outcomes"][0]["status"], "failed");
    assert_eq!(rendered["outcomes"][0]["context"]["index"], 0);
    assert_eq!(rendered["outcomes"][0]["context"]["target"]["name"], "a");
    assert_eq!(
        rendered["outcomes"][0]["context"]["target"]["namespace"]["inode"],
        42
    );
    let error = &rendered["outcomes"][0]["error"];
    assert_eq!(error["errno"], 1);
    assert_eq!(error["kind"], "PermissionDenied");
    assert_eq!(error["extack"], "Netlink error detail");
    assert_eq!(error["context"], rendered["outcomes"][0]["context"]);
    assert_eq!(rendered["outcomes"][1]["status"], "skipped");
    assert_eq!(
        rendered["outcomes"][1]["reason"],
        json!({"kind": "dependency-failed", "operations": [0]})
    );
    assert_eq!(rendered["outcomes"][2]["status"], "succeeded");
    assert_eq!(rendered["diagnostics"][0]["kind"], "value-conflict");
    assert_eq!(rendered["diagnostics"][0]["winner"]["source"], "winner");
    assert_eq!(rendered["diagnostics"][1]["kind"], "unmatched-policy");
    assert_eq!(rendered["diagnostics"][1]["policy"], "absent");
    assert_eq!(rendered["backend_diagnostics"].as_array().unwrap().len(), 1);
    assert_eq!(
        rendered["backend_diagnostics"][0]["message"],
        "link write detail"
    );
    assert_eq!(rendered["query_diagnostics"][0]["target"]["name"], "a");
    assert_eq!(
        rendered["query_diagnostics"][0]["message"],
        "driver enrichment unavailable"
    );
    assert_eq!(rendered["query_diagnostics"][1]["target"], Json::Null);
    assert_eq!(
        rendered["query_diagnostics"][1]["message"],
        "global query detail"
    );
    assert_eq!(rendered["warnings"][0]["key"], "carrier");
    let text = report.render_text();
    assert_eq!(text, report.render_text());
    assert!(text.starts_with("Apply failed\n"));
    assert!(text.contains("a (ethernet, namespace 10/42, ifindex 1, generation 7)\n  #0"));
    assert!(text.contains("PermissionDenied"));
    assert!(text.contains("errno 1"));
    assert!(text.contains("Netlink error detail"));
    assert!(text.contains("dependency-failed"));
    let (global, grouped) = text
        .split_once("Outcomes and diagnostics by device\n")
        .unwrap();
    let (device_a, device_b) = grouped.split_once("\nb (ethernet").unwrap();
    assert!(device_a.contains("\n  Reconciliation diagnostic: value conflict on a"));
    assert_eq!(text.matches("value conflict on a").count(), 1);
    assert!(global.contains("Reconciliation diagnostic: policy absent"));
    assert!(global.contains("matched no interfaces"));
    assert!(!device_b.contains("value conflict on a"));
    assert!(text.contains("\n  Backend diagnostic (mtu): link write detail\n"));
    assert!(text.contains("\n  Query diagnostic (ethernet): driver enrichment unavailable\n"));
    assert!(text.contains("\nQuery diagnostic: global query detail\n"));
    assert!(text.contains("carrier"));
}

#[test]
fn preview_keeps_plan_order_and_surfaces_validation_errors() {
    let plan = plan();
    let operations = &plan.diff().operations;
    let execution = DryRunReport {
        request_error: None,
        changes: plan.diff().changes.clone(),
        operations: operations
            .iter()
            .enumerate()
            .map(|(index, operation)| PlannedOperation {
                context: OperationContext::new(index, operation),
                status: if index == 1 {
                    PlannedStatus::Fail
                } else {
                    PlannedStatus::Write
                },
            })
            .collect(),
        diagnostics: plan.diff().diagnostics.clone(),
        failed: vec![failure(OperationContext::new(1, &operations[1]))],
    };
    let expected_plan = netfyr_reconcile::render_json(&plan);
    let report = Preview {
        execution,
        plan,
        observation: Observation::default(),
        warnings: Vec::new(),
    };
    assert!(!report.is_success());
    let rendered = report.render_json();
    assert_eq!(rendered["operation"], "preview");
    assert_eq!(rendered["operations"], expected_plan["operations"]);
    assert_eq!(rendered["changes"], expected_plan["changes"]);
    assert_eq!(rendered["outcomes"][0]["status"], "would-write");
    assert_eq!(rendered["outcomes"][1]["status"], "failed");
    assert_eq!(rendered["outcomes"][1]["error"]["errno"], 1);
    assert!(report.render_text().starts_with("Preview failed\n"));
    assert!(report.render_text().contains("Netlink error detail"));
}

#[test]
fn request_failures_render_without_fabricating_operation_outcomes() {
    let mut unknown =
        BackendError::new(BackendErrorKind::OutcomeUnknown, "write result unavailable");
    unknown.errno = Some(32);
    let stopped = BackendError::new(BackendErrorKind::Internal, "validation worker stopped");

    for plan in [ReconcilePlan::default(), plan()] {
        let apply = Applied {
            execution: ApplyReport {
                request_error: Some(unknown.clone()),
                ..ApplyReport::default()
            },
            plan: plan.clone(),
            observation: Observation::default(),
            warnings: Vec::new(),
        };
        let preview = Preview {
            execution: DryRunReport {
                request_error: Some(stopped.clone()),
                ..DryRunReport::default()
            },
            plan,
            observation: Observation::default(),
            warnings: Vec::new(),
        };

        assert!(!apply.is_success());
        let rendered = apply.render_json();
        assert_eq!(rendered["operation"], "apply");
        assert_eq!(rendered["success"], false);
        assert_eq!(rendered["outcomes"], json!([]));
        assert_eq!(rendered["request_error"]["kind"], "OutcomeUnknown");
        assert_eq!(rendered["request_error"]["errno"], 32);
        assert!(apply.render_text().starts_with(
            "Apply failed\nBackend request error: OutcomeUnknown: write result unavailable (errno 32)\n"
        ));

        assert!(!preview.is_success());
        let rendered = preview.render_json();
        assert_eq!(rendered["operation"], "preview");
        assert_eq!(rendered["success"], false);
        assert_eq!(rendered["outcomes"], json!([]));
        assert_eq!(rendered["request_error"]["kind"], "Internal");
        assert!(preview.render_text().starts_with(
            "Preview failed\nBackend request error: Internal: validation worker stopped\n"
        ));
    }
}
