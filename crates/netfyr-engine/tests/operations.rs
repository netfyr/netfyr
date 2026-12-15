use std::error::Error as _;
use std::fs;
use std::future::{Future, pending};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use netfyr_backend::{
    ApplyReport, BackendError, BackendErrorKind, BackendFuture, DryRunReport, FailedOperation,
    NetworkBackend, OperationContext, PlannedOperation, PlannedStatus,
};
use netfyr_engine::{
    ApplyOutcome, DynamicProvider, Engine, EngineError, MatchBy, OperationOptions, PartialRequest,
};
use netfyr_policy::PolicyError;
use netfyr_reconcile::{ConflictPolicy, Diagnostic, ReconcileError};
use netfyr_state::plan::{
    DeviceObservation, InterfaceId, NamespaceId, Observation, Operation, OperationKind, StateDiff,
};
use netfyr_state::{Match, Source, State, Value, Warning, to_yaml_query};

struct Policies(PathBuf);

impl Policies {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let time = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let root = std::env::temp_dir().join(format!(
            "netfyr-engine-{}-{}-{}",
            std::process::id(),
            time.as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed),
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn write(&self, name: &str, yaml: &str) {
        fs::write(self.0.join(name), yaml).unwrap();
    }

    fn options(&self) -> OperationOptions {
        OperationOptions {
            policy_roots: vec![self.0.clone()],
            ..OperationOptions::default()
        }
    }
}

impl Drop for Policies {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Call {
    Query(Match),
    Apply(Vec<Operation>),
    DryRun(Vec<Operation>),
    PartialApply(InterfaceId),
    PartialDryRun(InterfaceId),
    ApplyDropped,
}

struct ApplyDrop<'a>(&'a Mutex<Vec<Call>>);

impl Drop for ApplyDrop<'_> {
    fn drop(&mut self) {
        self.0.lock().unwrap().push(Call::ApplyDropped);
    }
}

struct Stub {
    namespace: NamespaceId,
    state: Mutex<Observation>,
    calls: Mutex<Vec<Call>>,
    query_failure: Option<BackendError>,
    request_failure: Option<BackendError>,
    fail_first_operation: bool,
    pending_apply: bool,
}

impl Stub {
    fn new() -> Self {
        let metadata = fs::metadata("/proc/thread-self/ns/net").unwrap();
        let namespace = NamespaceId {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let mut state = State::new(Source::Kernel);
        state.device_type = "ethernet".into();
        state.match_spec = Match {
            name: Some("eth0".into()),
            r#type: Some("ethernet".into()),
            ..Match::default()
        };
        state
            .fields
            .insert("name".into(), Value::String("eth0".into()));
        state.fields.insert("mtu".into(), Value::U64(1500));
        state.fields.insert("enabled".into(), Value::Bool(false));
        Self {
            namespace,
            state: Mutex::new(Observation {
                devices: vec![DeviceObservation {
                    identity: InterfaceId {
                        namespace,
                        index: 4,
                        generation: 2,
                        name: "eth0".into(),
                        device_type: "ethernet".into(),
                        mac: None,
                    },
                    state,
                    addresses: Vec::new(),
                    addresses_complete: true,
                    observed_at: Instant::now(),
                }],
                diagnostics: Vec::new(),
            }),
            calls: Mutex::new(Vec::new()),
            query_failure: None,
            request_failure: None,
            fail_first_operation: false,
            pending_apply: false,
        }
    }

    fn take_calls(&self) -> Vec<Call> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }

    fn operation_error(&self, context: &OperationContext) -> Option<BackendError> {
        (self.fail_first_operation && context.index == 0).then(|| BackendError {
            kind: BackendErrorKind::PermissionDenied,
            message: "write denied".into(),
            errno: Some(1),
            extack: Some("test extack".into()),
            context: Some(Box::new(context.clone())),
        })
    }
}

impl NetworkBackend for Stub {
    fn namespace(&self) -> NamespaceId {
        self.namespace
    }

