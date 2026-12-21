mod fib;
mod neighbors;

use std::collections::BTreeSet;

use libc::{
    IFA_F_DEPRECATED, IFA_F_MCAUTOJOIN, IFA_F_NOPREFIXROUTE, IFA_F_PERMANENT, IFA_F_SECONDARY,
};
use netfyr_state::plan::Operation;

use super::*;
use fib::{GeneratedRoute, Ipv4Route, Kind, can_revive_with_address, uses_output};
use neighbors::{ArpEffect, ArpInventory};

#[derive(Clone)]
pub(crate) struct Ipv4Projection {
    sources: Vec<RouteSource>,
    routes: Vec<RouteMessage>,
    arp: Option<ArpInventory>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Ipv4Check {
    pub(crate) diagnostics: Vec<Diagnostic>,
    fib: Option<FibCheck>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FibCheck {
    before: Vec<GeneratedRoute>,
    after: Vec<GeneratedRoute>,
}

pub(crate) struct ExpectedIpv4Routes(Vec<GeneratedRoute>);

#[derive(PartialEq, Eq)]
pub(crate) struct Ipv4Precondition {
    diagnostics: Vec<Diagnostic>,
    changes: Option<RouteChanges>,
}

#[derive(PartialEq, Eq)]
struct RouteChanges {
    removed: Vec<GeneratedRoute>,
    added: Vec<GeneratedRoute>,
}

impl Ipv4Check {
    pub(crate) fn before_routes(&self) -> Option<ExpectedIpv4Routes> {
        self.fib
            .as_ref()
            .map(|fib| ExpectedIpv4Routes(fib.before.clone()))
    }

    pub(crate) fn into_after_routes(self) -> Option<ExpectedIpv4Routes> {
        self.fib.map(|fib| ExpectedIpv4Routes(fib.after))
    }

    pub(crate) fn precondition(&self) -> Ipv4Precondition {
        Ipv4Precondition {
            diagnostics: self.diagnostics.clone(),
            changes: self.fib.as_ref().map(RouteChanges::between),
        }
    }

    pub(crate) fn matches_precondition(
        &self,
        expected: &Ipv4Precondition,
        routes: Option<&ExpectedIpv4Routes>,
    ) -> bool {
        self.fib
            .as_ref()
            .is_none_or(|fib| routes.is_some_and(|routes| routes.0 == fib.before))
            && self.precondition() == *expected
    }

    pub(crate) fn withdrawn_broadcasts(&self) -> impl Iterator<Item = Ipv4Addr> + '_ {
        self.fib.iter().flat_map(|fib| {
            fib.before
                .iter()
                .filter(|route| {
                    route.kind == Kind::Broadcast && fib.after.binary_search(route).is_err()
                })
                .map(|route| route.destination)
        })
    }
}

impl RouteChanges {
    fn between(fib: &FibCheck) -> Self {
        let mut before = fib.before.iter().peekable();
        let mut after = fib.after.iter().peekable();
        let mut removed = Vec::new();
        let mut added = Vec::new();
        // Compare the sorted sequences as multisets, including duplicate rows.
        while let (Some(&old), Some(&new)) = (before.peek(), after.peek()) {
            match old.cmp(new) {
                std::cmp::Ordering::Less => removed.extend(before.next().copied()),
                std::cmp::Ordering::Greater => added.extend(after.next().copied()),
                std::cmp::Ordering::Equal => {
                    before.next();
                    after.next();
                }
            }
        }
        removed.extend(before.copied());
        added.extend(after.copied());
        Self { removed, added }
    }
}

#[derive(PartialEq, Eq)]
struct ExpiryEffects {
    diagnostics: Vec<Diagnostic>,
    flush_arp: bool,
}

impl LinuxTransport {
    async fn ipv4_projection(
        &mut self,
        device: &DeviceObservation,
    ) -> Result<Ipv4Projection, BackendError> {
        let sources = device
            .addresses
            .iter()
            .map(|entry| {
                self.address_messages
                    .get(&(
                        device.identity.index,
                        entry.address.ip,
                        entry.address.prefix_len,
                    ))
                    .and_then(|message| RouteSource::from_message(message, &device.identity.name))
                    .ok_or_else(|| {
                        BackendError::new(
                            BackendErrorKind::QueryFailed,
                            format!(
                                "{}: incomplete IPv4 route source observation for {}/{}",
                                device.identity.name, entry.address.ip, entry.address.prefix_len
                            ),
                        )
                    })
                    .map(|mut source| {
                        source.address.address = entry.address.clone();
                        source
                    })
            })
            .collect::<Result<_, _>>()?;
        let routes = self
            .route_inventory(AddressFamily::Inet, &device.identity)
            .await?;
        Ok(Ipv4Projection {
            sources,
            routes,
            arp: None,
        })
    }

