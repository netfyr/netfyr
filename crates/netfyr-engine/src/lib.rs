//! Runtime-independent, one-shot network operations for static policies.
//!
//! Inject a backend bound to the current network namespace. The engine has no
//! daemon, output streams, or checkpoint handling. Policy loading reads the
//! filesystem synchronously before awaiting the backend.

mod error;
mod report;

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use netfyr_policy::{DEFAULT_POLICY_PATHS, load_policy_tiers_with_context};
use netfyr_reconcile::{Contribution, ReconcilePlan, reconcile};
use netfyr_state::plan::{NamespaceId, Observation};
use netfyr_state::{SchemaRegistry, Source, State, Warning, to_yaml_query};
use serde_json::Value as JsonValue;

pub use error::{DynamicProvider, EngineError};
pub use netfyr_backend::{NetlinkBackend, NetworkBackend};
pub use netfyr_reconcile::{ConflictPolicy, MergeOptions};
pub use netfyr_state::{ApplyOptions as PolicyOptions, Match, MatchBy};
pub use report::{Applied, Preview};

/// Inputs to apply and preview.
#[derive(Clone, Debug)]
pub struct OperationOptions {
    /// Highest-precedence root first. An empty list loads no policies.
    pub policy_roots: Vec<PathBuf>,
    pub policy: PolicyOptions,
    pub merge: MergeOptions,
    /// Route apply through backend validation without writes. Preview always
    /// validates without writes, regardless of this setting.
    pub dry_run: bool,
}

impl Default for OperationOptions {
    fn default() -> Self {
        Self {
            policy_roots: DEFAULT_POLICY_PATHS.iter().map(PathBuf::from).collect(),
            policy: PolicyOptions::default(),
            merge: MergeOptions::default(),
            dry_run: false,
        }
    }
}

/// The executed or dry-run result, according to the apply options.
#[derive(Debug)]
pub enum ApplyOutcome {
    Applied(Applied),
    DryRun(Preview),
}

impl ApplyOutcome {
    pub fn is_success(&self) -> bool {
        match self {
            Self::Applied(report) => report.is_success(),
            Self::DryRun(report) => report.is_success(),
        }
    }

    pub fn render_json(&self) -> JsonValue {
        match self {
            Self::Applied(report) => report.render_json(),
            Self::DryRun(report) => report.render_json(),
        }
    }

    pub fn render_text(&self) -> String {
        match self {
            Self::Applied(report) => report.render_text(),
            Self::DryRun(report) => report.render_text(),
        }
    }
}

/// One backend observation, with the SPEC-001 query YAML derived from it.
#[derive(Debug)]
pub struct QueryResult {
    pub observation: Observation,
    pub yaml: String,
}

/// A reusable handle with no policy or observation cache.
pub struct Engine<'a> {
    backend: &'a dyn NetworkBackend,
}

impl<'a> Engine<'a> {
    /// Use the supplied backend without starting or owning any workers.
    pub fn new(backend: &'a dyn NetworkBackend) -> Self {
        Self { backend }
    }

    /// Load policy, observe and reconcile, then execute or validate the plan.
    /// Backend failures return an error carrying the complete available report.
    ///
    /// Dropping the future cancels at the backend boundary. A write already
    /// submitted to the kernel can still take effect. No rollback is armed.
    pub async fn apply(&self, options: &OperationOptions) -> Result<ApplyOutcome, EngineError> {
        let prepared = self.prepare(options).await?;
        if options.dry_run {
            return self.validate(prepared).await.map(ApplyOutcome::DryRun);
        }
        let execution = self.backend.apply(prepared.plan.diff()).await;
        let report = Applied {
            plan: prepared.plan,
            execution,
            warnings: prepared.warnings,
            observation: prepared.observation,
        };
        if report.is_success() {
            Ok(ApplyOutcome::Applied(report))
        } else {
            Err(EngineError::BackendApply(Box::new(report)))
        }
    }

    /// Return the observation and a YAML rendering of the same devices.
    pub async fn query(&self, selector: &Match) -> Result<QueryResult, EngineError> {
        let observation = self.observe(selector).await?;
        let states: Vec<_> = observation
            .devices
            .iter()
            .map(|device| device.state.clone())
            .collect();
        let yaml = to_yaml_query(&states).map_err(EngineError::QueryRendering)?;
        Ok(QueryResult { observation, yaml })
    }

    /// Plan exactly as apply would, then validate without writes.
    pub async fn preview(&self, options: &OperationOptions) -> Result<Preview, EngineError> {
        let prepared = self.prepare(options).await?;
        self.validate(prepared).await
    }

    /// Alias for preview.
    pub async fn diff(&self, options: &OperationOptions) -> Result<Preview, EngineError> {
        self.preview(options).await
    }

    /// Alias for preview.
    pub async fn plan(&self, options: &OperationOptions) -> Result<Preview, EngineError> {
        self.preview(options).await
    }

