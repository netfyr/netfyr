use libc::{IFLA_AF_SPEC, IFLA_LINK, IFLA_LINK_NETNSID, IFLA_MASTER};
use netfyr_state::plan::{Diagnostic, InterfaceId};
use rtnetlink::packet_route::link::{AfSpecInet6, AfSpecUnspec, InfoKind, LinkAttribute, LinkInfo};
use rtnetlink::packet_route::route::{RouteAddress, RouteAttribute, RouteFlags, RouteMetric};

use super::*;
use crate::executor::MtuCheck;

const IPV6_MIN_MTU: u32 = 1280;
// RTAX_LOCK represents locked metrics as bits indexed by RTAX_*.
const LOCKED_ROUTE_MTU: u32 = 1 << 2;

impl LinuxTransport {
    pub(crate) async fn check_partial_mtu(
        &mut self,
        target: &InterfaceId,
        expected: u32,
        desired: u32,
    ) -> Result<MtuCheck, BackendError> {
        if target.namespace != self.namespace {
            return Err(stale(target));
        }
        self.drain_notifications()?;
        let deletion_epoch = self.deletion_epoch;
        let packets = self
            .request(
                RouteNetlinkMessage::GetLink(LinkMessage::default()),
                Exchange::Dump,
                0,
            )
            .await?;
        let links = packets
            .into_iter()
            .map(|packet| {
                if packet.kind != RTM_NEWLINK {
                    return Err(BackendError::new(
                        BackendErrorKind::QueryFailed,
                        "unexpected response in MTU dependency inventory",
                    ));
                }
                parse_link(&packet.body)
            })
            .collect::<Result<Vec<_>, _>>()?;
        let link = links
            .iter()
            .find(|link| link.message.header.index == target.index && link.name == target.name)
            .ok_or_else(|| stale(target))?;
        if !link.matches_mtu_target(target, expected) {
            return Err(stale(target));
        }

        let ipv6_mtu = link.ipv6_mtu()?;
        let unsupported = mtu_dependencies(link, &links, ipv6_mtu, expected, desired);
        if !unsupported.is_empty() {
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                unsupported.join(". "),
            ));
        }
        let ipv6_mtu = ipv6_mtu.ok_or_else(|| {
            BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                format!("The existing IPv6 MTU of {} is unavailable", target.name),
            )
        })?;
        self.check_ipv6_route_mtu(target, ipv6_mtu, desired).await?;
        let current = self.prove_mtu_topology(target, expected).await?;
        if !current.matches_mtu_target(target, expected) || current.ipv6_mtu()? != Some(ipv6_mtu) {
            return Err(stale(target));
        }

        self.drain_notifications()?;
        if deletion_epoch != self.deletion_epoch
            || self.generations.get(&target.index) != Some(&target.generation)
        {
            return Err(stale(target));
        }

        Ok(MtuCheck {
            diagnostics: mtu_diagnostics(target, expected, ipv6_mtu, desired),
            ipv6_mtu,
            desired,
        })
    }

    async fn check_ipv6_route_mtu(
        &mut self,
        target: &InterfaceId,
        ipv6_mtu: u32,
        desired: u32,
    ) -> Result<(), BackendError> {
        for route in self.route_inventory(AddressFamily::Inet6, target).await? {
            let Some(risk) = ipv6_route_mtu_risk(&route, target.index, ipv6_mtu, desired) else {
                continue;
            };
            let destination = route
                .attributes
                .iter()
                .find_map(|attribute| match attribute {
                    RouteAttribute::Destination(RouteAddress::Inet6(address)) => Some(*address),
                    _ => None,
                })
                .unwrap_or(std::net::Ipv6Addr::UNSPECIFIED);
            let table = route
                .attributes
                .iter()
                .find_map(|attribute| match attribute {
                    RouteAttribute::Table(table) => Some(*table),
                    _ => None,
                })
                .unwrap_or(u32::from(route.header.table));
            let prefix = route.header.destination_prefix_length;
            let reason = match risk {
                Ipv6RouteMtuRisk::Metric(mtu) => format!(
                    "Changing the MTU of {} to {desired} could reset the configured MTU {mtu} of IPv6 route {destination}/{prefix} in table {table}",
                    target.name,
                ),
                Ipv6RouteMtuRisk::Multipath => format!(
                    "The per-path MTUs of IPv6 route {destination}/{prefix} in table {table} cannot be determined for {}",
                    target.name,
                ),
            };
            return Err(BackendError::new(
                BackendErrorKind::UnsupportedOperation,
                reason,
            ));
        }
        Ok(())
    }

    pub(crate) async fn verify_partial_mtu(
        &mut self,
        target: &InterfaceId,
        check: &MtuCheck,
    ) -> Result<(), BackendError> {
        if target.namespace != self.namespace {
            return Err(stale(target));
        }
        let link = self.prove_mtu_topology(target, check.desired).await?;
        if self.generations.get(&target.index) != Some(&target.generation)
            || !link.matches_mtu_target(target, check.desired)
            || link.ipv6_mtu()? != Some(check.desired)
        {
            return Err(stale(target));
        }
        Ok(())
    }
}