    fn supported_entities(&self) -> &'static [&'static str] {
        &["ethernet"]
    }

    fn query<'a>(
        &'a self,
        selector: &'a Match,
    ) -> BackendFuture<'a, Result<Observation, BackendError>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Query(selector.clone()));
            if let Some(error) = &self.query_failure {
                return Err(error.clone());
            }
            let mut result = self.state.lock().unwrap().clone();
            if let Some(name) = &selector.name {
                if !result
                    .devices
                    .iter()
                    .any(|device| &device.identity.name == name)
                {
                    return Err(BackendError::new(
                        BackendErrorKind::NotFound,
                        "no such interface",
                    ));
                }
            }
            result
                .devices
                .retain(|device| selector.matches(&device.state.match_spec));
            Ok(result)
        })
    }

    fn apply<'a>(&'a self, diff: &'a StateDiff) -> BackendFuture<'a, ApplyReport> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(Call::Apply(diff.operations.clone()));
            if self.pending_apply {
                let _drop = ApplyDrop(&self.calls);
                pending::<()>().await;
            }
            let mut report = ApplyReport {
                diagnostics: diff.diagnostics.clone(),
                request_error: self.request_failure.clone(),
                ..ApplyReport::default()
            };
            let mut observation = self.state.lock().unwrap();
            for (index, operation) in diff.operations.iter().enumerate() {
                let context = OperationContext::new(index, operation);
                if let Some(error) = self.operation_error(&context) {
                    report.failed.push(FailedOperation { context, error });
                    continue;
                }
                let device = observation
                    .devices
                    .iter_mut()
                    .find(|device| device.identity == operation.target)
                    .unwrap();
                let (field, value) = match operation.kind {
                    OperationKind::SetMtu(mtu) => ("mtu", Value::U64(u64::from(mtu))),
                    OperationKind::SetEnabled(enabled) => ("enabled", Value::Bool(enabled)),
                    ref other => panic!("unexpected test operation {other:?}"),
                };
                device.state.fields.insert(field.into(), value);
                report.succeeded.push(context);
            }
            report
        })
    }

    fn dry_run<'a>(&'a self, diff: &'a StateDiff) -> BackendFuture<'a, DryRunReport> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(Call::DryRun(diff.operations.clone()));
            let mut report = DryRunReport {
                changes: diff.changes.clone(),
                diagnostics: diff.diagnostics.clone(),
                request_error: self.request_failure.clone(),
                ..DryRunReport::default()
            };
            for (index, operation) in diff.operations.iter().enumerate() {
                let context = OperationContext::new(index, operation);
                let status = if let Some(error) = self.operation_error(&context) {
                    report.failed.push(FailedOperation {
                        context: context.clone(),
                        error,
                    });
                    PlannedStatus::Fail
                } else {
                    PlannedStatus::Write
                };
                report.operations.push(PlannedOperation { context, status });
            }
            report
        })
    }

    fn apply_partial<'a>(
        &'a self,
        target: &'a InterfaceId,
        diff: &'a StateDiff,
    ) -> BackendFuture<'a, ApplyReport> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(Call::PartialApply(target.clone()));
            self.apply(diff).await
        })
    }

    fn dry_run_partial<'a>(
        &'a self,
        target: &'a InterfaceId,
        diff: &'a StateDiff,
    ) -> BackendFuture<'a, DryRunReport> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(Call::PartialDryRun(target.clone()));
            self.dry_run(diff).await
        })
    }
}

fn ready<F: Future>(future: F) -> F::Output {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(output) => output,
        Poll::Pending => panic!("immediate stub unexpectedly pending"),
    }
}

#[test]
fn a_partial_request_cannot_reuse_a_selected_policy_name() {
    let stored = Policies::new();
    stored.write("office.yaml", "match: {name: eth0}\nmtu: 1500");
    let options = stored.options();
    let request =
        PartialRequest::from_yaml("office", "match: {name: eth0}\nmtu: 1400", &options.policy)
            .unwrap();
    let backend = Stub::new();
    let engine = Engine::new(&backend);
    assert!(matches!(
        ready(engine.preview_partial(&request, &options)),
        Err(EngineError::PartialNameCollision { name, .. }) if name == "office"
    ));
    assert!(matches!(
        ready(engine.apply_partial(&request, &options)),
        Err(EngineError::PartialNameCollision { name, .. }) if name == "office"
    ));
    assert!(backend.take_calls().is_empty());
}