    pub(crate) async fn check_partial_ipv4(
        &mut self,
        device: &DeviceObservation,
        operation: &OperationKind,
        remaining: &[Operation],
        projection: Option<&mut Option<Ipv4Projection>>,
        withdrawn_broadcasts: &BTreeSet<Ipv4Addr>,
    ) -> Result<Ipv4Check, BackendError> {
        let target = &device.identity;
        let requested_expiry = match operation {
            OperationKind::AddIpv4(address) | OperationKind::ReplaceIpv4(address) => {
                validate_address(target, address)?;
                (address.lifetimes().0 != u32::MAX).then_some(address)
            }
            _ => None,
        };
        if let OperationKind::ReplaceIpv4(address) = operation {
            // Extending this address indefinitely can change the consequences
            // of another address expiring, for example a finite primary.
            let other_expiry = device.addresses.iter().any(|entry| {
                !entry.address.same_identity(address) && entry.address.lifetimes().0 != u32::MAX
            });
            if requested_expiry.is_none() && !other_expiry {
                if let Some(Some(projection)) = projection {
                    projection.replace(target, address)?;
                }
                return Ok(Ipv4Check::default());
            }
        }
        if self.controlled_links.contains(&target.index) {
            return Err(unsupported(
                target,
                "cannot determine IPv4 route effects for an interface with a controller",
            ));
        }
        let mut fresh = None;
        let projection = projection.unwrap_or(&mut fresh);
        if projection.is_none() {
            *projection = Some(self.ipv4_projection(device).await?);
        }
        let projection = projection.as_mut().expect("initialized projection");
        if requested_expiry.is_some() || projection.expiring_address().is_some() {
            // Keep the immediate projection private until validation has also
            // accounted for the scheduled address removal.
            let mut staged = projection.clone();
            let mut check = self
                .project_ipv4_step(
                    &mut staged,
                    device,
                    operation,
                    remaining,
                    withdrawn_broadcasts,
                )
                .await?;
            if let Some(address) = requested_expiry.or_else(|| staged.expiring_address()) {
                let requested = requested_expiry.is_some();
                let expiry = if requested {
                    staged.expiry_effects(device, address, remaining)
                } else {
                    staged.expiry_at(device, address)
                };
                let add_expiry_context = |error| expiry_error(address, requested, error);
                let mut effects = expiry.map_err(add_expiry_context)?;
                if effects.flush_arp {
                    let mut broadcasts = withdrawn_broadcasts.clone();
                    broadcasts.extend(check.withdrawn_broadcasts());
                    let (_, diagnostics) = self
                        .project_arp(target, &staged, ArpEffect::Flush, &broadcasts)
                        .await
                        .map_err(add_expiry_context)?;
                    effects.diagnostics.extend(diagnostics);
                }
                if requested {
                    check.diagnostics.extend(expiry_timing(target, address));
                }
                check
                    .diagnostics
                    .extend(effects.diagnostics.into_iter().map(|mut diagnostic| {
                        diagnostic.message = format!(
                            "Scheduled expiry of {}/{}. {}",
                            address.ip, address.prefix_len, diagnostic.message
                        );
                        diagnostic
                    }));
            }
            *projection = staged;
            return Ok(check);
        }
        self.project_ipv4_step(
            projection,
            device,
            operation,
            remaining,
            withdrawn_broadcasts,
        )
        .await
    }