fn mtu_diagnostics(target: &InterfaceId, old: u32, ipv6_mtu: u32, desired: u32) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if ipv6_mtu != desired {
        diagnostics.push(diagnostic(
            Some(target.clone()),
            "ipv6.mtu",
            format!("Linux sets the IPv6 interface MTU from {ipv6_mtu} to {desired} when the link MTU changes"),
        ));
    }
    diagnostics.push(diagnostic(
        Some(target.clone()),
        "mtu",
        format!("The egress MTU changes from {old} to {desired}. Linux updates cached path MTUs as needed"),
    ));
    diagnostics
}

#[derive(Debug, PartialEq, Eq)]
enum Ipv6RouteMtuRisk {
    Metric(u32),
    Multipath,
}

fn ipv6_route_mtu_risk(
    route: &RouteMessage,
    target_index: u32,
    old: u32,
    desired: u32,
) -> Option<Ipv6RouteMtuRisk> {
    // The dump can include learned PMTU exceptions. Updating those entries
    // follows the link MTU and does not overwrite a configured FIB metric.
    if route.header.flags.contains(RouteFlags::Cloned) {
        return None;
    }
    let nexthop_object = route
        .attributes
        .iter()
        .any(|attribute| matches!(attribute, RouteAttribute::NhId(_)));
    let multipath_on_target = route.attributes.iter().any(|attribute| match attribute {
        RouteAttribute::MultiPath(paths) => paths
            .iter()
            .any(|path| path.interface_index == target_index),
        _ => false,
    });
    // Classic IPv6 ECMP siblings can each have different metrics. The dump
    // exposes only the first sibling's metrics alongside RTA_MULTIPATH.
    if multipath_on_target && !nexthop_object {
        return Some(Ipv6RouteMtuRisk::Multipath);
    }
    if !nexthop_object
        && !route
            .attributes
            .contains(&RouteAttribute::Oif(target_index))
    {
        return None;
    }
    let metrics = route
        .attributes
        .iter()
        .find_map(|attribute| match attribute {
            RouteAttribute::Metrics(metrics) => Some(metrics),
            _ => None,
        })?;
    if metrics
        .iter()
        .any(|metric| matches!(metric, RouteMetric::Lock(lock) if lock & LOCKED_ROUTE_MTU != 0))
    {
        return None;
    }
    // Linux rewrites an unlocked route MTU when it would exceed the new
    // device MTU or when it equals the prior IPv6 device MTU.
    let mtu = metrics.iter().find_map(|metric| match metric {
        RouteMetric::Mtu(mtu) if *mtu != desired && (*mtu >= desired || *mtu == old) => Some(*mtu),
        _ => None,
    })?;
    Some(Ipv6RouteMtuRisk::Metric(mtu))
}

fn stale(target: &InterfaceId) -> BackendError {
    BackendError::new(
        BackendErrorKind::StaleState,
        format!(
            "The interface or MTU observations for {} changed. Plan again",
            target.name
        ),
    )
}