#[test]
fn partial_mtu_uses_the_same_plan_for_preview_and_apply_with_a_capable_backend() {
    let stored = Policies::new();
    stored.write("office.yaml", "match: {name: eth0}\nmtu: 1500");
    let options = stored.options();
    let request =
        PartialRequest::from_yaml("change", "match: {name: eth0}\nmtu: 1400", &options.policy)
            .unwrap()
            .with_priority(101);
    let backend = Stub::new();
    let engine = Engine::new(&backend);
    let preview = ready(engine.preview_partial(&request, &options)).unwrap();
    assert_eq!(
        preview.plan.diff().operations[0].kind,
        OperationKind::SetMtu(1400)
    );
    let target = preview.plan.partial_target().unwrap();
    assert_eq!(
        backend.take_calls(),
        [
            Call::Query(Match::default()),
            Call::PartialDryRun(target.clone()),
            Call::DryRun(preview.plan.diff().operations.clone()),
        ],
    );
    let ApplyOutcome::Applied(applied) = ready(engine.apply_partial(&request, &options)).unwrap()
    else {
        panic!("expected a write");
    };
    assert_eq!(applied.plan, preview.plan);
    assert_eq!(
        backend.take_calls(),
        [
            Call::Query(Match::default()),
            Call::PartialApply(target.clone()),
            Call::Apply(applied.plan.diff().operations.clone()),
        ],
    );
    let ApplyOutcome::Applied(repeated) = ready(engine.apply_partial(&request, &options)).unwrap()
    else {
        panic!("expected apply outcome");
    };
    assert!(repeated.plan.diff().operations.is_empty());
    let ApplyOutcome::Applied(restored) = ready(engine.apply(&options)).unwrap() else {
        panic!("expected stored intent to apply");
    };
    assert_eq!(
        restored.plan.diff().operations[0].kind,
        OperationKind::SetMtu(1500)
    );
}

#[test]
fn edited_query_cannot_change_administrative_state_in_a_partial_request() {
    let options = Policies::new();
    let options = options.options();
    let request = PartialRequest::from_yaml(
        "change",
        "name: eth0\nenabled: true\nmtu: 1400",
        &options.policy,
    )
    .unwrap();
    let backend = Stub::new();
    assert!(matches!(
        ready(Engine::new(&backend).apply_partial(&request, &options)),
        Err(EngineError::PartialAdminState { target, .. }) if target == "eth0"
    ));
    assert_eq!(backend.take_calls(), [Call::Query(Match::default())]);
}

fn selector(name: &str) -> Match {
    Match {
        name: Some(name.into()),
        ..Match::default()
    }
}

#[test]
fn preview_aliases_validate_the_apply_sequence_without_writing() {
    let policies = Policies::new();
    policies.write(
        "link.yaml",
        "match: { name: eth0 }\nmtu: 9000\nenabled: true\n",
    );
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let mut options = policies.options();

    let preview = ready(engine.preview(&options)).unwrap();
    let operations = &preview.plan.diff().operations;
    assert_eq!(operations.len(), 2);
    assert!(preview.is_success());
    for alias in [ready(engine.diff(&options)), ready(engine.plan(&options))] {
        let alias = alias.unwrap();
        assert_eq!(preview.render_json(), alias.render_json());
        assert_eq!(preview.render_text(), alias.render_text());
    }
    options.dry_run = true;
    let ApplyOutcome::DryRun(requested) = ready(engine.apply(&options)).unwrap() else {
        panic!("dry-run apply returned an executed report");
    };
    assert_eq!(preview.render_json(), requested.render_json());
    assert_eq!(
        stub.state.lock().unwrap().devices[0].state.fields["mtu"],
        Value::U64(1500)
    );
    assert_eq!(
        stub.take_calls(),
        (0..4)
            .flat_map(|_| [
                Call::Query(Match::default()),
                Call::DryRun(operations.clone())
            ])
            .collect::<Vec<_>>()
    );

    options.dry_run = false;
    let ApplyOutcome::Applied(applied) = ready(engine.apply(&options)).unwrap() else {
        panic!("apply returned a preview report");
    };
    assert_eq!(applied.plan.diff().operations, *operations);
    assert_eq!(applied.execution.succeeded.len(), 2);
    assert_eq!(
        stub.take_calls(),
        [
            Call::Query(Match::default()),
            Call::Apply(operations.clone())
        ]
    );

    let ApplyOutcome::Applied(repeated) = ready(engine.apply(&options)).unwrap() else {
        panic!("reapply returned a preview report");
    };
    assert!(repeated.is_success());
    assert!(repeated.plan.diff().operations.is_empty());
    assert!(repeated.execution.succeeded.is_empty());
    assert_eq!(
        stub.take_calls(),
        [Call::Query(Match::default()), Call::Apply(Vec::new())]
    );
}