    async fn project_ipv4_step(
        &mut self,
        projection: &mut Ipv4Projection,
        device: &DeviceObservation,
        operation: &OperationKind,
        remaining: &[Operation],
        withdrawn_broadcasts: &BTreeSet<Ipv4Addr>,
    ) -> Result<Ipv4Check, BackendError> {
        let target = &device.identity;
        let arp = if let Some(effect) = projection.arp_effect(device, operation) {
            if matches!(effect, ArpEffect::Broadcast(_)) {
                check_broadcast_kernel(target)?;
            }
            Some(
                self.project_arp(target, projection, effect, withdrawn_broadcasts)
                    .await?,
            )
        } else {
            None
        };
        let mut check = projection.step(device, operation, remaining)?;
        if let Some((inventory, diagnostics)) = arp {
            check.diagnostics.extend(diagnostics);
            projection.arp = Some(inventory);
        }
        Ok(check)
    }

    async fn project_arp(
        &mut self,
        target: &InterfaceId,
        projection: &Ipv4Projection,
        effect: ArpEffect,
        withdrawn_broadcasts: &BTreeSet<Ipv4Addr>,
    ) -> Result<(ArpInventory, Vec<Diagnostic>), BackendError> {
        let needs_proxy = matches!(effect, ArpEffect::Flush);
        let mut inventory = match &projection.arp {
            Some(inventory) if !needs_proxy || inventory.has_proxy_inventory() => inventory.clone(),
            _ => {
                let mut broadcasts = projection.broadcast_destinations(target.index);
                // Automatic NOARP rows can outlive a route this request withdrew.
                broadcasts.extend(withdrawn_broadcasts);
                self.arp_inventory(target, needs_proxy, &broadcasts).await?
            }
        };
        let check = inventory.check(target, effect)?;
        Ok((inventory, check.diagnostics))
    }

    pub(crate) async fn verify_partial_ipv4(
        &mut self,
        target: &InterfaceId,
        check: &Ipv4Check,
    ) -> Result<(), BackendError> {
        let Some(fib) = &check.fib else {
            return Ok(());
        };
        let routes = self.route_inventory(AddressFamily::Inet, target).await?;
        if canonical_routes(&routes, target.index) != fib.after {
            return Err(BackendError::new(
                BackendErrorKind::OutcomeUnknown,
                format!(
                    "{}: generated IPv4 routes differ from the planned result",
                    target.name
                ),
            ));
        }
        Ok(())
    }
}

fn validate_address(target: &InterfaceId, address: &Ipv4Address) -> Result<(), BackendError> {
    let (valid, preferred) = address.lifetimes();
    if address.ip.is_unspecified() {
        return Err(unsupported(
            target,
            "Linux does not install 0.0.0.0 as a local address",
        ));
    }
    if valid == u32::MAX && preferred != u32::MAX {
        return Err(unsupported(
            target,
            format!(
                "Linux treats the preferred lifetime of permanent address {}/{} as infinite",
                address.ip, address.prefix_len
            ),
        ));
    }
    Ok(())
}

fn expiry_error(address: &Ipv4Address, requested: bool, mut error: BackendError) -> BackendError {
    let context = if requested {
        "Cannot schedule expiry of"
    } else {
        "Cannot account for expiry of retained address"
    };
    error.message = format!(
        "{context} {}/{}. {}",
        address.ip, address.prefix_len, error.message
    );
    error
}

fn check_broadcast_kernel(target: &InterfaceId) -> Result<(), BackendError> {
    // SAFETY: uname fills the plain utsname structure, including a
    // NUL-terminated release string.
    let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
    if unsafe { libc::uname(&mut uts) } == 0 {
        let release = unsafe { CStr::from_ptr(uts.release.as_ptr()) };
        if release_version(&release.to_string_lossy()).is_some_and(|version| version >= (5, 14)) {
            return Ok(());
        }
    }
    Err(unsupported(
        target,
        "IPv4 additions that generate a subnet broadcast route require Linux 5.14 or later to predict the generated routes",
    ))
}

fn release_version(release: &str) -> Option<(u32, u32)> {
    let mut numbers = release.split(['.', '-']);
    Some((numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?))
}

impl Ipv4Projection {
    fn broadcast_destinations(&self, output: u32) -> BTreeSet<Ipv4Addr> {
        self.routes
            .iter()
            .filter_map(GeneratedRoute::from_message)
            .filter(|route| route.kind == Kind::Broadcast && route.output == output)
            .map(|route| route.destination)
            .collect()
    }

    fn expiring_address(&self) -> Option<&Ipv4Address> {
        self.sources
            .iter()
            .map(|source| &source.address.address)
            .find(|address| address.lifetimes().0 != u32::MAX)
    }

