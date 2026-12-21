use std::{fmt, net::Ipv4Addr};

use libc::{RT_TABLE_LOCAL, RT_TABLE_MAIN};
use rtnetlink::packet_route::{
    AddressFamily,
    route::{
        RouteAddress, RouteAttribute, RouteFlags, RouteMessage, RouteNextHopFlags, RouteProtocol,
        RouteScope, RouteType,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Local,
    Unicast,
    Broadcast,
}

impl Kind {
    fn route_type(self) -> RouteType {
        match self {
            Self::Local => RouteType::Local,
            Self::Unicast => RouteType::Unicast,
            Self::Broadcast => RouteType::Broadcast,
        }
    }

    fn scope(self) -> RouteScope {
        match self {
            Self::Local => RouteScope::Host,
            Self::Unicast | Self::Broadcast => RouteScope::Link,
        }
    }

    fn table(self) -> u8 {
        match self {
            Self::Unicast => RT_TABLE_MAIN,
            Self::Local | Self::Broadcast => RT_TABLE_LOCAL,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Local => "local",
            Self::Unicast => "unicast",
            Self::Broadcast => "broadcast",
        })
    }
}

/// The fields Linux chooses when creating a route for an IPv4 address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct GeneratedRoute {
    pub(super) kind: Kind,
    pub(super) destination: Ipv4Addr,
    pub(super) prefix_len: u8,
    pub(super) metric: u32,
    pub(super) preferred_source: Ipv4Addr,
    pub(super) output: u32,
}

impl GeneratedRoute {
    pub(super) fn table(&self) -> u32 {
        u32::from(self.kind.table())
    }

    pub(super) fn message(&self) -> RouteMessage {
        let mut message = RouteMessage::default();
        message.header.address_family = AddressFamily::Inet;
        message.header.destination_prefix_length = self.prefix_len;
        message.header.table = self.kind.table();
        message.header.protocol = RouteProtocol::Kernel;
        message.header.kind = self.kind.route_type();
        message.header.scope = self.kind.scope();
        message.attributes = vec![
            RouteAttribute::Destination(RouteAddress::Inet(self.destination)),
            RouteAttribute::PrefSource(RouteAddress::Inet(self.preferred_source)),
            RouteAttribute::Oif(self.output),
        ];
        if self.metric != 0 {
            message
                .attributes
                .push(RouteAttribute::Priority(self.metric));
        }
        message
    }

    /// Recognize the shape of an address-generated route. The caller still
    /// needs to match it to an address observed on the target.
    pub(super) fn from_message(message: &RouteMessage) -> Option<Self> {
        let header = &message.header;
        if header.address_family != AddressFamily::Inet
            || header.source_prefix_length != 0
            || header.tos != 0
            || header.protocol != RouteProtocol::Kernel
            || header.flags.contains(RouteFlags::Cloned)
        {
            return None;
        }
        let kind = match (header.kind, header.scope) {
            (RouteType::Local, RouteScope::Host) => Kind::Local,
            (RouteType::Unicast, RouteScope::Link) => Kind::Unicast,
            (RouteType::Broadcast, RouteScope::Link) => Kind::Broadcast,
            _ => return None,
        };
        let route = Ipv4Route::new(message);
        let mut output = None;
        for attribute in &message.attributes {
            match attribute {
                RouteAttribute::Oif(index) if *index != 0 && output.is_none() => {
                    output = Some(*index);
                }
                RouteAttribute::Destination(RouteAddress::Inet(_))
                | RouteAttribute::PrefSource(RouteAddress::Inet(_))
                | RouteAttribute::Table(_)
                | RouteAttribute::Priority(_)
                | RouteAttribute::CacheInfo(_) => {}
                _ => return None,
            }
        }
        let result = Self {
            kind,
            destination: route.destination,
            prefix_len: route.prefix_len,
            metric: route.metric,
            preferred_source: route.preferred_source?,
            output: output?,
        };
        (route.table == result.table()).then_some(result)
    }