impl ParsedLink {
    fn matches_mtu_target(&self, target: &InterfaceId, mtu: u32) -> bool {
        let (_, mac) = link_state(self, ETHERNET);
        self.message.header.index == target.index
            && self.name == target.name
            && self.kind_valid
            && self.mtu() == Some(mtu)
            && mac == target.mac
            && self.kind().is_none_or(|kind| *kind == InfoKind::Veth)
    }

    fn kind(&self) -> Option<&InfoKind> {
        self.message.attributes.iter().find_map(|attribute| {
            let LinkAttribute::LinkInfo(info) = attribute else {
                return None;
            };
            info.iter().find_map(|item| match item {
                LinkInfo::Kind(kind) => Some(kind),
                _ => None,
            })
        })
    }

    fn mtu(&self) -> Option<u32> {
        self.message.attributes.iter().find_map(|attribute| {
            if let LinkAttribute::Mtu(value) = attribute {
                Some(*value)
            } else {
                None
            }
        })
    }

    fn ipv6_mtu(&self) -> Result<Option<u32>, BackendError> {
        let incomplete = || {
            BackendError::new(
                BackendErrorKind::QueryFailed,
                format!("{}: incomplete IPv6 MTU observation", self.name),
            )
        };
        if self.malformed_attributes.contains(&IFLA_AF_SPEC) {
            return Err(incomplete());
        }
        for attribute in &self.message.attributes {
            let LinkAttribute::AfSpecUnspec(families) = attribute else {
                continue;
            };
            for family in families {
                if let AfSpecUnspec::Inet6(ipv6) = family {
                    return ipv6
                        .iter()
                        .find_map(|attribute| match attribute {
                            AfSpecInet6::DevConf(config) => {
                                u32::try_from(config.mtu6).ok().filter(|&mtu| mtu != 0)
                            }
                            _ => None,
                        })
                        .map(Some)
                        .ok_or_else(incomplete);
                }
            }
        }
        Ok(None)
    }
}

fn mtu_dependencies(
    target: &ParsedLink,
    links: &[ParsedLink],
    ipv6_mtu: Option<u32>,
    expected: u32,
    desired: u32,
) -> Vec<String> {
    let mut unsupported = Vec::new();
    if desired < IPV6_MIN_MTU && ipv6_mtu.is_some() {
        unsupported.push(format!(
            "{}: MTU {desired} would shut down IPv6 and can remove addresses, routes and neighbor entries",
            target.name
        ));
    } else if desired < IPV6_MIN_MTU {
        unsupported.push(format!(
            "{}: MTU {desired} would invoke IPv6 shutdown. The backend cannot rule out orphaned IPv6 routes or neighbors",
            target.name
        ));
    } else if ipv6_mtu.is_none() {
        unsupported.push(format!(
            "{}: changing the MTU to {desired} requires an observable existing IPv6 configuration to rule out IPv6 initialization",
            target.name,
        ));
    } else if let Some(mtu) = ipv6_mtu.filter(|mtu| *mtu != expected && *mtu != desired) {
        unsupported.push(format!(
            "The MTU change on {} would replace an independently adjusted IPv6 MTU of {mtu}",
            target.name,
        ));
    }
    for attribute in &target.message.attributes {
        match attribute {
            LinkAttribute::Controller(index) => {
                if let Some(controller) = links
                    .iter()
                    .find(|link| link.message.header.index == *index)
                {
                    unsupported.push(format!(
                        "{}: cannot determine MTU effects on controller {}",
                        target.name, controller.name
                    ));
                } else {
                    unsupported.push(format!(
                        "{}: controller {index} is missing from the MTU dependency inventory",
                        target.name
                    ));
                }
            }
            LinkAttribute::MinMtu(min) if desired < *min => unsupported.push(format!(
                "{}: MTU {desired} is below the device minimum {min}",
                target.name
            )),
            LinkAttribute::MaxMtu(max) if *max != 0 && desired > *max => unsupported.push(format!(
                "{}: MTU {desired} exceeds the device maximum {max}",
                target.name
            )),
            _ => {}
        }
    }
    if target.malformed_attributes.contains(&IFLA_MASTER) {
        unsupported.push(format!(
            "{}: cannot determine its controller for MTU validation",
            target.name
        ));
    }
    for other in links {
        if other.message.header.index == target.message.header.index {
            continue;
        }
        if other.malformed_attributes.contains(&IFLA_LINK)
            || other.malformed_attributes.contains(&IFLA_LINK_NETNSID)
        {
            unsupported.push(format!(
                "{}: incomplete lower link observation for {}, an MTU dependency may be hidden",
                target.name, other.name
            ));
        } else if other
            .message
            .attributes
            .contains(&LinkAttribute::Link(target.message.header.index))
            && !other
                .message
                .attributes
                .iter()
                .any(|attribute| matches!(attribute, LinkAttribute::LinkNetNsId(_)))
        {
            match other.kind() {
                Some(InfoKind::Veth) => {}
                Some(InfoKind::Vlan) => unsupported.push(format!(
                    "{}: cannot manage MTU with attached VLAN child {}",
                    target.name, other.name
                )),
                _ => unsupported.push(format!(
                    "{}: cannot determine MTU effects on dependent interface {}",
                    target.name, other.name
                )),
            }
        }
    }
    unsupported
}