    fn expiry_effects(
        &self,
        device: &DeviceObservation,
        address: &Ipv4Address,
        remaining: &[Operation],
    ) -> Result<ExpiryEffects, BackendError> {
        let effects = self.expiry_at(device, address)?;
        if !remaining.is_empty() {
            let mut staged = self.clone();
            for (index, operation) in remaining.iter().enumerate() {
                if operation.kind.ipv4_address().is_none() {
                    continue;
                }
                staged.step(device, &operation.kind, &remaining[index + 1..])?;
                if effects != staged.expiry_at(device, address)? {
                    return Err(unsupported(
                        &device.identity,
                        "the expiry effects would depend on when the remaining IPv4 operations take effect",
                    ));
                }
            }
        }
        Ok(effects)
    }

    fn expiry_at(
        &self,
        device: &DeviceObservation,
        address: &Ipv4Address,
    ) -> Result<ExpiryEffects, BackendError> {
        let target = &device.identity;
        if let Some(other) = self
            .sources
            .iter()
            .find(|source| !source.is(address) && source.address.address.lifetimes().0 != u32::MAX)
        {
            let address = &other.address.address;
            return Err(unsupported(
                target,
                format!(
                    "expiry of {}/{} could change the route or ARP effects",
                    address.ip, address.prefix_len
                ),
            ));
        }
        let mut scheduled = self.clone();
        let removal = OperationKind::RemoveIpv4(address.clone());
        let check = scheduled.step(device, &removal, &[])?;
        Ok(ExpiryEffects {
            diagnostics: check.diagnostics,
            flush_arp: scheduled.sources.is_empty(),
        })
    }

    fn replace(&mut self, target: &InterfaceId, address: &Ipv4Address) -> Result<(), BackendError> {
        let source = self
            .sources
            .iter_mut()
            .find(|source| source.is(address))
            .ok_or_else(|| missing_route_source(target, address))?;
        // Replacement carries the old route metric and preserves the FIB
        // immediately. A finite lifetime is checked as a scheduled removal.
        source.address.address = address.clone();
        Ok(())
    }

    fn arp_effect(
        &self,
        device: &DeviceObservation,
        operation: &OperationKind,
    ) -> Option<ArpEffect> {
        match operation {
            OperationKind::RemoveIpv4(_) if self.sources.len() == 1 => Some(ArpEffect::Flush),
            OperationKind::AddIpv4(address)
                if device.state.fields.get("enabled") == Some(&Value::Bool(true))
                    && !self
                        .sources
                        .iter()
                        .any(|source| source.address.kernel_group() == address.group()) =>
            {
                let (network, prefix) = address.group()?;
                if network.is_unspecified() {
                    return None;
                }
                network_broadcast(network, prefix).map(ArpEffect::Broadcast)
            }
            _ => None,
        }
    }

    fn step(
        &mut self,
        device: &DeviceObservation,
        operation: &OperationKind,
        remaining: &[Operation],
    ) -> Result<Ipv4Check, BackendError> {
        let target = &device.identity;
        let up = device.state.fields.get("enabled") == Some(&Value::Bool(true));
        // Linux can report a newly generated route as dead when it ignores
        // routes without carrier. Only a later addition can misclassify this
        // route as configured. Reject these sequences before any removal.
        if up
            && device.state.fields.get("carrier") != Some(&Value::Bool(true))
            && matches!(
                operation,
                OperationKind::AddIpv4(_) | OperationKind::RemoveIpv4(_)
            )
            && std::iter::once(operation)
                .chain(
                    remaining
                        .iter()
                        .filter(|next| next.target == *target)
                        .map(|next| &next.kind),
                )
                .filter(|kind| matches!(kind, OperationKind::AddIpv4(_)))
                .nth(1)
                .is_some()
        {
            return Err(unsupported(
                target,
                "cannot predict the IPv4 route flags for a sequence of address changes when carrier is down or unavailable",
            ));
        }
        let before = canonical_routes(&self.routes, target.index);
        let (address, adding) = match operation {
            OperationKind::AddIpv4(address) => {
                self.add(target, address, up)?;
                (address, true)
            }
            OperationKind::RemoveIpv4(address) => {
                self.remove(target, address, up, remaining)?;
                (address, false)
            }
            OperationKind::ReplaceIpv4(address) => {
                self.replace(target, address)?;
                return Ok(Ipv4Check::default());
            }
            _ => return Ok(Ipv4Check::default()),
        };
        let after = canonical_routes(&self.routes, target.index);
        let mut diagnostics = if adding {
            effects(target, address, "Adding", "installs", &before, &after)
        } else {
            effects(target, address, "Removing", "withdraws", &after, &before)
        };
        if !adding {
            diagnostics.push(diagnostic(
                Some(target.clone()),
                "ipv4.connections",
                format!("Removing {}/{} can cause Linux to discard masqueraded connections matching this interface and address", address.ip, address.prefix_len),
            ));
        }
        Ok(Ipv4Check {
            diagnostics,
            fib: Some(FibCheck { before, after }),
        })
    }

