//! Deterministic reconciliation-plan rendering.

use serde_json::{Value as JsonValue, json};

use netfyr_state::plan::{FieldChange, InterfaceId, Ipv4Address, Operation, OperationKind};
use netfyr_state::{Match, Value};

use crate::{ConflictIdentity, Diagnostic, ReconcilePlan};

/// The winning contribution key recorded for one changed field, if any.
fn change_source<'a>(plan: &'a ReconcilePlan, change: &FieldChange) -> Option<&'a str> {
    plan.provenance
        .iter()
        .find(|entry| entry.target == change.target && entry.field == change.field)
        .and_then(|entry| entry.source.as_deref())
}

/// One line per changed field, each followed by the operations that
/// implement it in execution order, so a rebuild's transient removals are
/// visible (FR-009, FR-010).
pub fn render_text(plan: &ReconcilePlan) -> String {
    let mut text = render_changes_text(plan);
    for diagnostic in &plan.diagnostics {
        text.push_str(&format!("diagnostic: {}\n", diagnostic_text(diagnostic)));
    }
    text
}

/// Render the changes and ordered operations for callers that present diagnostics separately.
pub fn render_changes_text(plan: &ReconcilePlan) -> String {
    let operations = &plan.diff().operations;
    let mut listed = vec![false; operations.len()];
    let mut text = String::new();
    for change in &plan.diff().changes {
        let source = change_source(plan, change)
            .map(|source| format!(" (source: {source})"))
            .unwrap_or_default();
        text.push_str(&format!(
            "{} {}: {} -> {}{}\n",
            device_text(&change.target),
            change.field,
            change
                .old
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            change
                .desired
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_default(),
            source,
        ));
        for (index, operation) in operations.iter().enumerate() {
            if operation.target == change.target
                && operation.kind.field() == Some(change.field.as_str())
            {
                listed[index] = true;
                text.push_str(&format!("  {}\n", operation_text(index, operation)));
            }
        }
    }
    // Never hide an operation, even one that implements no listed change.
    for (index, operation) in operations.iter().enumerate() {
        if !listed[index] {
            text.push_str(&format!(
                "{} {}\n",
                device_text(&operation.target),
                operation_text(index, operation)
            ));
        }
    }
    text
}

fn device_text(interface: &InterfaceId) -> String {
    format!("{}/{}", interface.namespace.inode, interface.name)
}

/// `#<index> <kind> <arguments>`, then the operations it waits for.
fn operation_text(index: usize, operation: &Operation) -> String {
    let arguments = match &operation.kind {
        OperationKind::SetMtu(mtu) => format!(" {mtu}"),
        OperationKind::SetEnabled(enabled) => format!(" {enabled}"),
        OperationKind::AddIpv4(address)
        | OperationKind::RemoveIpv4(address)
        | OperationKind::ReplaceIpv4(address) => {
            let mut text = format!(" {}", address_text(address));
            for (name, lifetime) in [
                ("valid_lft", address.valid_lft),
                ("preferred_lft", address.preferred_lft),
            ] {
                match lifetime {
                    Some(u32::MAX) => text.push_str(&format!(" {name} forever")),
                    Some(seconds) => text.push_str(&format!(" {name} {seconds}")),
                    None => {}
                }
            }
            text
        }
        OperationKind::SetField { value, .. } => format!(" {value}"),
        OperationKind::AddEntity | OperationKind::RemoveEntity => String::new(),
    };
    let after = if operation.depends_on.is_empty() {
        String::new()
    } else {
        let dependencies: Vec<_> = operation
            .depends_on
            .iter()
            .map(|dependency| format!("#{dependency}"))
            .collect();
        format!(" (after {})", dependencies.join(", "))
    };
    format!("#{index} {}{arguments}{after}", operation.kind.kind_name())
}

pub fn render_json(plan: &ReconcilePlan) -> JsonValue {
    let mut output = json!({
        "schema_version": 1,
        "changes": plan.diff().changes.iter().map(|change| json!({
            "interface": interface_json(&change.target),
            "field": change.field,
            "old": change.old.as_ref().map(value_json),
            "desired": change.desired.as_ref().map(value_json),
            "source": change_source(plan, change),
        })).collect::<Vec<_>>(),
        "operations": plan.diff().operations.iter().enumerate().map(|(index, operation)| json!({
            "index": index,
            "interface": interface_json(&operation.target),
            "kind": operation.kind.kind_name(),
            "field": operation.kind.field(),
            "arguments": arguments_json(&operation.kind),
            "depends_on": operation.depends_on,
            "address_group": operation.address_group.as_ref().map(|group| group.addresses.iter().map(|entry| address_text(&entry.address)).collect::<Vec<_>>()),
        })).collect::<Vec<_>>(),
        "diagnostics": plan.diagnostics.iter().map(diagnostic_json).collect::<Vec<_>>(),
    });
    if let Some(update) = plan.partial_update() {
        output["partial_update"] = json!({
            "name": update.name,
            "interface": interface_json(&update.target),
            "fields": update.fields.iter().map(|(key, value)| (key.clone(), value_json(value))).collect::<serde_json::Map<_, _>>(),
        });
    }
    output
}

