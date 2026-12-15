use std::fmt;

use netfyr_reconcile::Contribution;
use netfyr_state::{Error as StateError, SchemaRegistry, Source, State, Value, Warning};

use crate::PolicyOptions;

/// A named update to one existing Ethernet or veth interface.
///
/// The contribution is scoped to one invocation. The resulting runtime
/// configuration stays in effect until changed. Apply leaves policy files
/// intact and provides no checkpoint or rollback.
#[derive(Clone, Debug)]
pub struct PartialRequest {
    pub(crate) contribution: Contribution,
    pub(crate) warnings: Vec<Warning>,
    pub(crate) query_enabled: Option<bool>,
}

impl PartialRequest {
    /// Read exactly one native state. Edited query YAML uses the configured
    /// match strategy. An address list copied from query remains explicit intent.
    pub fn from_yaml(
        name: impl Into<String>,
        yaml: &str,
        options: &PolicyOptions,
    ) -> Result<Self, PartialRequestError> {
        let name = name.into();
        let registry = SchemaRegistry::new();
        let states = registry
            .from_yaml(yaml)
            .map_err(PartialRequestError::State)?;
        Self::prepare(name, &states, options, &registry)
    }

    /// Prepare one state using the same validation as native YAML.
    /// The request name supplies the static source and its default priority.
    pub fn from_state(
        name: impl Into<String>,
        state: &State,
        options: &PolicyOptions,
    ) -> Result<Self, PartialRequestError> {
        Self::prepare(
            name.into(),
            std::slice::from_ref(state),
            options,
            &SchemaRegistry::new(),
        )
    }

    /// Override the normal static contribution priority.
    #[must_use]
    pub fn with_priority(mut self, priority: i32) -> Self {
        self.contribution.priority = priority;
        self
    }

    fn prepare(
        name: String,
        states: &[State],
        options: &PolicyOptions,
        registry: &SchemaRegistry,
    ) -> Result<Self, PartialRequestError> {
        if name.trim().is_empty() {
            return Err(PartialRequestError::MissingName);
        }
        let [input] = states else {
            return Err(PartialRequestError::StateCount(states.len()));
        };
        let mut prepared = netfyr_state::prepare_for_apply_with_registry(states, options, registry)
            .map_err(PartialRequestError::State)?;
        let mut state = prepared.states.remove(0);
        // A whole query document includes the administrative state. Accept it
        // as an assertion of the current state, since changing it is outside
        // the partial-update capability.
        let query_enabled = if input.match_spec.is_empty() || input.source == Source::Kernel {
            match state.fields.shift_remove("enabled") {
                Some(Value::Bool(enabled)) => Some(enabled),
                _ => None,
            }
        } else {
            None
        };
        let source = Source::Static {
            policy: name.clone(),
        };
        let priority = source.default_priority();
        Ok(Self {
            contribution: Contribution::new(
                name.clone(),
                name,
                source,
                state.device_type,
                state.match_spec,
                state.fields,
                priority,
            ),
            warnings: prepared.warnings,
            query_enabled,
        })
    }
}

/// Invalid input to a native partial request.
#[derive(Debug)]
pub enum PartialRequestError {
    MissingName,
    StateCount(usize),
    State(StateError),
}

impl fmt::Display for PartialRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingName => f.write_str("a partial request needs a nonempty name"),
            Self::StateCount(count) => write!(
                f,
                "a partial request needs one device state (found {count})"
            ),
            Self::State(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PartialRequestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::State(error) => Some(error),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn omission_and_empty_ipv4_map_do_not_contribute_an_address_list() {
        let options = PolicyOptions::default();
        let selector = "match: {name: eth0}\nmtu: 1400\n";
        let omitted = PartialRequest::from_yaml("change", selector, &options).unwrap();
        assert!(omitted.contribution.fields.get("ipv4").is_none());
        for (yaml, explicitly_managed) in [("ipv4: {}\n", false), ("ipv4: {addresses: []}\n", true)]
        {
            let request =
                PartialRequest::from_yaml("change", &format!("{selector}{yaml}"), &options)
                    .unwrap();
            let Some(Value::Map(ipv4)) = request.contribution.fields.get("ipv4") else {
                panic!("expected IPv4 map");
            };
            assert_eq!(
                ipv4.get("addresses"),
                explicitly_managed.then_some(&Value::List(vec![]))
            );
        }
        assert!(matches!(
            PartialRequest::from_yaml("change", "[]", &options),
            Err(PartialRequestError::StateCount(0))
        ));
        assert!(matches!(
            PartialRequest::from_yaml("change", "", &options),
            Err(PartialRequestError::State(StateError::EmptyInput))
        ));
    }

    #[test]
    fn unsupported_clear_names_the_address_path() {
        assert!(matches!(
            PartialRequest::from_yaml(
                "change",
                "match: {name: eth0}\nmtu: 1400\nipv4: {addresses: null}",
                &PolicyOptions::default(),
            ),
            Err(PartialRequestError::State(StateError::NullField { path }))
                if path == "ipv4.addresses"
        ));
    }
}