    pub(super) fn matches_destination(&self, route: &RouteMessage) -> bool {
        self.has_destination(route, &Ipv4Route::new(route))
    }

    /// The kernel can match a route with a different metric when deleting
    /// address-generated routes. Check all metrics for collateral effects.
    pub(super) fn matches_delete(&self, route: &RouteMessage) -> bool {
        let row = Ipv4Route::new(route);
        self.has_destination(route, &row)
            && route.header.tos == 0
            && route.header.kind == self.kind.route_type()
            && route.header.scope == self.kind.scope()
            && route.header.protocol == RouteProtocol::Kernel
            && row.preferred_source == Some(self.preferred_source)
            && first_output(route) == Some(self.output)
    }

    fn has_destination(&self, route: &RouteMessage, row: &Ipv4Route) -> bool {
        route.header.address_family == AddressFamily::Inet
            && row.table == self.table()
            && row.destination == self.destination
            && row.prefix_len == self.prefix_len
    }
}

fn first_output(route: &RouteMessage) -> Option<u32> {
    // fib_nh_match compares fc_oif with the first embedded nexthop and
    // rejects routes that use a separate nexthop object.
    if has_nexthop_object(route) {
        return None;
    }
    route
        .attributes
        .iter()
        .find_map(|attribute| match attribute {
            RouteAttribute::Oif(index) => Some(*index),
            RouteAttribute::MultiPath(hops) => hops.first().map(|hop| hop.interface_index),
            _ => None,
        })
}

fn has_nexthop_object(route: &RouteMessage) -> bool {
    route
        .attributes
        .iter()
        .any(|attribute| matches!(attribute, RouteAttribute::NhId(_)))
}

pub(super) struct Ipv4Route {
    pub(super) preferred_source: Option<Ipv4Addr>,
    pub(super) destination: Ipv4Addr,
    pub(super) prefix_len: u8,
    pub(super) table: u32,
    pub(super) metric: u32,
}

impl Ipv4Route {
    pub(super) fn new(route: &RouteMessage) -> Self {
        let mut result = Self {
            preferred_source: None,
            destination: Ipv4Addr::UNSPECIFIED,
            prefix_len: route.header.destination_prefix_length,
            table: u32::from(route.header.table),
            metric: 0,
        };
        for attribute in &route.attributes {
            match attribute {
                RouteAttribute::PrefSource(RouteAddress::Inet(ip)) => {
                    result.preferred_source = Some(*ip);
                }
                RouteAttribute::Destination(RouteAddress::Inet(ip)) => result.destination = *ip,
                RouteAttribute::Table(table) => result.table = *table,
                RouteAttribute::Priority(metric) => result.metric = *metric,
                _ => {}
            }
        }
        result
    }
}

pub(super) fn uses_output(route: &RouteMessage, target: u32) -> bool {
    route.attributes.iter().any(|attribute| match attribute {
        RouteAttribute::Oif(index) => *index == target,
        RouteAttribute::MultiPath(next_hops) => next_hops
            .iter()
            .any(|next_hop| next_hop.interface_index == target),
        // Without observing the nexthop object, its output could be the target.
        RouteAttribute::NhId(_) => true,
        _ => false,
    })
}

pub(super) fn can_revive_with_address(route: &RouteMessage, target: u32) -> bool {
    // fib_sync_up processes only embedded nexthops, even when a nexthop
    // object's compatibility dump includes Oif or MultiPath attributes.
    if route.header.address_family != AddressFamily::Inet || has_nexthop_object(route) {
        return false;
    }
    route.attributes.iter().any(|attribute| match attribute {
        RouteAttribute::Oif(index) => {
            *index == target && route.header.flags.contains(RouteFlags::Dead)
        }
        RouteAttribute::MultiPath(next_hops) => next_hops.iter().any(|hop| {
            hop.interface_index == target && hop.flags.contains(RouteNextHopFlags::Dead)
        }),
        _ => false,
    })
}