#[test]
fn empty_policy_tiers_succeed_and_new_policies_are_loaded_on_the_next_call() {
    let policies = Policies::new();
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let mut options = policies.options();
    options.policy_roots.insert(0, policies.0.join("absent"));

    let preview = ready(engine.preview(&options)).unwrap();
    assert!(preview.is_success());
    assert!(preview.plan.diff().operations.is_empty());
    let ApplyOutcome::Applied(applied) = ready(engine.apply(&options)).unwrap() else {
        panic!("apply returned a preview report");
    };
    assert!(applied.plan.diff().operations.is_empty());
    assert!(applied.execution.succeeded.is_empty());
    assert_eq!(
        stub.take_calls(),
        [
            Call::Query(Match::default()),
            Call::DryRun(Vec::new()),
            Call::Query(Match::default()),
            Call::Apply(Vec::new()),
        ]
    );

    policies.write("link.yaml", "match: { name: eth0 }\nmtu: 9000\n");
    let updated = ready(engine.preview(&options)).unwrap();
    let fresh = ready(Engine::new(&stub).preview(&options)).unwrap();
    assert_eq!(updated.plan, fresh.plan);
    assert_eq!(
        updated.plan.diff().operations[0].kind,
        OperationKind::SetMtu(9000)
    );
}

#[test]
fn resolve_applies_the_winner_and_reject_reports_conflicts_without_applying() {
    let policies = Policies::new();
    policies.write(
        "a.yaml",
        "kind: policy\nname: preferred\nmatch: { name: eth0 }\npriority: 200\nmtu: 9000\nenabled: true\n",
    );
    policies.write(
        "b.yaml",
        "kind: policy\nname: fallback\nmatch: { name: eth0 }\nmtu: 1400\nenabled: false\n",
    );
    policies.write("absent.yaml", "match: { name: absent }\nmtu: 1400\n");
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let mut options = policies.options();
    options.merge.conflict_policy = ConflictPolicy::Reject;

    let Err(EngineError::Reconciliation {
        source: ReconcileError::ValueConflicts(conflicts),
        ..
    }) = ready(engine.apply(&options))
    else {
        panic!("reject mode did not return structured conflicts");
    };
    assert_eq!(conflicts.len(), 2);
    assert!(
        conflicts
            .iter()
            .all(|conflict| conflict.winner.source == "preferred")
    );
    assert_eq!(stub.take_calls(), [Call::Query(Match::default())]);

    options.merge.conflict_policy = ConflictPolicy::Resolve;
    let ApplyOutcome::Applied(applied) = ready(engine.apply(&options)).unwrap() else {
        panic!("apply returned a preview report");
    };
    let fields = &stub.state.lock().unwrap().devices[0].state.fields;
    assert_eq!(fields["mtu"], Value::U64(9000));
    assert_eq!(fields["enabled"], Value::Bool(true));
    assert!(matches!(applied.plan.diagnostics.as_slice(), [
        Diagnostic::ValueConflict(first), Diagnostic::ValueConflict(second), Diagnostic::UnmatchedPolicy(unmatched)
    ] if first == &conflicts[0] && second == &conflicts[1] && unmatched.policy == "absent"));
}

#[test]
fn reversing_tiers_does_not_change_distinct_policy_keys_or_conflict_winners() {
    let first = Policies::new();
    let second = Policies::new();
    first.write("b.yaml", "match: { name: eth0 }\nmtu: 9000\n");
    second.write("a.yaml", "match: { name: eth0 }\nmtu: 1400\n");
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let mut options = first.options();
    options.policy_roots.push(second.0.clone());

    let original = ready(engine.preview(&options)).unwrap();
    options.policy_roots.reverse();
    let reversed = ready(engine.preview(&options)).unwrap();
    assert_eq!(original.plan, reversed.plan);
    assert!(
        matches!(original.plan.diagnostics.as_slice(), [Diagnostic::ValueConflict(conflict)]
        if conflict.winner.source == "a" && conflict.winner.value == Value::U64(1400))
    );
    assert_eq!(original.render_text(), reversed.render_text());
    assert_eq!(original.render_json(), reversed.render_json());
}