#[cfg(test)]
mod tests {
    use rtnetlink::packet_route::link::Inet6DevConf;
    use rtnetlink::packet_route::route::RouteNextHop;

    use super::*;

    fn link(index: u32, name: &str, mtu: u32) -> ParsedLink {
        let mut message = LinkMessage::default();
        message.header.index = index;
        message.header.link_layer_type = LinkLayerType::Ether;
        message.attributes.push(LinkAttribute::Mtu(mtu));
        ParsedLink {
            message,
            name: name.into(),
            kind_valid: true,
            diagnostics: Vec::new(),
            malformed_attributes: Vec::new(),
        }
    }

    #[test]
    fn lowering_below_ipv6_minimum_must_preserve_device_configuration() {
        let mut target = link(1, "target", 1500);
        for disabled in [0, 1] {
            let mut config = Inet6DevConf::default();
            config.mtu6 = 1500;
            config.disable_ipv6 = disabled;
            let old_ipv6 = target.message.attributes.len();
            target
                .message
                .attributes
                .push(LinkAttribute::AfSpecUnspec(vec![AfSpecUnspec::Inet6(
                    vec![AfSpecInet6::DevConf(config)],
                )]));
            let observed = target.ipv6_mtu().unwrap();
            assert_eq!(observed, Some(1500));
            assert!(mtu_dependencies(&target, &[], observed, 1500, 1400).is_empty());
            let issues = mtu_dependencies(&target, &[], observed, 1500, 1200);
            assert_eq!(issues.len(), 1);
            assert!(issues[0].contains("target: MTU 1200 would shut down IPv6"));
            target.message.attributes.truncate(old_ipv6);
        }

        assert!(!mtu_dependencies(&target, &[], None, 1500, 1400).is_empty());
        assert!(!mtu_dependencies(&target, &[], None, 1200, 1400).is_empty());
        assert!(!mtu_dependencies(&target, &[], None, 1200, 1100).is_empty());
    }

