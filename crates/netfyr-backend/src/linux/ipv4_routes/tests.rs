use super::*;
use libc::{RT_TABLE_LOCAL, RT_TABLE_MAIN};
use rtnetlink::packet_route::route::{
    RouteAddress, RouteAttribute, RouteProtocol, RouteScope, RouteType,
};

fn removed_route_effects(
    device: &DeviceObservation,
    address: &Ipv4Address,
    routes: &[RouteMessage],
    observed: &[RouteSource],
    remaining: &[Operation],
) -> Result<Vec<Diagnostic>, BackendError> {
    let mut projection = Ipv4Projection {
        sources: observed.to_vec(),
        routes: routes.to_vec(),
        arp: None,
    };
    projection
        .step(
            device,
            &OperationKind::RemoveIpv4(address.clone()),
            remaining,
        )
        .map(|check| {
            assert!(check.diagnostics.iter().any(|entry| {
                entry.field.as_deref() == Some("ipv4.connections")
                    && entry.message.contains("masqueraded connections")
            }));
            check
                .diagnostics
                .into_iter()
                .filter(|entry| entry.field.as_deref() == Some("ipv4.routes"))
                .collect()
        })
}

fn device() -> DeviceObservation {
    DeviceObservation {
        identity: InterfaceId {
            namespace: NamespaceId {
                device: 0,
                inode: 0,
            },
            index: 3,
            generation: 1,
            name: "test".into(),
            device_type: ETHERNET.into(),
            mac: None,
        },
        state: State::new(Source::Kernel),
        addresses: vec![AddressObservation {
            address: Ipv4Address {
                ip: Ipv4Addr::new(192, 0, 2, 1),
                prefix_len: 24,
                valid_lft: None,
                preferred_lft: None,
            },
            flags: libc::IFA_F_PERMANENT,
            scope: 0,
            peer: None,
            broadcast: Ipv4Addr::UNSPECIFIED,
            prefix_metric: 0,
        }],
        addresses_complete: true,
        observed_at: Instant::now(),
    }
}

fn route_source(address: &AddressObservation, prefix_metric: u32) -> RouteSource {
    RouteSource {
        address: AddressObservation {
            prefix_metric,
            ..address.clone()
        },
        omitted_rebuild_attribute: (prefix_metric != 0).then_some("prefix route metric"),
    }
}

fn connected_route(device: &DeviceObservation, source: Ipv4Addr) -> RouteMessage {
    let mut route = RouteMessage::default();
    route.header.address_family = AddressFamily::Inet;
    route.header.protocol = RouteProtocol::Kernel;
    route.header.kind = RouteType::Unicast;
    route.header.scope = RouteScope::Link;
    route.header.destination_prefix_length = 24;
    route.header.table = RT_TABLE_MAIN;
    route.attributes = vec![
        RouteAttribute::Oif(device.identity.index),
        RouteAttribute::PrefSource(RouteAddress::Inet(source)),
        RouteAttribute::Destination(RouteAddress::Inet(Ipv4Addr::new(192, 0, 2, 0))),
    ];
    route
}

#[test]
fn compact_route_checks_preserve_multiplicity_and_reject_a_different_baseline() {
    let device = device();
    let source = device.addresses[0].address.ip;
    let original = GeneratedRoute::from_message(&connected_route(&device, source)).unwrap();
    let changed = GeneratedRoute {
        metric: 42,
        ..original
    };
    let check = Ipv4Check {
        diagnostics: Vec::new(),
        fib: Some(FibCheck {
            before: vec![original; 1000],
            after: vec![original; 999],
        }),
    };
    let expected = check.precondition();
    let changes = expected.changes.as_ref().unwrap();
    assert_eq!(changes.removed, [original]);
    assert!(changes.added.is_empty());
    let baseline = check.before_routes().unwrap();
    assert!(check.matches_precondition(&expected, Some(&baseline)));

    let same_removal = Ipv4Check {
        diagnostics: Vec::new(),
        fib: Some(FibCheck {
            before: vec![original, changed],
            after: vec![changed],
        }),
    };
    assert!(!same_removal.matches_precondition(&expected, Some(&baseline)));
}

#[test]
fn configured_route_through_target_cannot_be_lost_temporarily() {
    let device = device();
    let mut route = RouteMessage::default();
    route.header.address_family = AddressFamily::Inet;
    route.header.protocol = RouteProtocol::Static;
    route.header.destination_prefix_length = 24;
    route.header.table = RT_TABLE_MAIN;
    route.attributes = vec![
        RouteAttribute::Oif(device.identity.index),
        RouteAttribute::Destination(RouteAddress::Inet(Ipv4Addr::new(198, 51, 100, 0))),
    ];
    let entry = device.addresses[0].clone();
    let error = removed_route_effects(
        &device,
        &entry.address,
        &[route],
        &[route_source(&entry, 0)],
        &[],
    )
    .unwrap_err();
    assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
    assert!(error.message.contains("198.51.100.0/24 in table 254"));
}