    fn add(
        &mut self,
        target: &InterfaceId,
        address: &Ipv4Address,
        up: bool,
    ) -> Result<(), BackendError> {
        if let Some(route) = self
            .routes
            .iter()
            .find(|route| up && can_revive_with_address(route, target.index))
        {
            return Err(configured_route_error(
                target, address, route, "Adding", "activate",
            ));
        }
        let source = RouteSource::new_address(address, &self.sources, target)?;
        let mut added = Vec::new();
        for entry in source.generated_routes(target, up, &self.sources)? {
            if let Some(existing) = self
                .routes
                .iter()
                .find(|route| GeneratedRoute::from_message(route) == Some(entry))
            {
                // An equal kernel-protocol route can have been configured by
                // userspace. Do not let a new address claim it for deletion.
                let mut associated = false;
                for source in &self.sources {
                    if source
                        .generated_routes(target, up, &self.sources)?
                        .contains(&entry)
                    {
                        associated = true;
                        break;
                    }
                }
                if !associated {
                    return Err(configured_route_error(
                        target,
                        address,
                        existing,
                        "Adding",
                        "associate the address with",
                    ));
                }
                continue;
            }
            if entry.kind != Kind::Local || entry.destination != entry.preferred_source {
                verify_preferred_source(target, entry, self.routes.iter().chain(&added))?;
            }
            added.push(entry.message());
        }
        self.routes.extend(added);
        self.sources.push(source);
        Ok(())
    }