    #[test]
    fn a_partial_change_keeps_an_independently_adjusted_ipv6_mtu() {
        let target = link(1, "target", 1500);
        let issues = mtu_dependencies(&target, &[], Some(1450), 1500, 1400);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("independently adjusted IPv6 MTU of 1450"));
        assert!(mtu_dependencies(&target, &[], Some(1450), 1500, 1450).is_empty());
    }

    #[test]
    fn unlocked_ipv6_route_metric_is_checked_for_both_mtu_directions() {
        let route = |index, mtu, lock| {
            let mut route = RouteMessage::default();
            route.attributes = vec![
                RouteAttribute::Oif(index),
                RouteAttribute::Metrics(vec![RouteMetric::Mtu(mtu), RouteMetric::Lock(lock)]),
            ];
            route
        };
        assert_eq!(
            ipv6_route_mtu_risk(&route(1, 1450, 0), 1, 1500, 1400),
            Some(Ipv6RouteMtuRisk::Metric(1450))
        );
        assert_eq!(
            ipv6_route_mtu_risk(&route(1, 1500, 0), 1, 1500, 1600),
            Some(Ipv6RouteMtuRisk::Metric(1500))
        );
        assert_eq!(ipv6_route_mtu_risk(&route(1, 1450, 0), 1, 1500, 1600), None);
        assert_eq!(
            ipv6_route_mtu_risk(&route(1, 1450, LOCKED_ROUTE_MTU), 1, 1500, 1400),
            None
        );
        assert_eq!(ipv6_route_mtu_risk(&route(2, 1450, 0), 1, 1500, 1400), None);
        let mut learned = route(1, 1450, 0);
        learned.header.flags.insert(RouteFlags::Cloned);
        assert_eq!(ipv6_route_mtu_risk(&learned, 1, 1500, 1400), None);
    }

    #[test]
    fn ipv6_ecmp_dump_does_not_prove_an_individual_nexthops_metrics() {
        let mut route = RouteMessage::default();
        let mut next_hop = RouteNextHop::default();
        next_hop.interface_index = 1;
        route.attributes = vec![RouteAttribute::MultiPath(vec![next_hop])];
        assert_eq!(
            ipv6_route_mtu_risk(&route, 1, 1500, 1400),
            Some(Ipv6RouteMtuRisk::Multipath)
        );
        assert_eq!(ipv6_route_mtu_risk(&route, 2, 1500, 1400), None);

        route.attributes = vec![
            RouteAttribute::NhId(37),
            RouteAttribute::Metrics(vec![RouteMetric::Mtu(1450)]),
        ];
        assert_eq!(
            ipv6_route_mtu_risk(&route, 1, 1500, 1400),
            Some(Ipv6RouteMtuRisk::Metric(1450))
        );
    }

    #[test]
    fn mtu_diagnostics_explain_the_implicit_ipv6_effect() {
        let target = InterfaceId {
            namespace: NamespaceId {
                device: 4,
                inode: 2,
            },
            index: 1,
            generation: 3,
            name: "target".into(),
            device_type: ETHERNET.into(),
            mac: None,
        };
        let diagnostics = mtu_diagnostics(&target, 1500, 1500, 1400);
        assert_eq!(diagnostics[0].target, Some(target.clone()));
        assert_eq!(diagnostics[0].field.as_deref(), Some("ipv6.mtu"));
        assert!(diagnostics[0].message.contains("from 1500 to 1400"));
        assert_eq!(mtu_diagnostics(&target, 1500, 1400, 1400).len(), 1);
    }

    #[test]
    fn mtu_dependencies_distinguish_vlan_child_from_veth_peer_and_foreign_lower() {
        let target = link(1, "target", 1500);
        let make_upper = |index, name, kind, foreign| {
            let mut upper = link(index, name, 1500);
            upper.message.attributes.extend([
                LinkAttribute::Link(1),
                LinkAttribute::LinkInfo(vec![LinkInfo::Kind(kind)]),
            ]);
            if foreign {
                upper.message.attributes.push(LinkAttribute::LinkNetNsId(2));
            }
            upper
        };
        let links = [
            make_upper(2, "vlan", InfoKind::Vlan, false),
            make_upper(3, "peer", InfoKind::Veth, false),
            make_upper(4, "foreign_lower", InfoKind::Vlan, true),
        ];
        let issues = mtu_dependencies(&target, &links, Some(1500), 1500, 1400);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("attached VLAN child vlan"));
        assert_eq!(
            mtu_dependencies(&target, &links, Some(1500), 1500, 1600),
            issues
        );
    }

    #[test]
    fn incomplete_link_attributes_do_not_become_absent_dependencies() {
        let mut target = link(1, "target", 1500);
        target.malformed_attributes.push(IFLA_AF_SPEC);
        assert_eq!(
            target.ipv6_mtu().unwrap_err().kind,
            BackendErrorKind::QueryFailed
        );
        let mut child = link(2, "child", 1400);
        child.malformed_attributes.push(IFLA_LINK);
        let issues = mtu_dependencies(&target, &[child], Some(1500), 1500, 1400);
        assert_eq!(issues.len(), 1);
        assert!(issues[0].contains("incomplete lower link observation for child"));
    }
}