#[test]
fn expiry_rejects_address_operations_that_change_the_deferred_effects() {
    let device = device();
    let mut expiring = device.addresses[0].clone();
    expiring.address.valid_lft = Some(60);
    expiring.address.preferred_lft = Some(60);
    let mut permanent = device.addresses[0].address.clone();
    permanent.ip = Ipv4Addr::new(198, 51, 100, 1);
    let projection = Ipv4Projection {
        sources: vec![route_source(&expiring, 0)],
        routes: Vec::new(),
        arp: None,
    };
    let remaining = [Operation {
        target: device.identity.clone(),
        kind: OperationKind::AddIpv4(permanent),
        depends_on: Vec::new(),
        address_group: None,
    }];
    let error = projection
        .expiry_effects(&device, &expiring.address, &remaining)
        .err()
        .expect("expiry would have different ARP effects");
    assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
    assert!(error.message.contains("remaining IPv4 operations"));
}

#[test]
fn lower_broadcast_kernel_boundary_uses_major_and_minor_versions() {
    assert!(release_version("5.13.19").is_some_and(|version| version < (5, 14)));
    assert_eq!(release_version("5.14.0"), Some((5, 14)));
    assert_eq!(release_version("7.1.0-0.rc6.40.fc45"), Some((7, 1)));
    assert_eq!(release_version("custom"), None);
}

#[test]
fn generated_route_withdrawal_is_reported() {
    let mut device = device();
    device
        .state
        .fields
        .insert("enabled".into(), Value::Bool(true));
    let entry = device.addresses[0].clone();
    for metric in [0, 100] {
        let mut route = connected_route(&device, entry.address.ip);
        if metric != 0 {
            route.attributes.push(RouteAttribute::Priority(metric));
        }
        let effects = removed_route_effects(
            &device,
            &entry.address,
            &[route],
            &[route_source(&entry, metric)],
            &[],
        )
        .unwrap();
        assert_eq!(effects.len(), 1);
        assert!(effects[0].message.contains(&format!(
            "generated IPv4 unicast route 192.0.2.0/24 in table 254 with metric {metric}"
        )));
    }
}

#[test]
fn kernel_protocol_route_with_a_different_metric_is_not_generated() {
    let mut device = device();
    device
        .state
        .fields
        .insert("enabled".into(), Value::Bool(true));
    let entry = device.addresses[0].clone();
    let mut route = connected_route(&device, entry.address.ip);
    route.attributes.push(RouteAttribute::Priority(200));
    let error = removed_route_effects(
        &device,
        &entry.address,
        &[route],
        &[route_source(&entry, 0)],
        &[],
    )
    .unwrap_err();
    assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
    assert!(error.message.contains("with metric 200"));
}

#[test]
fn adding_an_address_cannot_adopt_an_existing_connected_route() {
    let mut device = device();
    device
        .state
        .fields
        .insert("enabled".into(), Value::Bool(true));
    let mut old = device.addresses[0].clone();
    old.address.prefix_len = 32;
    let new = device.addresses[0].address.clone();
    let old = route_source(&old, 0);
    let mut routes: Vec<_> = old
        .generated_routes(&device.identity, true, &[])
        .unwrap()
        .into_iter()
        .map(|route| route.message())
        .collect();
    routes.push(connected_route(&device, new.ip));
    let mut projection = Ipv4Projection {
        sources: vec![old],
        routes,
        arp: None,
    };
    for lifetime in [None, Some(60)] {
        let new = Ipv4Address {
            valid_lft: lifetime,
            preferred_lft: lifetime,
            ..new.clone()
        };
        let error = projection
            .step(&device, &OperationKind::AddIpv4(new), &[])
            .expect_err("the configured route can be deleted with the new address");
        assert!(error.message.contains("configured IPv4 route 192.0.2.0/24"));
    }
}