#[test]
fn load_production_and_dynamic_policy_errors_precede_backend_query() {
    let policies = Policies::new();
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let options = policies.options();

    policies.write(
        "network.yaml",
        "match: { name: eth0 }\nunknown-field: true\n",
    );
    for error in [
        ready(engine.apply(&options)).unwrap_err(),
        ready(engine.preview(&options)).unwrap_err(),
    ] {
        let EngineError::PolicyLoad(error) = error else {
            panic!("expected policy load error");
        };
        assert_eq!(error.tier, policies.0);
        assert_eq!(error.path, policies.0.join("network.yaml"));
        assert!(matches!(error.source, PolicyError::Validation(_)));
    }

    let carrier_warning = Warning {
        key: "carrier".into(),
        known_read_only: true,
    };
    policies.write("network.yaml", "name: eth0\ncarrier: true\n");
    let error = ready(engine.apply(&options)).unwrap_err();
    assert!(
        matches!(&error, EngineError::PolicyProduction { policy, source: PolicyError::EmptyPolicy, .. } if policy == "network")
    );
    assert_eq!(error.warnings(), std::slice::from_ref(&carrier_warning));
    assert!(error.observation().is_none());

    policies.write(
        "network.yaml",
        "match: { name: eth0 }\nmtu: 9000\nipv4: { dhcp4: {} }\n",
    );
    policies.write("other.yaml", "name: eth0\ncarrier: true\nmtu: 1400\n");
    let partial = PartialRequest::from_yaml(
        "change",
        "match: {name: eth0}\nmtu: 1600\n",
        &options.policy,
    )
    .unwrap();
    for error in [
        ready(engine.apply(&options)).unwrap_err(),
        ready(engine.preview(&options)).unwrap_err(),
        ready(engine.apply_partial(&partial, &options)).unwrap_err(),
        ready(engine.preview_partial(&partial, &options)).unwrap_err(),
    ] {
        assert!(matches!(&error, EngineError::DynamicProvider {
            policy, provider: DynamicProvider::Declaration { kind, location }, ..
        } if policy == "network" && kind == "dhcp4" && location == "ipv4.dhcp4"));
        assert_eq!(error.warnings(), std::slice::from_ref(&carrier_warning));
        assert!(error.observation().is_none());
    }
    assert!(stub.take_calls().is_empty());
}

#[test]
fn tier_selection_discards_shadowed_static_fields_and_dynamic_declarations() {
    let high = Policies::new();
    let low = Policies::new();
    high.write("network.yaml", "match: { name: eth0 }\nmtu: 9000\n");
    low.write(
        "network.yaml",
        "match: { name: eth0 }\nenabled: true\nipv4: { dhcp4: {} }\n",
    );
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let mut options = high.options();
    options.policy_roots.push(low.0.clone());

    let ApplyOutcome::Applied(applied) = ready(engine.apply(&options)).unwrap() else {
        panic!("apply returned a preview report");
    };
    assert!(applied.plan.diagnostics.is_empty());
    assert!(matches!(applied.execution.succeeded.as_slice(), [operation]
        if operation.kind == OperationKind::SetMtu(9000)));
    let fields = &stub.state.lock().unwrap().devices[0].state.fields;
    assert_eq!(fields["mtu"], Value::U64(9000));
    assert_eq!(fields["enabled"], Value::Bool(false));
}

