use netfyr_state::Value;
use netfyr_state::plan::{FieldChange, InterfaceId};

use crate::address::{ADDRESS_PATH, address_identity};
use crate::bind::BoundDevice;
use crate::diff::{collect_leaves, lookup};
use crate::merge::Merged;
use crate::{Contribution, Diagnostic, PartialUpdate, ReconcileError};

pub(super) struct Scope<'a> {
    request: &'a Contribution,
    target: &'a InterfaceId,
    paths: Vec<String>,
}

impl<'a> Scope<'a> {
    pub(super) fn resolve(
        request: &'a Contribution,
        devices: &[BoundDevice<'a>],
    ) -> Result<Self, ReconcileError> {
        let mut paths = Vec::new();
        collect_leaves(&request.fields, "", &mut paths);
        let unsupported: Vec<_> = paths
            .iter()
            .filter(|path| !matches!(path.as_str(), "mtu" | ADDRESS_PATH))
            .cloned()
            .collect();
        if !unsupported.is_empty() {
            return Err(ReconcileError::UnsupportedPartialFields(unsupported));
        }

        let matches: Vec<_> = devices
            .iter()
            .filter(|device| {
                device
                    .contributions
                    .iter()
                    .any(|input| input.key == request.key)
            })
            .map(|device| &device.observation.identity)
            .collect();
        let [target] = matches.as_slice() else {
            return Err(ReconcileError::PartialTargetCount {
                selector: Box::new(request.match_spec.clone()),
                matches: matches.into_iter().cloned().collect(),
            });
        };
        // The native backend reports veth with the same type as physical Ethernet.
        if target.device_type != "ethernet" {
            return Err(ReconcileError::UnsupportedPartialTarget(Box::new(
                (*target).clone(),
            )));
        }
        Ok(Self {
            request,
            target,
            paths,
        })
    }

    pub(super) fn includes(&self, change: &FieldChange) -> bool {
        change.target == *self.target && self.paths.contains(&change.field)
    }

    pub(super) fn update(&self) -> PartialUpdate {
        PartialUpdate {
            name: self.request.policy.clone(),
            target: self.target.clone(),
            fields: self.request.fields.clone(),
        }
    }

    pub(super) fn retained_addresses(
        &self,
        target: &InterfaceId,
        merged: &Merged,
    ) -> impl Iterator<Item = Diagnostic> {
        let explain = target == self.target
            && matches!(lookup(&self.request.fields, ADDRESS_PATH), Some(Value::List(list)) if list.is_empty());
        let addresses = match lookup(&merged.fields, ADDRESS_PATH) {
            Some(Value::List(addresses)) if explain => addresses.as_slice(),
            _ => &[],
        };
        addresses
            .iter()
            .zip(merged.list_elements.get(ADDRESS_PATH).into_iter().flatten())
            .filter_map(move |(address, source)| {
                let (ip, prefix_len) = address_identity(address)?;
                Some(Diagnostic::RetainedIpv4Address {
                    target: target.clone(),
                    ip,
                    prefix_len,
                    source: source.clone(),
                })
            })
    }
}