    async fn observe(&self, selector: &Match) -> Result<Observation, EngineError> {
        let metadata =
            fs::metadata("/proc/thread-self/ns/net").map_err(EngineError::CurrentNamespace)?;
        let current = NamespaceId {
            device: metadata.dev(),
            inode: metadata.ino(),
        };
        let backend = self.backend.namespace();
        if current != backend {
            return Err(EngineError::NamespaceMismatch { current, backend });
        }
        self.backend
            .query(selector)
            .await
            .map_err(|source| EngineError::BackendQuery {
                selector: Box::new(selector.clone()),
                source,
            })
    }

    async fn prepare(&self, options: &OperationOptions) -> Result<Prepared, EngineError> {
        let loaded = load_policy_tiers_with_context(&options.policy_roots, &options.policy)
            .map_err(EngineError::PolicyLoad)?;
        let mut states = Vec::new();
        let mut providers = Vec::new();
        for policy in loaded.policies {
            let produced = policy
                .produce()
                .map_err(|source| EngineError::PolicyProduction {
                    policy: policy.name,
                    source,
                })?;
            states.extend(produced.state);
            providers.extend(produced.providers);
        }
        let contributions = states
            .into_iter()
            .map(contribution)
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(provider) = providers.into_iter().next() {
            return Err(EngineError::DynamicProvider {
                policy: provider.policy,
                provider: DynamicProvider::Declaration {
                    kind: provider.kind,
                    location: provider.location,
                },
            });
        }
        let observation = self.observe(&Match::default()).await?;
        let plan = reconcile(
            &contributions,
            &observation,
            &SchemaRegistry::new(),
            &options.merge,
        )
        .map_err(EngineError::Reconciliation)?;
        Ok(Prepared {
            plan,
            warnings: loaded.warnings,
            observation,
        })
    }

    async fn validate(&self, prepared: Prepared) -> Result<Preview, EngineError> {
        let execution = self.backend.dry_run(prepared.plan.diff()).await;
        let preview = Preview {
            plan: prepared.plan,
            execution,
            warnings: prepared.warnings,
            observation: prepared.observation,
        };
        if preview.is_success() {
            Ok(preview)
        } else {
            Err(EngineError::BackendDryRun(Box::new(preview)))
        }
    }
}

struct Prepared {
    plan: ReconcilePlan,
    warnings: Vec<Warning>,
    observation: Observation,
}

fn contribution(state: State) -> Result<Contribution, EngineError> {
    let policy = match &state.source {
        Source::Static { policy } => policy.clone(),
        Source::Kernel => return Err(EngineError::UnexpectedContributionSource),
        Source::Vpn { policy } => return Err(dynamic_source(policy, DynamicProvider::Vpn)),
        Source::Dhcp { policy } => return Err(dynamic_source(policy, DynamicProvider::Dhcp)),
        Source::Ra { policy } => return Err(dynamic_source(policy, DynamicProvider::Ra)),
    };
    Ok(Contribution::new(
        policy.clone(),
        policy,
        state.source,
        state.device_type,
        state.match_spec,
        state.fields,
        state.priority,
    ))
}

fn dynamic_source(policy: &str, provider: DynamicProvider) -> EngineError {
    EngineError::DynamicProvider {
        policy: policy.into(),
        provider,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use netfyr_state::Value;

    #[test]
    fn conversion_keeps_static_origin_and_content_under_reordering() {
        let mut static_state = State::new(Source::Static {
            policy: "alpha".into(),
        });
        static_state.device_type = "ethernet".into();
        static_state.match_spec.name = Some("eth0".into());
        static_state.fields.insert("mtu".into(), Value::U64(1400));
        static_state
            .fields
            .insert("enabled".into(), Value::Bool(true));
        static_state.priority = 0;
        let another = State::new(Source::Static {
            policy: "beta".into(),
        });

        let convert = |states: [State; 2]| states.map(|state| contribution(state).unwrap());
        let [alpha, beta] = convert([static_state.clone(), another.clone()]);
        assert_eq!(
            convert([another, static_state.clone()]),
            [beta, alpha.clone()]
        );
        assert_eq!(alpha.key, "alpha");
        assert_eq!(alpha.policy, "alpha");
        assert_eq!(alpha.source, static_state.source);
        assert_eq!(alpha.device_type, static_state.device_type);
        assert_eq!(alpha.match_spec, static_state.match_spec);
        assert!(alpha.fields.iter().eq(static_state.fields.iter()));
        assert_eq!(alpha.priority, static_state.priority);
    }

    #[test]
    fn conversion_rejects_provider_output_as_well_as_declarations() {
        let state = State::new(Source::Dhcp {
            policy: "uplink".into(),
        });
        assert!(matches!(
            contribution(state),
            Err(EngineError::DynamicProvider { policy, provider: DynamicProvider::Dhcp })
                if policy == "uplink"
        ));
    }
}