    fn remove(
        &mut self,
        target: &InterfaceId,
        address: &Ipv4Address,
        up: bool,
        remaining: &[Operation],
    ) -> Result<(), BackendError> {
        let Some(index) = self.sources.iter().position(|source| source.is(address)) else {
            return Err(missing_route_source(target, address));
        };
        let source = &self.sources[index];
        if source.primary()
            && self.sources.iter().any(|other| {
                !other.primary() && other.address.kernel_group() == source.address.kernel_group()
            })
        {
            return Err(unsupported(
                target,
                format!(
                    "removing primary {}/{} could remove or promote a remaining secondary address; remove secondaries first",
                    address.ip, address.prefix_len
                ),
            ));
        }
        if source.address.flags & IFA_F_MCAUTOJOIN != 0 {
            return Err(unsupported(
                target,
                format!(
                    "removing {}/{} could change its multicast membership",
                    address.ip, address.prefix_len
                ),
            ));
        }
        verify_rebuild(target, source, remaining)?;
        let generated = source.generated_routes(target, up, &self.sources)?;
        let mut surviving = self.sources.clone();
        let removed = surviving.remove(index);
        let mut deleted = BTreeSet::new();
        for probe in removed.delete_probes(target, &surviving)? {
            let mut matching =
                self.routes.iter().enumerate().filter(|(index, route)| {
                    !deleted.contains(index) && probe.matches_delete(route)
                });
            let Some((index, route)) = matching.next() else {
                continue;
            };
            let known_generated =
                GeneratedRoute::from_message(route).is_some_and(|entry| generated.contains(&entry));
            if !known_generated || matching.next().is_some() {
                return Err(configured_route_error(
                    target, address, route, "Removing", "delete",
                ));
            }
            deleted.insert(index);
        }
        let remaining_routes = self
            .routes
            .iter()
            .enumerate()
            .filter(|(index, _)| !deleted.contains(index))
            .map(|(_, route)| route);
        let local = GeneratedRoute {
            kind: Kind::Local,
            destination: address.ip,
            prefix_len: 32,
            metric: 0,
            preferred_source: address.ip,
            output: target.index,
        };
        let local_retained =
            verify_preferred_source(target, local, remaining_routes.clone()).is_ok();
        let last_address = surviving.is_empty();
        // The kernel can flush entries using the removed preferred source or
        // disable nexthops when the interface loses its last address.
        for route in remaining_routes {
            let preferred_source = Ipv4Route::new(route).preferred_source;
            if !local_retained && preferred_source == Some(address.ip)
                || last_address && uses_output(route, target.index)
            {
                return Err(configured_route_error(
                    target,
                    address,
                    route,
                    "Removing",
                    "delete or change",
                ));
            }
        }
        let mut index = 0;
        self.routes.retain(|_| {
            let keep = !deleted.contains(&index);
            index += 1;
            keep
        });
        self.sources = surviving;
        Ok(())
    }
}

fn expiry_timing(target: &InterfaceId, address: &Ipv4Address) -> Vec<Diagnostic> {
    let (valid, preferred) = address.lifetimes();
    let mut diagnostics = vec![diagnostic(
        Some(target.clone()),
        "ipv4.addresses",
        format!(
            "Linux removes {}/{} when its {valid}-second valid lifetime expires",
            address.ip, address.prefix_len
        ),
    )];
    if preferred < valid {
        let when = if preferred == 0 {
            "as soon as it is configured".to_owned()
        } else {
            format!("when its {preferred}-second preferred lifetime expires")
        };
        diagnostics.push(diagnostic(
            Some(target.clone()),
            "ipv4.addresses",
            format!(
                "Linux deprecates {}/{} {when}",
                address.ip, address.prefix_len
            ),
        ));
    }
    diagnostics
}

fn verify_rebuild(
    target: &InterfaceId,
    source: &RouteSource,
    remaining: &[Operation],
) -> Result<(), BackendError> {
    let rebuilt_flags = IFA_F_SECONDARY | IFA_F_DEPRECATED | IFA_F_PERMANENT;
    let lost_attribute = source
        .omitted_rebuild_attribute
        .or_else(|| source.address.peer.is_some().then_some("peer address"))
        .or_else(|| (source.address.scope != 0).then_some("scope"))
        .or_else(|| (source.address.flags & !rebuilt_flags != 0).then_some("address flags"));
    let Some(attribute) = lost_attribute else {
        return Ok(());
    };
    if remaining.iter().any(|operation| {
        operation.target == *target
            && matches!(&operation.kind, OperationKind::AddIpv4(addr) if source.is(addr))
    }) {
        let address = &source.address.address;
        return Err(unsupported(
            target,
            format!(
                "rebuilding {}/{} would discard its {attribute}",
                address.ip, address.prefix_len
            ),
        ));
    }
    Ok(())
}

fn verify_preferred_source<'a>(
    target: &InterfaceId,
    route: GeneratedRoute,
    fib: impl Iterator<Item = &'a RouteMessage>,
) -> Result<(), BackendError> {
    let primary = GeneratedRoute {
        kind: Kind::Local,
        destination: route.preferred_source,
        prefix_len: 32,
        metric: 0,
        ..route
    };
    let mut local = false;
    let mut nonlocal = false;
    for row in fib.filter(|row| primary.matches_destination(row)) {
        if GeneratedRoute::from_message(row) == Some(primary) {
            local = true;
        } else if row.header.kind != rtnetlink::packet_route::route::RouteType::Local {
            nonlocal = true;
        }
    }
    let ip = route.preferred_source;
    if !local || nonlocal || ip.is_multicast() || ip.is_broadcast() || ip.is_unspecified() {
        return Err(unsupported(
            target,
            format!(
                "cannot verify that preferred source {ip} resolves as local when creating the IPv4 {} route {}/{}",
                route.kind, route.destination, route.prefix_len
            ),
        ));
    }
    Ok(())
}

#[derive(Clone)]
struct RouteSource {
    address: AddressObservation,
    omitted_rebuild_attribute: Option<&'static str>,
}

impl RouteSource {
    fn from_message(message: &AddressMessage, interface_name: &str) -> Option<Self> {
        Some(Self {
            address: parse_address(message).ok()?,
            omitted_rebuild_attribute: message
                .attributes
                .iter()
                .find_map(|attribute| omitted_rebuild_attribute(attribute, interface_name)),
        })
    }