#[test]
fn carrier_down_rebuild_allows_only_one_addition() {
    let mut device = device();
    device
        .state
        .fields
        .insert("enabled".into(), Value::Bool(true));
    device
        .state
        .fields
        .insert("carrier".into(), Value::Bool(false));
    let address = device.addresses[0].address.clone();
    let mut projection = Ipv4Projection {
        sources: vec![route_source(&device.addresses[0], 0)],
        routes: Vec::new(),
        arp: None,
    };
    let remaining = [
        address.clone(),
        Ipv4Address {
            ip: Ipv4Addr::new(192, 0, 2, 2),
            ..address.clone()
        },
    ]
    .map(|address| Operation {
        target: device.identity.clone(),
        kind: OperationKind::AddIpv4(address),
        depends_on: vec![0],
        address_group: None,
    });
    let remove = OperationKind::RemoveIpv4(address.clone());
    let error = projection
        .step(&device, &remove, &remaining)
        .expect_err("carrier-down route flags are unmodeled");
    assert!(error.message.contains("carrier"));
    assert_eq!(projection.sources.len(), 1);

    projection.step(&device, &remove, &remaining[..1]).unwrap();
    projection.step(&device, &remaining[0].kind, &[]).unwrap();
    assert_eq!(projection.sources.len(), 1);
    assert!(projection.sources[0].is(&address));
}

#[test]
fn nonzero_subnet_in_zero_first_octet_generates_connected_and_broadcast_routes() {
    let mut device = device();
    device
        .state
        .fields
        .insert("enabled".into(), Value::Bool(true));
    let mut address = device.addresses[0].address.clone();
    address.ip = Ipv4Addr::new(0, 1, 2, 3);
    let mut projection = Ipv4Projection {
        sources: Vec::new(),
        routes: Vec::new(),
        arp: None,
    };
    let operation = OperationKind::AddIpv4(address);
    let check = projection.step(&device, &operation, &[]).unwrap();
    assert!(
        check
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("unicast route 0.1.2.0/24"))
    );
    assert!(
        check
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("broadcast route 0.1.2.255/32"))
    );
    assert!(matches!(
        Ipv4Projection { sources: Vec::new(), routes: Vec::new(), arp: None }
            .arp_effect(&device, &operation),
        Some(ArpEffect::Broadcast(ip)) if ip == Ipv4Addr::new(0, 1, 2, 255)
    ));
}

#[test]
fn rebuild_cannot_drop_the_retained_primary_address_metric() {
    let device = device();
    let entry = &device.addresses[0];
    let mut route = connected_route(&device, entry.address.ip);
    route.attributes.push(RouteAttribute::Priority(50));
    let remaining = [Operation {
        target: device.identity.clone(),
        kind: OperationKind::AddIpv4(entry.address.clone()),
        depends_on: vec![0],
        address_group: None,
    }];
    let error = removed_route_effects(
        &device,
        &entry.address,
        &[route],
        &[route_source(entry, 50)],
        &remaining,
    )
    .unwrap_err();
    assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
    assert!(error.message.contains("prefix route metric"));
}

#[test]
fn configured_local_and_broadcast_routes_can_depend_on_a_secondary_destination() {
    use rtnetlink::packet_route::route::RouteMetric;

    let mut device = device();
    device
        .state
        .fields
        .insert("enabled".into(), Value::Bool(true));
    let primary = device.addresses[0].clone();
    let mut secondary = primary.clone();
    secondary.address.ip = Ipv4Addr::new(192, 0, 2, 2);
    secondary.flags |= IFA_F_SECONDARY;
    device.addresses.push(secondary.clone());

    let broadcast = Ipv4Addr::new(192, 0, 2, 127);
    secondary.broadcast = broadcast;
    let sources = [route_source(&primary, 0), route_source(&secondary, 0)];
    for (kind, scope, destination) in [
        (RouteType::Local, RouteScope::Host, secondary.address.ip),
        (RouteType::Broadcast, RouteScope::Link, broadcast),
    ] {
        let mut route = RouteMessage::default();
        route.header.address_family = AddressFamily::Inet;
        route.header.protocol = RouteProtocol::Kernel;
        route.header.kind = kind;
        route.header.scope = scope;
        route.header.destination_prefix_length = 32;
        route.header.table = RT_TABLE_LOCAL;
        route.attributes = vec![
            RouteAttribute::Oif(device.identity.index),
            RouteAttribute::PrefSource(RouteAddress::Inet(primary.address.ip)),
            RouteAttribute::Destination(RouteAddress::Inet(destination)),
        ];
        let effects = removed_route_effects(
            &device,
            &secondary.address,
            std::slice::from_ref(&route),
            &sources,
            &[],
        )
        .unwrap();
        assert_eq!(effects.len(), 1);
        route
            .attributes
            .push(RouteAttribute::Metrics(vec![RouteMetric::Mtu(1400)]));
        let error = removed_route_effects(&device, &secondary.address, &[route], &sources, &[])
            .unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
        assert!(
            error
                .message
                .contains(&format!("{destination}/32 in table 255"))
        );
    }
}