#[test]
fn valid_higher_precedence_definition_does_not_mask_lower_tier_errors() {
    let high = Policies::new();
    let low = Policies::new();
    let valid = "kind: policy\nname: network\nmatch: { name: eth0 }\nmtu: 9000\n";
    high.write("network.yaml", valid);
    low.write(
        "network.yaml",
        "kind: policy\nname: network\nmatch: { name: eth0 }\nunknown-field: true\n",
    );
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let mut options = high.options();
    options.policy_roots.push(low.0.clone());

    let load_errors = || {
        [
            ready(engine.apply(&options)).unwrap_err(),
            ready(engine.preview(&options)).unwrap_err(),
        ]
        .map(|error| match error {
            EngineError::PolicyLoad(error) => error,
            other => panic!("expected policy load failure, got {other:?}"),
        })
    };
    for error in load_errors() {
        assert_eq!(error.tier, low.0);
        assert_eq!(error.path, low.0.join("network.yaml"));
        assert!(matches!(error.source, PolicyError::Validation(_)));
    }

    low.write("network.yaml", valid);
    low.write("second.yaml", valid);
    for error in load_errors() {
        assert_eq!(error.tier, low.0);
        assert_eq!(error.path, low.0.join("second.yaml"));
        assert_eq!(error.source, PolicyError::DuplicateName("network".into()));
    }
    assert!(stub.take_calls().is_empty());
}

#[test]
fn query_form_policy_uses_caller_match_strategy_and_preserves_warnings() {
    let policies = Policies::new();
    policies.write(
        "network.yaml",
        "name: old-name\ntype: ethernet\nmac: 02:00:00:00:00:01\ncarrier: true\nmtu: 9000\n",
    );
    let mut stub = Stub::new();
    let device = &mut stub.state.get_mut().unwrap().devices[0];
    device.identity.mac = Some("02:00:00:00:00:01".into());
    device.state.match_spec.mac = device.identity.mac.clone();
    let engine = Engine::new(&stub);
    let mut options = policies.options();
    options.policy.match_by = MatchBy::Mac;

    let preview = ready(engine.preview(&options)).unwrap();
    let ApplyOutcome::Applied(applied) = ready(engine.apply(&options)).unwrap() else {
        panic!("apply returned a preview report");
    };
    assert_eq!(preview.plan, applied.plan);
    assert!(matches!(applied.execution.succeeded.as_slice(), [operation]
        if operation.target.name == "eth0" && operation.kind == OperationKind::SetMtu(9000)));
    assert_eq!(preview.warnings, applied.warnings);
    assert_eq!(
        applied.warnings,
        ["name", "carrier"].map(|key| Warning {
            key: key.into(),
            known_read_only: true
        }),
    );
}

#[test]
fn query_returns_yaml_and_observation_from_one_backend_call() {
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let named = selector("eth0");
    let result = ready(engine.query(&named)).unwrap();
    assert_eq!(result.observation.devices.len(), 1);
    assert_eq!(
        result.yaml,
        to_yaml_query(std::slice::from_ref(&result.observation.devices[0].state)).unwrap()
    );
    assert_eq!(stub.take_calls(), [Call::Query(named)]);

    let missing = selector("absent");
    assert!(
        matches!(ready(engine.query(&missing)), Err(EngineError::BackendQuery { selector, source, .. }) if *selector == missing && source.kind == BackendErrorKind::NotFound)
    );
    let broad = Match {
        driver: Some("absent".into()),
        ..Match::default()
    };
    let result = ready(engine.query(&broad)).unwrap();
    assert!(result.observation.devices.is_empty());
    assert_eq!(result.yaml, to_yaml_query(&[]).unwrap());
    assert_eq!(
        stub.take_calls(),
        [Call::Query(missing), Call::Query(broad)]
    );
}

#[test]
fn incomplete_observation_is_kept_separate_from_yaml_and_execution() {
    let policies = Policies::new();
    policies.write("network.yaml", "match: { name: eth0 }\nmtu: 9000\n");
    let mut stub = Stub::new();
    let observation = stub.state.get_mut().unwrap();
    let device = &mut observation.devices[0];
    device.addresses_complete = false;
    let diagnostic = netfyr_state::plan::Diagnostic {
        target: Some(device.identity.clone()),
        field: Some("ipv4.addresses".into()),
        message: "address inventory incomplete".into(),
    };
    observation.diagnostics.push(diagnostic.clone());
    let engine = Engine::new(&stub);
    let options = policies.options();

    let query = ready(engine.query(&selector("eth0"))).unwrap();
    assert!(!query.yaml.contains("ipv4"));
    assert!(!query.yaml.contains(&diagnostic.message));

    let preview = ready(engine.preview(&options)).unwrap();
    let ApplyOutcome::Applied(applied) = ready(engine.apply(&options)).unwrap() else {
        panic!("apply returned a preview report");
    };
    for observation in [
        &query.observation,
        &preview.observation,
        &applied.observation,
    ] {
        assert!(!observation.devices[0].addresses_complete);
        assert_eq!(
            observation.diagnostics.as_slice(),
            std::slice::from_ref(&diagnostic),
        );
    }
    assert!(preview.execution.diagnostics.is_empty());
    assert!(applied.execution.diagnostics.is_empty());
    assert!(preview.render_text().contains(&diagnostic.message));
    assert!(applied.render_text().contains(&diagnostic.message));
}