    fn new_address(
        address: &Ipv4Address,
        existing: &[Self],
        target: &InterfaceId,
    ) -> Result<Self, BackendError> {
        let primary = existing
            .iter()
            .find(|source| source.primary() && source.address.kernel_group() == address.group());
        if primary.is_some_and(|source| source.address.scope != 0) {
            return Err(unsupported(
                target,
                format!(
                    "adding {}/{} would put addresses with different scopes in the same prefix group",
                    address.ip, address.prefix_len
                ),
            ));
        }
        Ok(Self {
            address: AddressObservation {
                address: address.clone(),
                flags: if primary.is_some() {
                    IFA_F_SECONDARY
                } else {
                    0
                },
                scope: 0,
                peer: None,
                broadcast: Ipv4Addr::UNSPECIFIED,
                prefix_metric: 0,
            },
            omitted_rebuild_attribute: None,
        })
    }

    fn is(&self, address: &Ipv4Address) -> bool {
        self.address.address.same_identity(address)
    }

    fn primary(&self) -> bool {
        self.address.flags & IFA_F_SECONDARY == 0
    }

    fn preferred_source(
        &self,
        target: &InterfaceId,
        sources: &[Self],
    ) -> Result<Ipv4Addr, BackendError> {
        if self.primary() {
            return Ok(self.address.address.ip);
        }
        sources
            .iter()
            .find(|other| {
                other.primary() && self.address.kernel_group() == other.address.kernel_group()
            })
            .map(|other| other.address.address.ip)
            .ok_or_else(|| {
                unsupported(
                    target,
                    format!(
                        "cannot determine the primary address for secondary {}/{}",
                        self.address.address.ip, self.address.address.prefix_len
                    ),
                )
            })
    }

    fn subnet(&self) -> Option<(Ipv4Addr, u8)> {
        self.address.kernel_group().filter(|(network, prefix)| {
            self.primary()
                && !network.is_unspecified()
                && (*network != self.address.address.ip || *prefix < 32)
        })
    }

    fn generated_routes(
        &self,
        target: &InterfaceId,
        up: bool,
        sources: &[Self],
    ) -> Result<Vec<GeneratedRoute>, BackendError> {
        let route = GeneratedRoute {
            kind: Kind::Local,
            destination: self.address.address.ip,
            prefix_len: 32,
            metric: 0,
            preferred_source: self.preferred_source(target, sources)?,
            output: target.index,
        };
        let mut routes = vec![route];
        if !up {
            return Ok(routes);
        }
        let broadcast = self.address.broadcast;
        if !broadcast.is_unspecified() && !broadcast.is_broadcast() {
            routes.push(route.broadcast(broadcast));
        }
        if let Some((network, prefix)) = self.subnet() {
            if self.address.flags & IFA_F_NOPREFIXROUTE == 0 {
                routes.push(route.unicast(network, prefix, self.address.prefix_metric));
            }
            if let Some(destination) = network_broadcast(network, prefix) {
                routes.push(route.broadcast(destination));
            }
        }
        Ok(routes)
    }

    fn delete_probes(
        &self,
        target: &InterfaceId,
        surviving: &[Self],
    ) -> Result<Vec<GeneratedRoute>, BackendError> {
        let route = GeneratedRoute {
            kind: Kind::Local,
            destination: self.address.address.ip,
            prefix_len: 32,
            metric: 0,
            preferred_source: self.preferred_source(target, surviving)?,
            output: target.index,
        };
        let mut probes = Vec::new();
        let mut broadcasts = vec![self.address.broadcast];
        if let Some((network, prefix)) = self.subnet() {
            if self.address.flags & IFA_F_NOPREFIXROUTE == 0 {
                probes.push(route.unicast(network, prefix, 0));
            }
            if let Some(broadcast) = network_broadcast(network, prefix) {
                // Linux also probes the legacy all-zero subnet broadcast.
                broadcasts.extend([broadcast, network]);
            }
        }
        let mut preserve_local = false;
        for source in surviving {
            if source.preferred_source(target, surviving)? != route.preferred_source {
                continue;
            }
            preserve_local |= source.address.address.ip == route.destination;
            broadcasts.retain(|destination| !source.protects_broadcast(*destination));
        }
        probes.extend(
            broadcasts
                .into_iter()
                .map(|destination| route.broadcast(destination)),
        );
        if !preserve_local {
            probes.push(route);
        }
        Ok(probes)
    }