/// The arguments of one operation, keyed by name; omitted lifetimes are
/// `null`, i.e. the kernel default.
fn arguments_json(kind: &OperationKind) -> JsonValue {
    match kind {
        OperationKind::SetMtu(mtu) => json!({ "mtu": mtu }),
        OperationKind::SetEnabled(enabled) => json!({ "enabled": enabled }),
        OperationKind::AddIpv4(address)
        | OperationKind::RemoveIpv4(address)
        | OperationKind::ReplaceIpv4(address) => json!({
            "ip": address_text(address),
            "valid_lft": address.valid_lft,
            "preferred_lft": address.preferred_lft,
        }),
        OperationKind::SetField { value, .. } => json!({ "value": value_json(value) }),
        OperationKind::AddEntity | OperationKind::RemoveEntity => json!({}),
    }
}

fn address_text(address: &Ipv4Address) -> String {
    format!("{}/{}", address.ip, address.prefix_len)
}

fn interface_json(interface: &InterfaceId) -> JsonValue {
    json!({
        "namespace": { "device": interface.namespace.device, "inode": interface.namespace.inode },
        "index": interface.index,
        "generation": interface.generation,
        "name": interface.name,
    })
}

fn value_json(value: &Value) -> JsonValue {
    match value {
        Value::String(value) => json!(value),
        Value::U64(value) => json!(value),
        Value::I64(value) => json!(value),
        Value::Bool(value) => json!(value),
        Value::IpAddr(value) => json!(value.to_string()),
        Value::IpNetwork((value, prefix)) => json!(format!("{value}/{prefix}")),
        Value::List(values) => JsonValue::Array(values.iter().map(value_json).collect()),
        Value::Map(values) => JsonValue::Object(
            values
                .iter()
                .map(|(key, value)| (key.clone(), value_json(value)))
                .collect(),
        ),
    }
}

fn diagnostic_json(diagnostic: &Diagnostic) -> JsonValue {
    match diagnostic {
        Diagnostic::ValueConflict(conflict) => json!({
            "kind": "value-conflict",
            "interface": interface_json(&conflict.target),
            "identity": identity_json(&conflict.identity),
            "competing": conflict.competing.iter().map(|competing| json!({
                "source": &competing.source,
                "value": value_json(&competing.value),
            })).collect::<Vec<_>>(),
            "winner": json!({
                "source": &conflict.winner.source,
                "value": value_json(&conflict.winner.value),
            }),
        }),
        Diagnostic::UnmatchedPolicy(unmatched) => {
            json!({
                "kind": "unmatched-policy",
                "policy": unmatched.policy,
                "selector": selector_json(&unmatched.selector),
            })
        }
        Diagnostic::RetainedIpv4Address {
            target,
            ip,
            prefix_len,
            source,
        } => json!({
            "kind": "retained-ipv4-address",
            "interface": interface_json(target),
            "address": format!("{ip}/{prefix_len}"),
            "source": source,
        }),
    }
}

fn selector_json(selector: &Match) -> JsonValue {
    let mut fields = serde_json::Map::new();
    for (name, value) in [
        ("name", &selector.name),
        ("type", &selector.r#type),
        ("driver", &selector.driver),
        ("pci_path", &selector.pci_path),
        ("mac", &selector.mac),
    ] {
        if let Some(value) = value {
            fields.insert(name.into(), json!(value));
        }
    }
    JsonValue::Object(fields)
}

/// The conflicted field path or address identity, as structured JSON.
fn identity_json(identity: &ConflictIdentity) -> JsonValue {
    match identity {
        ConflictIdentity::Field { path } => json!({ "field": path }),
        ConflictIdentity::Address { ip } => json!({ "address": value_json(ip) }),
    }
}

/// Format one diagnostic without a heading or trailing newline.
pub fn diagnostic_text(diagnostic: &Diagnostic) -> String {
    match diagnostic {
        Diagnostic::ValueConflict(conflict) => {
            let identity = match &conflict.identity {
                ConflictIdentity::Field { path } => format!("field {path}"),
                ConflictIdentity::Address { ip } => format!("address {ip}"),
            };
            let winner = format!("{} ({})", conflict.winner.source, conflict.winner.value);
            let losers: Vec<_> = conflict
                .competing
                .iter()
                .filter(|competing| {
                    competing.source != conflict.winner.source
                        || competing.value != conflict.winner.value
                })
                .map(|competing| format!("{} ({})", competing.source, competing.value))
                .collect();
            format!(
                "value conflict on {} {identity}: {winner} wins over {}",
                conflict.target.name,
                losers.join(", ")
            )
        }
        Diagnostic::UnmatchedPolicy(unmatched) => {
            format!(
                "policy {} selector {} matched no interfaces",
                unmatched.policy, unmatched.selector
            )
        }
        Diagnostic::RetainedIpv4Address {
            target,
            ip,
            prefix_len,
            source,
        } => format!(
            "{} retains {ip}/{prefix_len} in its desired IPv4 list from {source}",
            target.name,
        ),
    }
}