#[test]
fn unsafe_address_plan_preserves_observation_diagnostics_and_warnings() {
    let policies = Policies::new();
    policies.write(
        "network.yaml",
        "name: eth0\ncarrier: true\nipv4: { addresses: [{ ip: 192.0.2.12/24 }] }\n",
    );
    let mut stub = Stub::new();
    let observation = stub.state.get_mut().unwrap();
    let device = &mut observation.devices[0];
    device.addresses_complete = false;
    observation
        .diagnostics
        .push(netfyr_state::plan::Diagnostic {
            target: Some(device.identity.clone()),
            field: Some("ipv4.addresses".into()),
            message: "address peers differ".into(),
        });
    let engine = Engine::new(&stub);
    let options = policies.options();

    for error in [
        ready(engine.apply(&options)).unwrap_err(),
        ready(engine.preview(&options)).unwrap_err(),
    ] {
        assert!(matches!(
            &error,
            EngineError::Reconciliation {
                source: ReconcileError::IncompleteAddressInventory { .. },
                ..
            }
        ));
        assert!(matches!(
            error
                .source()
                .and_then(|source| source.downcast_ref::<ReconcileError>()),
            Some(ReconcileError::IncompleteAddressInventory { .. })
        ));
        let observation = error.observation().unwrap();
        assert!(!observation.devices[0].addresses_complete);
        assert_eq!(observation.diagnostics[0].message, "address peers differ");
        assert_eq!(
            error.warnings(),
            [Warning {
                key: "carrier".into(),
                known_read_only: true
            }]
        );
    }
    assert_eq!(
        stub.take_calls(),
        [Call::Query(Match::default()), Call::Query(Match::default())]
    );
}

#[test]
fn invalid_provider_only_domain_fails_before_backend_query() {
    let policies = Policies::new();
    policies.write(
        "network.yaml",
        "match: { name: eth0 }\nmtu: 9000\nipv6: {}\n",
    );
    let stub = Stub::new();
    let engine = Engine::new(&stub);
    let options = policies.options();
    for error in [
        ready(engine.apply(&options)).unwrap_err(),
        ready(engine.preview(&options)).unwrap_err(),
    ] {
        assert!(matches!(&error, EngineError::PolicyLoad(error)
            if error.tier == policies.0 && error.path == policies.0.join("network.yaml")
                && matches!(error.source, PolicyError::Validation(_))));
        assert!(error.observation().is_none());
    }
    assert!(stub.take_calls().is_empty());
}

#[test]
fn query_failure_and_namespace_mismatch_prevent_execution() {
    let policies = Policies::new();
    policies.write("network.yaml", "name: eth0\ncarrier: true\nmtu: 9000\n");
    let mut options = policies.options();
    let source = BackendError::new(BackendErrorKind::QueryFailed, "inventory unavailable");
    let mut stub = Stub {
        query_failure: Some(source.clone()),
        ..Stub::new()
    };
    let engine = Engine::new(&stub);
    for error in [
        ready(engine.apply(&options)).unwrap_err(),
        ready(engine.preview(&options)).unwrap_err(),
    ] {
        assert!(
            matches!(&error, EngineError::BackendQuery { selector, source: error, .. } if selector.is_empty() && error == &source)
        );
        assert_eq!(
            error.warnings(),
            [Warning {
                key: "carrier".into(),
                known_read_only: true
            }]
        );
        assert!(error.observation().is_none());
    }
    assert_eq!(
        stub.take_calls(),
        [Call::Query(Match::default()), Call::Query(Match::default())]
    );

    let current = stub.namespace;
    stub.namespace.inode ^= 1;
    let engine = Engine::new(&stub);
    let normal_apply = ready(engine.apply(&options)).unwrap_err();
    options.dry_run = true;
    for error in [
        ready(engine.query(&Match::default())).unwrap_err(),
        normal_apply,
        ready(engine.apply(&options)).unwrap_err(),
        ready(engine.preview(&options)).unwrap_err(),
    ] {
        assert!(
            matches!(error, EngineError::NamespaceMismatch { current: actual, backend, .. }
            if actual == current && backend == stub.namespace)
        );
    }
    assert!(stub.take_calls().is_empty());
}