    fn protects_broadcast(&self, destination: Ipv4Addr) -> bool {
        self.address.broadcast == destination
            || self.subnet().is_some_and(|(network, prefix)| {
                prefix < 31
                    && (network == destination
                        || network_broadcast(network, prefix) == Some(destination))
            })
    }
}

impl GeneratedRoute {
    fn broadcast(self, destination: Ipv4Addr) -> Self {
        Self {
            kind: Kind::Broadcast,
            destination,
            ..self
        }
    }

    fn unicast(self, destination: Ipv4Addr, prefix_len: u8, metric: u32) -> Self {
        Self {
            kind: Kind::Unicast,
            destination,
            prefix_len,
            metric,
            ..self
        }
    }
}

fn omitted_rebuild_attribute(
    attribute: &AddressAttribute,
    interface_name: &str,
) -> Option<&'static str> {
    match attribute {
        AddressAttribute::Broadcast(ip) if !ip.is_unspecified() => Some("broadcast address"),
        AddressAttribute::Label(label) if label != interface_name => Some("address label"),
        AddressAttribute::RoutePriority(metric) if *metric != 0 => Some("prefix route metric"),
        AddressAttribute::Protocol(protocol) if u8::from(*protocol) != 0 => {
            Some("address protocol")
        }
        AddressAttribute::Address(_)
        | AddressAttribute::Local(_)
        | AddressAttribute::CacheInfo(_)
        | AddressAttribute::Flags(_)
        | AddressAttribute::Broadcast(_)
        | AddressAttribute::Label(_)
        | AddressAttribute::RoutePriority(_)
        | AddressAttribute::Protocol(_) => None,
        _ => Some("unrecognized address attribute"),
    }
}

fn canonical_routes(routes: &[RouteMessage], output: u32) -> Vec<GeneratedRoute> {
    let mut canonical = routes
        .iter()
        .filter_map(GeneratedRoute::from_message)
        .filter(|route| route.output == output)
        .collect::<Vec<_>>();
    canonical.sort_unstable();
    canonical
}

fn effects(
    target: &InterfaceId,
    address: &Ipv4Address,
    operation: &str,
    result: &str,
    unchanged: &[GeneratedRoute],
    changed: &[GeneratedRoute],
) -> Vec<Diagnostic> {
    changed
        .iter()
        .filter(|entry| unchanged.binary_search(entry).is_err())
        .map(|entry| Diagnostic {
            target: Some(target.clone()),
            field: Some("ipv4.routes".into()),
            message: format!(
                "{operation} {}/{} {result} the generated IPv4 {} route {}/{} in table {} with metric {} and preferred source {}",
                address.ip,
                address.prefix_len,
                entry.kind,
                entry.destination,
                entry.prefix_len,
                entry.table(),
                entry.metric,
                entry.preferred_source
            ),
        })
        .collect()
}

fn configured_route_error(
    target: &InterfaceId,
    address: &Ipv4Address,
    route: &RouteMessage,
    operation: &str,
    effect: &str,
) -> BackendError {
    let route = Ipv4Route::new(route);
    unsupported(
        target,
        format!(
            "{operation} {}/{} could {effect} configured IPv4 route {}/{} in table {} with metric {}",
            address.ip,
            address.prefix_len,
            route.destination,
            route.prefix_len,
            route.table,
            route.metric
        ),
    )
}

fn unsupported(target: &InterfaceId, message: impl std::fmt::Display) -> BackendError {
    BackendError::new(
        BackendErrorKind::UnsupportedOperation,
        format!("{}: {message}", target.name),
    )
}

fn missing_route_source(target: &InterfaceId, address: &Ipv4Address) -> BackendError {
    BackendError::new(
        BackendErrorKind::StaleState,
        format!(
            "{}: missing projected route source {}/{}",
            target.name, address.ip, address.prefix_len
        ),
    )
}

fn network_broadcast(network: Ipv4Addr, prefix: u8) -> Option<Ipv4Addr> {
    if prefix >= 31 {
        return None;
    }
    let host_mask = u32::MAX.checked_shr(u32::from(prefix)).unwrap_or(0);
    Some(Ipv4Addr::from(u32::from(network) | host_mask))
}

#[cfg(test)]
mod tests;
