use std::collections::BTreeSet;
use std::net::Ipv4Addr;

use libc::RTM_NEWNEIGH;
use netfyr_state::plan::{Diagnostic, InterfaceId};
use rtnetlink::packet_core::Parseable;
use rtnetlink::packet_route::link::{LinkAttribute, LinkFlags, LinkLayerType, LinkMessage};
use rtnetlink::packet_route::neighbour::{
    NeighbourAddress, NeighbourAttribute, NeighbourFlags, NeighbourMessage, NeighbourState,
};
use rtnetlink::packet_route::route::RouteType;
use rtnetlink::packet_route::{AddressFamily, RouteNetlinkMessage};

use super::super::{Exchange, LinuxTransport, diagnostic};
use crate::{BackendError, BackendErrorKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArpEffect {
    Broadcast(Ipv4Addr),
    Flush,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct ArpCheck {
    pub(super) diagnostics: Vec<Diagnostic>,
}

#[derive(Clone)]
pub(super) struct ArpInventory {
    neighbors: Vec<ArpEntry>,
    proxy: Option<Vec<Ipv4Addr>>,
}

#[derive(Clone, Debug)]
struct ArpEntry {
    address: Ipv4Addr,
    protected: bool,
    statically_valid: bool,
}

struct NoarpDerivation<'a> {
    directed_broadcasts: &'a BTreeSet<Ipv4Addr>,
    link_broadcast: Option<[u8; 6]>,
}

impl<'a> NoarpDerivation<'a> {
    fn from_link(link: &LinkMessage, directed_broadcasts: &'a BTreeSet<Ipv4Addr>) -> Option<Self> {
        let header = &link.header;
        if header.link_layer_type != LinkLayerType::Ether
            || header
                .flags
                .intersects(LinkFlags::Noarp | LinkFlags::Loopback | LinkFlags::Pointopoint)
        {
            return None;
        }
        let mut broadcasts = link
            .attributes
            .iter()
            .filter_map(|attribute| match attribute {
                LinkAttribute::Broadcast(bytes) => Some(bytes.as_slice()),
                _ => None,
            });
        let link_broadcast = match (broadcasts.next(), broadcasts.next()) {
            (Some(bytes), None) => bytes.try_into().ok(),
            _ => None,
        };
        Some(Self {
            directed_broadcasts,
            link_broadcast,
        })
    }

    fn matches(&self, message: &NeighbourMessage, address: Ipv4Addr) -> bool {
        // Linux's Ethernet ARP constructor uses the exact multicast mapping
        // or the link's broadcast address. Ownership attributes and custom
        // mappings can identify configured entries even for these addresses.
        let [first, second, third, fourth] = address.octets();
        let expected_address = match message.header.kind {
            RouteType::Multicast if address.is_multicast() => {
                Some([0x01, 0x00, 0x5e, second & 0x7f, third, fourth])
            }
            RouteType::Broadcast
                if !address.is_multicast()
                    && (address.is_broadcast()
                        || first == 0
                        || self.directed_broadcasts.contains(&address)) =>
            {
                self.link_broadcast
            }
            _ => None,
        };
        let Some(expected_address) = expected_address else {
            return false;
        };
        if !message.header.flags.is_empty() {
            return false;
        }
        let mut link_address = None;
        for attribute in &message.attributes {
            match attribute {
                NeighbourAttribute::LinkLayerAddress(bytes) if link_address.is_none() => {
                    link_address = Some(bytes.as_slice());
                }
                NeighbourAttribute::Destination(_)
                | NeighbourAttribute::CacheInfo(_)
                | NeighbourAttribute::Probes(_) => (),
                _ => return false,
            }
        }
        link_address == Some(&expected_address[..])
    }
}

impl LinuxTransport {
    pub(super) async fn arp_inventory(
        &mut self,
        target: &InterfaceId,
        include_proxy: bool,
        directed_broadcasts: &BTreeSet<Ipv4Addr>,
    ) -> Result<ArpInventory, BackendError> {
        if self.namespace != target.namespace {
            return Err(BackendError::new(
                BackendErrorKind::StaleState,
                "The ARP inventory is bound to a different network namespace",
            ));
        }
        let derivation = if include_proxy {
            let link = self.observe_target_link(target).await?;
            NoarpDerivation::from_link(&link.message, directed_broadcasts)
        } else {
            None
        };
        let neighbors = self.arp_dump(target, false, derivation.as_ref()).await?;
        let proxy = if include_proxy {
            Some(
                self.arp_dump(target, true, None)
                    .await?
                    .into_iter()
                    .map(|entry| entry.address)
                    .collect(),
            )
        } else {
            None
        };
        Ok(ArpInventory { neighbors, proxy })
    }

    async fn arp_dump(
        &mut self,
        target: &InterfaceId,
        proxy: bool,
        derivation: Option<&NoarpDerivation<'_>>,
    ) -> Result<Vec<ArpEntry>, BackendError> {
        let mut request = NeighbourMessage::default();
        request.header.family = AddressFamily::Inet;
        if proxy {
            request.header.flags = NeighbourFlags::Proxy;
        }
        request
            .attributes
            .push(NeighbourAttribute::IfIndex(target.index));
        let packets = self
            .request(
                RouteNetlinkMessage::GetNeighbour(request),
                Exchange::Dump,
                0,
            )
            .await?;
        let mut entries = Vec::new();
        for packet in packets {
            if packet.kind != RTM_NEWNEIGH {
                return Err(incomplete_arp(target, "unexpected message type"));
            }
            let message = NeighbourMessage::parse(&packet.body)
                .map_err(|error| incomplete_arp(target, error))?;
            if let Some(entry) = arp_entry(&message, target, proxy, derivation)? {
                entries.push(entry);
            }
        }
        Ok(entries)
    }
}

fn incomplete_arp(target: &InterfaceId, cause: impl std::fmt::Display) -> BackendError {
    BackendError::new(
        BackendErrorKind::QueryFailed,
        format!(
            "The ARP inventory for {} is incomplete ({cause})",
            target.name
        ),
    )
}

fn arp_entry(
    message: &NeighbourMessage,
    target: &InterfaceId,
    proxy: bool,
    derivation: Option<&NoarpDerivation<'_>>,
) -> Result<Option<ArpEntry>, BackendError> {
    let header = &message.header;
    if header.family != AddressFamily::Inet || header.flags.contains(NeighbourFlags::Proxy) != proxy
    {
        return Err(incomplete_arp(
            target,
            "unexpected address family or proxy flag",
        ));
    }
    // The header is the observed ifindex. Older kernels may ignore the dump
    // filter. Proxy entries without a device survive a flush of this device.
    if header.ifindex != target.index {
        return Ok(None);
    }
    let mut destinations = message
        .attributes
        .iter()
        .filter_map(|attribute| match attribute {
            NeighbourAttribute::Destination(address) => Some(address),
            _ => None,
        });
    let (Some(NeighbourAddress::Inet(address)), None) = (destinations.next(), destinations.next())
    else {
        return Err(incomplete_arp(
            target,
            "missing or ambiguous IPv4 destination",
        ));
    };
    let statically_valid = matches!(
        header.state,
        NeighbourState::Noarp | NeighbourState::Permanent
    );
    // A non-permanent entry can still be maintained by a user-space owner.
    // Keep entries with ownership flags or an explicit protocol out of cache
    // cleanup. Unknown states and flags also prevent classifying them as learned.
    let derived_noarp = header.state == NeighbourState::Noarp
        && derivation.is_some_and(|observation| observation.matches(message, *address));
    let protected = (statically_valid && !derived_noarp)
        || matches!(header.state, NeighbourState::Other(_))
        || !header.flags.is_empty()
        || message.attributes.iter().any(|attribute| match attribute {
            NeighbourAttribute::Protocol(_) => true,
            NeighbourAttribute::ExtFlags(flags) => !flags.is_empty(),
            _ => false,
        });
    Ok(Some(ArpEntry {
        address: *address,
        protected,
        statically_valid,
    }))
}

impl ArpInventory {
    pub(super) fn has_proxy_inventory(&self) -> bool {
        self.proxy.is_some()
    }

    pub(super) fn check(
        &mut self,
        target: &InterfaceId,
        effect: ArpEffect,
    ) -> Result<ArpCheck, BackendError> {
        let message = match effect {
            ArpEffect::Broadcast(address) => {
                // arp_invalidate(force=false) preserves valid entries. An
                // entry with an aging state can become invalid before the add.
                if self.neighbors.iter().any(|entry| {
                    entry.address == address && entry.protected && !entry.statically_valid
                }) {
                    return Err(BackendError::new(
                        BackendErrorKind::UnsupportedOperation,
                        format!(
                            "Adding the address on {} could invalidate the configured ARP entry for broadcast destination {address}",
                            target.name,
                        ),
                    ));
                }
                format!(
                    "Linux can invalidate the unresolved ARP cache entry for {address} on {} when it becomes a subnet broadcast",
                    target.name,
                )
            }
            ArpEffect::Flush => {
                let proxy = self
                    .proxy
                    .as_ref()
                    .ok_or_else(|| incomplete_arp(target, "missing proxy entries"))?;
                let mut protected: Vec<_> = self
                    .neighbors
                    .iter()
                    .filter(|entry| entry.protected)
                    .map(|entry| (entry.address, "neighbor"))
                    .chain(proxy.iter().map(|address| (*address, "proxy")))
                    .collect();
                if !protected.is_empty() {
                    protected.sort_unstable();
                    let entries = protected
                        .iter()
                        .map(|(address, kind)| format!("{kind} {address}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(BackendError::new(
                        BackendErrorKind::UnsupportedOperation,
                        format!(
                            "Removing the last IPv4 address on {} could delete configured ARP entries ({entries})",
                            target.name,
                        ),
                    ));
                }
                // Project the certain flush only after checking configured entries.
                self.neighbors.clear();
                format!(
                    "When the last IPv4 address on {} is removed, Linux flushes its ARP cache and discards pending proxy ARP packets in its network namespace",
                    target.name,
                )
            }
        };
        Ok(ArpCheck {
            diagnostics: vec![diagnostic(Some(target.clone()), "ipv4.arp", message)],
        })
    }
}

#[cfg(test)]
mod tests {
    use netfyr_state::plan::NamespaceId;
    use rtnetlink::packet_route::neighbour::NeighbourExtFlags;
    use rtnetlink::packet_route::route::RouteProtocol;

    use super::*;

    fn target() -> InterfaceId {
        InterfaceId {
            namespace: NamespaceId {
                device: 1,
                inode: 2,
            },
            index: 3,
            generation: 4,
            name: "lan".into(),
            device_type: "ethernet".into(),
            mac: None,
        }
    }

    fn entry(address: Ipv4Addr, state: NeighbourState) -> NeighbourMessage {
        let mut message = NeighbourMessage::default();
        message.header.family = AddressFamily::Inet;
        message.header.ifindex = target().index;
        message.header.state = state;
        message
            .attributes
            .push(NeighbourAttribute::Destination(NeighbourAddress::Inet(
                address,
            )));
        message
    }

    fn noarp(address: Ipv4Addr, kind: RouteType, link_address: [u8; 6]) -> NeighbourMessage {
        let mut message = entry(address, NeighbourState::Noarp);
        message.header.kind = kind;
        message
            .attributes
            .push(NeighbourAttribute::LinkLayerAddress(link_address.to_vec()));
        message
    }

    fn ethernet(broadcast: [u8; 6]) -> LinkMessage {
        let mut link = LinkMessage::default();
        link.header.link_layer_type = LinkLayerType::Ether;
        link.attributes
            .push(LinkAttribute::Broadcast(broadcast.to_vec()));
        link
    }

    #[test]
    fn last_address_removal_protects_configured_and_proxy_entries() {
        let target = target();
        let address = Ipv4Addr::new(192, 0, 2, 2);
        let proxy = Ipv4Addr::new(192, 0, 2, 3);
        let permanent = entry(address, NeighbourState::Permanent);
        let mut inventory = ArpInventory {
            neighbors: vec![
                arp_entry(&permanent, &target, false, None)
                    .unwrap()
                    .unwrap(),
            ],
            proxy: Some(vec![proxy]),
        };
        let error = inventory.check(&target, ArpEffect::Flush).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
        assert!(error.message.contains("neighbor 192.0.2.2"));
        assert!(error.message.contains("proxy 192.0.2.3"));
        assert_eq!(inventory.neighbors.len(), 1);
    }

    #[test]
    fn last_address_removal_accepts_canonical_ethernet_multicast_and_broadcast_cache() {
        let target = target();
        let directed = Ipv4Addr::new(192, 0, 2, 255);
        let broadcasts = BTreeSet::from([directed]);
        let link_broadcast = [0xff, 0xff, 0xff, 0xff, 0xff, 0xfe];
        let link = ethernet(link_broadcast);
        let derivation = NoarpDerivation::from_link(&link, &broadcasts).unwrap();
        let multicast = noarp(
            Ipv4Addr::new(239, 129, 2, 3),
            RouteType::Multicast,
            [0x01, 0x00, 0x5e, 0x01, 0x02, 0x03],
        );
        let limited = noarp(Ipv4Addr::BROADCAST, RouteType::Broadcast, link_broadcast);
        let directed = noarp(directed, RouteType::Broadcast, link_broadcast);
        let neighbors = [&multicast, &limited, &directed]
            .into_iter()
            .map(|message| {
                arp_entry(message, &target, false, Some(&derivation))
                    .unwrap()
                    .unwrap()
            })
            .collect();
        let mut inventory = ArpInventory {
            neighbors,
            proxy: Some(Vec::new()),
        };
        assert!(inventory.check(&target, ArpEffect::Flush).is_ok());
        assert!(inventory.neighbors.is_empty());
    }

    #[test]
    fn noarp_with_custom_mapping_or_evidence_of_ownership_stays_protected() {
        let target = target();
        let directed = Ipv4Addr::new(192, 0, 2, 255);
        let broadcasts = BTreeSet::from([directed]);
        let link_broadcast = [0xff; 6];
        let mut link = ethernet(link_broadcast);
        let derivation = NoarpDerivation::from_link(&link, &broadcasts).unwrap();
        let mut tagged = noarp(directed, RouteType::Broadcast, link_broadcast);
        tagged
            .attributes
            .push(NeighbourAttribute::Protocol(RouteProtocol::Static));
        let mut managed = noarp(directed, RouteType::Broadcast, link_broadcast);
        managed
            .attributes
            .push(NeighbourAttribute::ExtFlags(NeighbourExtFlags::Managed));
        let mut external = noarp(directed, RouteType::Broadcast, link_broadcast);
        external.header.flags.insert(NeighbourFlags::ExtLearned);
        for entry in [
            noarp(directed, RouteType::Broadcast, [0x02, 0, 0, 0, 0, 1]),
            noarp(directed, RouteType::Unicast, link_broadcast),
            noarp(
                Ipv4Addr::new(198, 51, 100, 255),
                RouteType::Broadcast,
                link_broadcast,
            ),
            tagged,
            managed,
            external,
        ] {
            assert!(
                arp_entry(&entry, &target, false, Some(&derivation))
                    .unwrap()
                    .unwrap()
                    .protected
            );
        }
        link.header.flags.insert(LinkFlags::Noarp);
        assert!(NoarpDerivation::from_link(&link, &broadcasts).is_none());
    }

    #[test]
    fn flush_projects_cache_removal_and_requires_a_proxy_dump() {
        let target = target();
        let address = Ipv4Addr::new(192, 0, 2, 2);
        let learned = entry(address, NeighbourState::Reachable);
        let mut inventory = ArpInventory {
            neighbors: vec![arp_entry(&learned, &target, false, None).unwrap().unwrap()],
            proxy: None,
        };
        let error = inventory.check(&target, ArpEffect::Flush).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::QueryFailed);
        assert_eq!(inventory.neighbors.len(), 1);
        inventory.proxy = Some(Vec::new());
        let first = inventory.check(&target, ArpEffect::Flush).unwrap();
        assert!(inventory.neighbors.is_empty());
        assert_eq!(first, inventory.check(&target, ArpEffect::Flush).unwrap());
        assert_eq!(first.diagnostics[0].field.as_deref(), Some("ipv4.arp"));
    }

    #[test]
    fn broadcast_preserves_static_entries_and_protects_aging_managed_entries() {
        let target = target();
        let address = Ipv4Addr::new(192, 0, 2, 255);
        let mut managed = entry(address, NeighbourState::None);
        managed
            .attributes
            .push(NeighbourAttribute::ExtFlags(NeighbourExtFlags::Managed));
        let mut inventory = ArpInventory {
            neighbors: vec![arp_entry(&managed, &target, false, None).unwrap().unwrap()],
            proxy: None,
        };
        let effect = ArpEffect::Broadcast(address);
        let error = inventory.check(&target, effect).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
        managed.header.state = NeighbourState::Reachable;
        inventory.neighbors[0] = arp_entry(&managed, &target, false, None).unwrap().unwrap();
        let error = inventory.check(&target, effect).unwrap_err();
        assert_eq!(error.kind, BackendErrorKind::UnsupportedOperation);
        managed.header.state = NeighbourState::Permanent;
        inventory.neighbors[0] = arp_entry(&managed, &target, false, None).unwrap().unwrap();
        assert!(inventory.check(&target, effect).is_ok());
        managed.header.state = NeighbourState::None;
        managed.attributes.pop();
        inventory.neighbors[0] = arp_entry(&managed, &target, false, None).unwrap().unwrap();
        assert!(inventory.check(&target, effect).is_ok());
        assert_eq!(inventory.neighbors.len(), 1);
    }

    #[test]
    fn only_device_bound_proxies_are_affected_and_malformed_records_fail() {
        let target = target();
        let address = Ipv4Addr::new(192, 0, 2, 4);
        let mut proxy = entry(address, NeighbourState::None);
        proxy.header.flags.insert(NeighbourFlags::Proxy);
        proxy.header.ifindex = 0;
        assert!(arp_entry(&proxy, &target, true, None).unwrap().is_none());
        proxy.header.ifindex = target.index;
        assert_eq!(
            arp_entry(&proxy, &target, true, None)
                .unwrap()
                .unwrap()
                .address,
            address
        );
        assert!(arp_entry(&proxy, &target, false, None).is_err());
        proxy.attributes.clear();
        assert!(arp_entry(&proxy, &target, true, None).is_err());
    }
}