#[test]
fn backend_validation_and_partial_completion_keep_typed_operation_errors() {
    let policies = Policies::new();
    policies.write(
        "link.yaml",
        "match: { name: eth0 }\nmtu: 9000\nenabled: true\n",
    );
    let stub = Stub {
        fail_first_operation: true,
        ..Stub::new()
    };
    let engine = Engine::new(&stub);
    let mut options = policies.options();

    let Err(EngineError::BackendDryRun(preview)) = ready(engine.preview(&options)) else {
        panic!("preview did not return a structured dry-run failure");
    };
    assert!(!preview.is_success());
    assert!(matches!(
        preview.execution.operations[0].status,
        PlannedStatus::Fail
    ));
    assert!(matches!(
        preview.execution.operations[1].status,
        PlannedStatus::Write
    ));

    options.dry_run = true;
    let Err(EngineError::BackendDryRun(dry_run)) = ready(engine.apply(&options)) else {
        panic!("dry-run apply did not return a structured dry-run failure");
    };
    assert_eq!(dry_run.render_json(), preview.render_json());

    options.dry_run = false;
    let Err(EngineError::BackendApply(applied)) = ready(engine.apply(&options)) else {
        panic!("apply did not return a structured execution failure");
    };
    assert!(!applied.is_success());
    assert_eq!(applied.execution.failed, preview.execution.failed);
    assert_eq!(
        applied.execution.succeeded,
        [preview.execution.operations[1].context.clone()]
    );
    let error = &applied.execution.failed[0].error;
    assert_eq!(error.kind, BackendErrorKind::PermissionDenied);
    assert_eq!(error.errno, Some(1));
    assert_eq!(error.extack.as_deref(), Some("test extack"));
    let json = applied.render_json();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["success"], false);
    assert_eq!(json["outcomes"][0]["error"]["errno"], 1);
    assert_eq!(json["outcomes"][0]["error"]["extack"], "test extack");
    assert!(applied.render_text().contains("test extack"));
}

#[test]
fn empty_plans_preserve_backend_request_failure_as_the_error_source() {
    let source = BackendError::new(BackendErrorKind::Internal, "worker stopped");
    let stub = Stub {
        request_failure: Some(source.clone()),
        ..Stub::new()
    };
    let engine = Engine::new(&stub);
    let options = OperationOptions {
        policy_roots: Vec::new(),
        ..OperationOptions::default()
    };

    let apply_error = ready(engine.apply(&options)).unwrap_err();
    let preview_error = ready(engine.preview(&options)).unwrap_err();
    assert!(
        matches!(&apply_error, EngineError::BackendApply(report) if report.execution.failed.is_empty())
    );
    assert!(
        matches!(&preview_error, EngineError::BackendDryRun(report) if report.execution.failed.is_empty())
    );
    for error in [apply_error, preview_error] {
        assert_eq!(
            error
                .source()
                .and_then(|error| error.downcast_ref::<BackendError>()),
            Some(&source)
        );
    }
}

#[test]
fn dropping_apply_drops_the_in_flight_backend_future() {
    let policies = Policies::new();
    policies.write("link.yaml", "match: { name: eth0 }\nmtu: 9000\n");
    let stub = Stub {
        pending_apply: true,
        ..Stub::new()
    };
    let engine = Engine::new(&stub);
    let options = policies.options();
    let mut apply = Box::pin(engine.apply(&options));

    assert!(
        apply
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
            .is_pending()
    );
    assert!(
        matches!(stub.take_calls().as_slice(), [Call::Query(selector), Call::Apply(operations)] if selector.is_empty() && operations.len() == 1)
    );
    drop(apply);
    assert_eq!(stub.take_calls(), [Call::ApplyDropped]);
    assert_eq!(
        stub.state.lock().unwrap().devices[0].state.fields["mtu"],
        Value::U64(1500)
    );
}
