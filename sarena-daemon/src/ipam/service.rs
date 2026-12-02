use std::{collections::HashMap, net::IpAddr, sync::RwLock};

use ipnet::{IpNet, Ipv4Net, Ipv6Net};
use metrics::{counter, describe_counter};
use sarena_api_types_v1::ipam::{ContainerAddressing, HostAddressing, IpamAllocateResponse};
use sarena_infra::route::Route;
use tracing::{debug, info};

use crate::ipam::{Family, IpamError, Res, blacklist::Blacklist, host_scope::HostScopeAllocator};

/// Number of IPAM events, labeled by action (`allocate`, `release`) and family (`ipv4`, `ipv6`).
/// Exported as `ipam_events_total`.
const METRIC_IPAM_EVENTS: &str = "ipam_events";
const METRIC_ALLOCATE: &str = "allocate";
const METRIC_RELEASE: &str = "release";

fn record_ipam_event(action: &'static str, family: Family) {
    counter!(METRIC_IPAM_EVENTS, "action" => action, "family" => family.as_str()).increment(1);
}

/// The allocated IPv4 and IPv6 addresses, each with its owner, and a status line.
pub type DumpResult = (HashMap<String, String>, HashMap<String, String>, String);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocationResult {
    /// The allocated IP.
    pub ip: IpAddr,
}

struct IpamInner {
    ipv4_allocator: Option<HostScopeAllocator>,
    ipv6_allocator: Option<HostScopeAllocator>,
    owner: HashMap<IpAddr, String>,
    blacklist: Blacklist,
}

impl IpamInner {
    fn allocator(&self, family: Family) -> Option<&HostScopeAllocator> {
        match family {
            Family::Ipv4 => self.ipv4_allocator.as_ref(),
            Family::Ipv6 => self.ipv6_allocator.as_ref(),
        }
    }

    fn allocator_or_disabled(&self, family: Family) -> Res<&HostScopeAllocator> {
        self.allocator(family).ok_or(match family {
            Family::Ipv4 => IpamError::Ipv4Disabled,
            Family::Ipv6 => IpamError::Ipv6Disabled,
        })
    }

    /// returns whether an allocator is configured for the family.
    fn is_configured(&self, family: Family) -> bool {
        self.allocator(family).is_some()
    }

    /// returns who blacklisted the IP, if it is blacklisted.
    fn blacklisted_by(&self, ip: IpAddr) -> Option<&str> {
        self.blacklist.owner_of(ip)
    }

    /// blacklists the IP so it is never allocated.
    fn blacklist_ip(&mut self, ip: IpAddr, owner: &str) {
        self.blacklist.add(ip, owner);
    }

    /// blacklists every IP in the network so none of them is ever allocated.
    fn blacklist_ip_net(&mut self, ip_net: IpNet, owner: &str) {
        self.blacklist.add_net(ip_net, owner);
    }

    /// registers a new owner for an IP.
    fn register_ip_owner(&mut self, ip: IpAddr, owner: &str) {
        self.owner.insert(ip, owner.to_string());
    }

    /// returns the owner of an IP or the empty string in case the IP is not registered.
    fn get_ip_owner(&self, ip: IpAddr) -> String {
        self.owner.get(&ip).cloned().unwrap_or_default()
    }

    /// returns all IPs registered to the owner.
    fn ips_of_owner(&self, owner: &str) -> Vec<IpAddr> {
        self.owner
            .iter()
            .filter(|(_, o)| *o == owner)
            .map(|(ip, _)| *ip)
            .collect()
    }

    /// allocates a specific IP from the allocator of its family and registers its owner.
    fn allocate_ip(&mut self, ip: IpAddr, owner: &str) -> Res<IpAddr> {
        let family = Family::of(ip);
        let ip = self.allocator_or_disabled(family)?.allocate(ip)?;
        self.register_ip_owner(ip, owner);
        record_ipam_event(METRIC_ALLOCATE, family);
        Ok(ip)
    }

    /// allocates the next free, non-blacklisted IP of the family and registers its owner.
    /// Blacklisted IPs encountered on the way stay allocated (registered as excluded), so they
    /// are not handed out again.
    fn allocate_next(&mut self, family: Family, owner: &str) -> Res<IpAddr> {
        loop {
            let ip = self.allocator_or_disabled(family)?.allocate_next()?;

            if !self.blacklist.contains(ip) {
                self.register_ip_owner(ip, owner);
                record_ipam_event(METRIC_ALLOCATE, family);
                return Ok(ip);
            }

            self.register_ip_owner(ip, &format!("{owner} (excluded)"));
        }
    }

    /// releases ip from its allocator and returns the previous owner.
    fn release_ip_owner(&mut self, ip: IpAddr) -> Res<String> {
        let family = Family::of(ip);
        self.allocator_or_disabled(family)?.release(ip);

        let owner = self.owner.remove(&ip).unwrap_or_default();
        info!("release ip: {ip}, owner: {owner}");
        record_ipam_event(METRIC_RELEASE, family);

        Ok(owner)
    }

    /// returns the allocated IPs of the family with their owners, plus the allocator status;
    /// `None` if the family is not configured.
    fn dump_family(&self, family: Family) -> Option<(HashMap<String, String>, String)> {
        let allocator = self.allocator(family)?;
        let (ips, status) = allocator.dump();

        let alloc = ips
            .into_iter()
            .map(|ip| (ip.to_string(), self.get_ip_owner(ip)))
            .collect();

        Some((alloc, status))
    }
}

pub struct DefaultIpamService {
    state: RwLock<IpamInner>,
    gateway_ip: IpAddr,
}

impl DefaultIpamService {
    pub fn new(
        gateway_ip: IpAddr,
        ipv4_allocation_range: Option<Ipv4Net>,
        ipv6_allocation_range: Option<Ipv6Net>,
    ) -> Self {
        describe_counter!(
            METRIC_IPAM_EVENTS,
            "Number of IPAM events, labeled by action and address family"
        );

        Self {
            state: RwLock::new(IpamInner {
                ipv4_allocator: ipv4_allocation_range
                    .map(|r| HostScopeAllocator::new(IpNet::V4(r))),
                ipv6_allocator: ipv6_allocation_range
                    .map(|r| HostScopeAllocator::new(IpNet::V6(r))),
                owner: HashMap::new(),
                blacklist: Blacklist::default(),
            }),
            gateway_ip,
        }
    }

    pub fn allocate(
        &self,
        family: Option<String>,
        owner: Option<String>,
    ) -> Res<IpamAllocateResponse> {
        let owner = owner.unwrap_or_default();
        let family = match family.as_deref() {
            Some("ipv4") => Some(Family::Ipv4),
            Some("ipv6") => Some(Family::Ipv6),
            _ => None,
        };

        let (ipv4, ipv6) = self.allocate_next(family, &owner)?;

        let gateway = |family: Family| {
            (Family::of(self.gateway_ip) == family).then(|| self.gateway_ip.to_string())
        };
        let container_addressing = |result: AllocationResult| ContainerAddressing {
            ip: result.ip.to_string(),
            pool: None,
        };

        let response = IpamAllocateResponse {
            host_addressing: HostAddressing {
                ipv4: gateway(Family::Ipv4),
                ipv6: gateway(Family::Ipv6),
            },
            ipv4: ipv4.map(container_addressing),
            ipv6: ipv6.map(container_addressing),
        };

        info!(?response, "allocate ip response");

        Ok(response)
    }

    pub fn allocate_ip(&self, ip: IpAddr, owner: Option<String>) -> Res<AllocationResult> {
        let ip = ip.to_canonical();
        let owner = owner.unwrap_or_default();

        let mut state = self.state.write().expect("ipam state lock poisoned");

        if let Some(blacklisted_by) = state.blacklisted_by(ip) {
            return Err(IpamError::Blacklisted(
                ip.to_string(),
                blacklisted_by.to_string(),
            ));
        }

        let ip = state.allocate_ip(ip, &owner)?;

        info!("allocated specific ip: {ip}, owner: {owner}");

        Ok(AllocationResult { ip })
    }

    /// [`Self::allocate_ip`] for an IP given as a string.
    pub fn allocate_ip_string(&self, ip: &str, owner: Option<String>) -> Res<AllocationResult> {
        let parsed = ip
            .parse::<IpAddr>()
            .map_err(|_| IpamError::InvalidIp(ip.to_string()))?;
        self.allocate_ip(parsed, owner)
    }

    /// releases the IP and returns its previous owner.
    pub fn release(&self, ip: IpAddr) -> Res<String> {
        let mut state = self.state.write().expect("ipam state lock poisoned");
        state.release_ip_owner(ip.to_canonical())
    }

    /// releases the IP `arg`, or, when `arg` is not an IP, all IPs of the owner `arg`. Returns
    /// the last error when a release fails.
    pub fn release_ip_string(&self, arg: &str) -> Res<()> {
        let ips = if let Ok(ip) = arg.parse::<IpAddr>() {
            vec![ip]
        } else {
            let ips = {
                let state = self.state.read().expect("ipam state lock poisoned");
                state.ips_of_owner(arg)
            };
            if ips.is_empty() {
                return Err(IpamError::InvalidIpOrOwner(arg.to_string()));
            }
            ips
        };

        let mut result = Ok(());
        for ip in ips {
            if let Err(err) = self.release(ip) {
                result = Err(err);
            }
        }
        result
    }

    pub fn dump(&self) -> Res<DumpResult> {
        let mut allocv4 = HashMap::new();
        let mut allocv6 = HashMap::new();
        let mut statuses = Vec::new();

        let state = self.state.read().expect("ipam state lock poisoned");

        if let Some((alloc, status)) = state.dump_family(Family::Ipv4) {
            allocv4 = alloc;
            statuses.push(format!("IPv4: {status}"));
        }

        if let Some((alloc, status)) = state.dump_family(Family::Ipv6) {
            allocv6 = alloc;
            statuses.push(format!("IPv6: {status}"));
        }

        let status = if statuses.is_empty() {
            "Not running".to_string()
        } else {
            statuses.join(", ")
        };

        Ok((allocv4, allocv6, status))
    }

    pub fn blacklist_ip(&self, ip: IpAddr, owner: &str) {
        let mut state = self.state.write().expect("ipam state lock poisoned");
        state.blacklist_ip(ip.to_canonical(), owner);
    }

    pub fn blacklist_ip_net(&self, ip_net: IpNet, owner: &str) {
        let mut state = self.state.write().expect("ipam state lock poisoned");
        state.blacklist_ip_net(ip_net, owner);
    }

    /// blacklists the destinations of the node's local IPv4 `routes`, so that no endpoint gets an
    /// IP that collides with them. Skipped: routes via `host_device`, default routes, and
    /// black-hole routes (no source and no gateway). Does nothing when IPv4 is not configured.
    pub fn reserve_local_routes(&self, host_device: &str, routes: &[Route]) {
        let ipv4_configured = {
            let state = self.state.read().expect("ipam state lock poisoned");
            state.is_configured(Family::Ipv4)
        };
        if !ipv4_configured {
            return;
        }

        debug!("Checking local routes for conflicts...");

        for route in routes {
            if !matches!(route.prefix, IpNet::V4(_)) {
                continue;
            }

            if route.device.as_deref() == Some(host_device) {
                debug!(%route, "Ignoring route: points to {host_device}");
                continue;
            }

            // A default route has no destination.
            if route.prefix.prefix_len() == 0 {
                debug!(%route, "Ignoring route: no destination address");
                continue;
            }

            if route.local.is_none() && route.nexthop.is_none() {
                debug!(%route, "Ignoring route: black hole");
                continue;
            }

            info!(route = %route.prefix, "Blacklisting local route as no-alloc");
            self.blacklist_ip_net(route.prefix, &format!("local route: {}", route.prefix));
        }
    }

    fn allocate_next(
        &self,
        family: Option<Family>,
        owner: &str,
    ) -> Res<(Option<AllocationResult>, Option<AllocationResult>)> {
        let want_ipv6 = matches!(family, None | Some(Family::Ipv6));
        let want_ipv4 = matches!(family, None | Some(Family::Ipv4));

        let (ipv4_configured, ipv6_configured) = {
            let state = self.state.read().expect("ipam state lock poisoned");
            (
                state.is_configured(Family::Ipv4),
                state.is_configured(Family::Ipv6),
            )
        };

        let mut ipv6_result = None;
        if want_ipv6 && ipv6_configured {
            ipv6_result = Some(self.allocate_next_family(Family::Ipv6, owner)?);
        }

        let mut ipv4_result = None;
        if want_ipv4 && ipv4_configured {
            ipv4_result = match self.allocate_next_family(Family::Ipv4, owner) {
                Ok(result) => Some(result),
                Err(err) => {
                    if let Some(ipv6_result) = &ipv6_result {
                        let _ = self.release(ipv6_result.ip);
                    }
                    return Err(err);
                }
            };
        }

        Ok((ipv4_result, ipv6_result))
    }

    fn allocate_next_family(&self, family: Family, owner: &str) -> Res<AllocationResult> {
        let mut state = self.state.write().expect("ipam state lock poisoned");
        let ip = state.allocate_next(family, owner)?;
        Ok(AllocationResult { ip })
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;

    use metrics_exporter_prometheus::PrometheusBuilder;

    use super::*;

    const OWNER_A: &str = "pod-a";
    const OWNER_B: &str = "pod-b";
    const OWNER_PRE: &str = "pod-pre";
    const OWNER_RESERVED: &str = "reserved-owner";

    fn cidrv4(s: &str) -> Ipv4Net {
        s.parse().unwrap()
    }

    fn cidrv6(s: &str) -> Ipv6Net {
        s.parse().unwrap()
    }

    fn gateway_ip() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5))
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "matches the API's optional owner parameter"
    )]
    fn owner(s: &str) -> Option<String> {
        Some(s.to_string())
    }

    fn dual_stack() -> DefaultIpamService {
        DefaultIpamService::new(
            gateway_ip(),
            Some(cidrv4("10.0.0.0/29")),
            Some(cidrv6("fd00::/125")),
        )
    }

    fn route(prefix: &str, device: &str, local: Option<&str>, nexthop: Option<&str>) -> Route {
        Route {
            prefix: prefix.parse().unwrap(),
            device: Some(device.to_string()),
            local: local.map(ip),
            nexthop: nexthop.map(ip),
            ..Route::default()
        }
    }

    fn state_with_ipv4(net: &str) -> IpamInner {
        IpamInner {
            ipv4_allocator: Some(HostScopeAllocator::new(IpNet::V4(cidrv4(net)))),
            ipv6_allocator: None,
            owner: HashMap::new(),
            blacklist: Blacklist::default(),
        }
    }

    fn state_none() -> IpamInner {
        IpamInner {
            ipv4_allocator: None,
            ipv6_allocator: None,
            owner: HashMap::new(),
            blacklist: Blacklist::default(),
        }
    }

    // --- IpamInner ---

    #[test]
    fn state_register_then_get_ip_owner() {
        let mut state = state_with_ipv4("10.0.0.0/29");
        state.register_ip_owner(ip("10.0.0.1"), OWNER_A);
        assert_eq!(state.get_ip_owner(ip("10.0.0.1")), OWNER_A);
    }

    #[test]
    fn state_get_ip_owner_unregistered_is_empty() {
        let state = state_with_ipv4("10.0.0.0/29");
        assert_eq!(state.get_ip_owner(ip("10.0.0.1")), "");
    }

    #[test]
    fn state_release_ip_owner_removes_entry_and_returns_previous_owner() {
        let mut state = state_with_ipv4("10.0.0.0/29");
        state.register_ip_owner(ip("10.0.0.1"), OWNER_A);

        assert_eq!(state.release_ip_owner(ip("10.0.0.1")).unwrap(), OWNER_A);
        assert_eq!(state.get_ip_owner(ip("10.0.0.1")), "");
        assert!(state.owner.is_empty());
    }

    #[test]
    fn state_release_ip_owner_unregistered_returns_empty_and_does_not_panic() {
        let mut state = state_with_ipv4("10.0.0.0/29");
        assert_eq!(state.release_ip_owner(ip("10.0.0.1")).unwrap(), "");
    }

    #[test]
    fn state_release_ip_owner_keeps_other_owners() {
        let mut state = state_with_ipv4("10.0.0.0/29");
        state.register_ip_owner(ip("10.0.0.1"), OWNER_A);
        state.register_ip_owner(ip("10.0.0.2"), OWNER_B);

        state.release_ip_owner(ip("10.0.0.1")).unwrap();
        assert_eq!(state.get_ip_owner(ip("10.0.0.2")), OWNER_B);
    }

    #[test]
    fn state_release_ip_owner_returns_disabled_error_when_family_unconfigured() {
        let mut state = state_none();
        assert_eq!(
            state.release_ip_owner(ip("10.0.0.1")),
            Err(IpamError::Ipv4Disabled)
        );
        assert_eq!(
            state.release_ip_owner(ip("fd00::1")),
            Err(IpamError::Ipv6Disabled)
        );
    }

    #[test]
    fn state_release_ip_owner_frees_allocator_and_clears_owner() {
        let mut state = state_with_ipv4("10.0.0.0/29");
        state.allocate_ip(ip("10.0.0.1"), OWNER_A).unwrap();

        state.release_ip_owner(ip("10.0.0.1")).unwrap();

        assert_eq!(state.get_ip_owner(ip("10.0.0.1")), "");
        state.allocate_ip(ip("10.0.0.1"), OWNER_B).unwrap();
    }

    #[test]
    fn state_ips_of_owner() {
        let mut state = state_with_ipv4("10.0.0.0/29");
        state.register_ip_owner(ip("10.0.0.1"), OWNER_A);
        state.register_ip_owner(ip("10.0.0.2"), OWNER_B);
        state.register_ip_owner(ip("10.0.0.3"), OWNER_A);

        let mut ips = state.ips_of_owner(OWNER_A);
        ips.sort();
        assert_eq!(ips, vec![ip("10.0.0.1"), ip("10.0.0.3")]);
        assert_eq!(state.ips_of_owner("unknown"), Vec::<IpAddr>::new());
    }

    // --- allocate (the API entry point) ---

    #[test]
    fn allocate_both_families_when_no_family_requested() {
        let svc = dual_stack();
        let response = svc.allocate(None, owner(OWNER_A)).unwrap();

        let v4 = response.ipv4.unwrap();
        let v6 = response.ipv6.unwrap();
        assert!(cidrv4("10.0.0.0/29").contains(&v4.ip.parse::<std::net::Ipv4Addr>().unwrap()));
        assert!(cidrv6("fd00::/125").contains(&v6.ip.parse::<std::net::Ipv6Addr>().unwrap()));
        assert_eq!(v4.pool, None);
        assert_eq!(v6.pool, None);

        let (allocv4, allocv6, _) = svc.dump().unwrap();
        assert_eq!(allocv4[&v4.ip], OWNER_A);
        assert_eq!(allocv6[&v6.ip], OWNER_A);
    }

    #[test]
    fn allocate_only_the_requested_family() {
        let svc = dual_stack();

        let response = svc.allocate(Some("ipv4".to_string()), None).unwrap();
        assert!(response.ipv4.is_some());
        assert!(response.ipv6.is_none());

        let response = svc.allocate(Some("ipv6".to_string()), None).unwrap();
        assert!(response.ipv4.is_none());
        assert!(response.ipv6.is_some());
    }

    #[test]
    fn allocate_unknown_family_allocates_both_families() {
        let svc = dual_stack();
        let response = svc.allocate(Some("ipx".to_string()), None).unwrap();
        assert!(response.ipv4.is_some());
        assert!(response.ipv6.is_some());
    }

    #[test]
    fn allocate_reports_ipv4_gateway_as_ipv4_host_addressing() {
        let svc = dual_stack();
        let response = svc.allocate(None, None).unwrap();
        assert_eq!(
            response.host_addressing,
            HostAddressing {
                ipv4: Some("10.0.0.5".to_string()),
                ipv6: None,
            }
        );
    }

    #[test]
    fn allocate_reports_ipv6_gateway_as_ipv6_host_addressing() {
        let svc = DefaultIpamService::new(ip("fd00::5"), None, Some(cidrv6("fd00::/125")));
        let response = svc.allocate(None, None).unwrap();
        assert_eq!(
            response.host_addressing,
            HostAddressing {
                ipv4: None,
                ipv6: Some("fd00::5".to_string()),
            }
        );
    }

    #[test]
    fn allocate_fails_when_range_is_full() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.1/32")), None);
        svc.allocate(None, None).unwrap();
        assert_eq!(svc.allocate(None, None), Err(IpamError::RangeFull));
    }

    // --- allocate_ip ---

    #[test]
    fn allocate_ip_specific_address_then_reject_reallocation() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);

        let result = svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_A)).unwrap();
        assert_eq!(result.ip, ip("10.0.0.1"));
        assert_eq!(
            svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_B)),
            Err(IpamError::AlreadyAllocated)
        );
    }

    #[test]
    fn allocate_ip_ipv6_specific_address() {
        let svc = dual_stack();
        let result = svc.allocate_ip(ip("fd00::2"), owner(OWNER_A)).unwrap();
        assert_eq!(result.ip, ip("fd00::2"));
        assert_eq!(svc.dump().unwrap().1["fd00::2"], OWNER_A);
    }

    #[test]
    fn allocate_ip_ipv4_disabled_when_not_configured() {
        let svc = DefaultIpamService::new(gateway_ip(), None, Some(cidrv6("fd00::/125")));
        assert_eq!(
            svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_A)),
            Err(IpamError::Ipv4Disabled)
        );
    }

    #[test]
    fn allocate_ip_ipv6_disabled_when_not_configured() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);
        assert_eq!(
            svc.allocate_ip(ip("fd00::1"), owner(OWNER_A)),
            Err(IpamError::Ipv6Disabled)
        );
    }

    #[test]
    fn allocate_ip_string_rejects_invalid_addresses() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);
        assert_eq!(
            svc.allocate_ip_string("not-an-ip", owner(OWNER_A)),
            Err(IpamError::InvalidIp("not-an-ip".to_string()))
        );
        let result = svc.allocate_ip_string("10.0.0.2", owner(OWNER_A)).unwrap();
        assert_eq!(result.ip, ip("10.0.0.2"));
    }

    // --- blacklist ---

    #[test]
    fn allocate_ip_blacklisted_ip_is_rejected() {
        let svc = dual_stack();
        svc.blacklist_ip(ip("10.0.0.1"), OWNER_RESERVED);
        svc.blacklist_ip(ip("fd00::1"), OWNER_RESERVED);

        for addr in ["10.0.0.1", "fd00::1"] {
            assert_eq!(
                svc.allocate_ip(ip(addr), owner(OWNER_A)),
                Err(IpamError::Blacklisted(
                    addr.to_string(),
                    OWNER_RESERVED.to_string()
                ))
            );
        }
    }

    #[test]
    fn allocate_ip_in_blacklisted_net_is_rejected() {
        let svc = dual_stack();
        svc.blacklist_ip_net("10.0.0.0/30".parse().unwrap(), OWNER_RESERVED);
        svc.blacklist_ip_net("fd00::/126".parse().unwrap(), OWNER_RESERVED);

        for addr in ["10.0.0.2", "fd00::2"] {
            assert_eq!(
                svc.allocate_ip(ip(addr), owner(OWNER_A)),
                Err(IpamError::Blacklisted(
                    addr.to_string(),
                    OWNER_RESERVED.to_string()
                ))
            );
        }
        // Outside the blacklisted networks.
        svc.allocate_ip(ip("10.0.0.5"), owner(OWNER_A)).unwrap();
        svc.allocate_ip(ip("fd00::5"), owner(OWNER_A)).unwrap();
    }

    #[test]
    fn allocate_next_skips_blacklisted_ipv4_and_consumes_it() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/30")), None); // usable: .1, .2
        svc.blacklist_ip(ip("10.0.0.1"), OWNER_RESERVED);
        let (v4, _) = svc.allocate_next(Some(Family::Ipv4), OWNER_A).unwrap();
        assert_eq!(v4.unwrap().ip, ip("10.0.0.2"));
        assert_eq!(
            svc.allocate_next(Some(Family::Ipv4), OWNER_B),
            Err(IpamError::RangeFull)
        );
    }

    #[test]
    fn allocate_next_skips_blacklisted_ipv6_and_consumes_it() {
        let svc = DefaultIpamService::new(gateway_ip(), None, Some(cidrv6("fd00::/126"))); // usable: ::1, ::2
        svc.blacklist_ip(ip("fd00::1"), OWNER_RESERVED);
        let (_, v6) = svc.allocate_next(Some(Family::Ipv6), OWNER_A).unwrap();
        assert_eq!(v6.unwrap().ip, ip("fd00::2"));
        assert_eq!(
            svc.allocate_next(Some(Family::Ipv6), OWNER_B),
            Err(IpamError::RangeFull)
        );

        // The allocator starts at a random offset, so either allocation may have consumed it.
        let (_, allocv6, _) = svc.dump().unwrap();
        assert!(allocv6["fd00::1"].ends_with(" (excluded)"));
    }

    // --- allocate_next ---

    #[test]
    fn allocate_next_defaults_to_both_families_when_none_requested() {
        let (v4, v6) = dual_stack().allocate_next(None, OWNER_A).unwrap();
        assert!(v4.is_some());
        assert!(v6.is_some());
    }

    #[test]
    fn allocate_next_family_ipv4_only() {
        let (v4, v6) = dual_stack()
            .allocate_next(Some(Family::Ipv4), OWNER_A)
            .unwrap();
        assert!(v4.is_some());
        assert!(v6.is_none());
    }

    #[test]
    fn allocate_next_family_ipv6_only() {
        let (v4, v6) = dual_stack()
            .allocate_next(Some(Family::Ipv6), OWNER_A)
            .unwrap();
        assert!(v4.is_none());
        assert!(v6.is_some());
    }

    #[test]
    fn allocate_next_silently_skips_explicitly_requested_but_unconfigured_family() {
        let svc = DefaultIpamService::new(gateway_ip(), None, Some(cidrv6("fd00::/125")));
        assert_eq!(
            svc.allocate_next(Some(Family::Ipv4), OWNER_A),
            Ok((None, None))
        );
    }

    #[test]
    fn allocate_next_silently_skips_unconfigured_family_when_none_requested() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);
        let (v4, v6) = svc.allocate_next(None, OWNER_A).unwrap();
        assert!(v4.is_some());
        assert!(v6.is_none());
    }

    #[test]
    fn allocate_next_rolls_back_ipv6_when_ipv4_allocation_fails() {
        let svc = DefaultIpamService::new(
            gateway_ip(),
            Some(cidrv4("10.0.0.1/32")),
            Some(cidrv6("fd00::/125")),
        );
        svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_PRE)).unwrap();

        let result = svc.allocate_next(None, OWNER_A);
        assert_eq!(result, Err(IpamError::RangeFull));

        let (allocv4, allocv6, _status) = svc.dump().unwrap();
        assert_eq!(allocv4.len(), 1); // only the pre-allocated address
        assert!(allocv6.is_empty()); // the transient ipv6 allocation was rolled back
    }

    // --- release ---

    #[test]
    fn release_frees_capacity_and_returns_owner() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);
        svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_A)).unwrap();

        assert_eq!(svc.release(ip("10.0.0.1")).unwrap(), OWNER_A);
        assert!(svc.dump().unwrap().0.is_empty());
        svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_B)).unwrap();
    }

    #[test]
    fn release_disabled_family() {
        let svc = DefaultIpamService::new(gateway_ip(), None, None);
        assert_eq!(svc.release(ip("10.0.0.1")), Err(IpamError::Ipv4Disabled));
        assert_eq!(svc.release(ip("fd00::1")), Err(IpamError::Ipv6Disabled));
    }

    #[test]
    fn release_ip_string_releases_by_address_or_by_owner() {
        let svc = dual_stack();
        for (addr, o) in [
            ("10.0.0.1", OWNER_A),
            ("fd00::1", OWNER_A),
            ("10.0.0.3", OWNER_B),
        ] {
            svc.allocate_ip(ip(addr), owner(o)).unwrap();
        }

        // Unknown owner.
        assert_eq!(
            svc.release_ip_string("pod-c"),
            Err(IpamError::InvalidIpOrOwner("pod-c".to_string()))
        );
        // Releases both families of the owner.
        svc.release_ip_string(OWNER_A).unwrap();
        svc.release_ip_string("10.0.0.3").unwrap();
        let (allocv4, allocv6, _) = svc.dump().unwrap();
        assert!(allocv4.is_empty());
        assert!(allocv6.is_empty());

        // Released already: the owner is unknown now.
        assert_eq!(
            svc.release_ip_string(OWNER_A),
            Err(IpamError::InvalidIpOrOwner(OWNER_A.to_string()))
        );
    }

    // --- dump ---

    #[test]
    fn dump_reports_not_running_when_nothing_configured() {
        let svc = DefaultIpamService::new(gateway_ip(), None, None);
        let (allocv4, allocv6, status) = svc.dump().unwrap();
        assert!(allocv4.is_empty());
        assert!(allocv6.is_empty());
        assert_eq!(status, "Not running");
    }

    #[test]
    fn dump_joins_status_of_both_families() {
        let (_, _, status) = dual_stack().dump().unwrap();
        assert_eq!(
            status,
            "IPv4: 0/6 allocated from 10.0.0.0/29, IPv6: 0/6 allocated from fd00::/125"
        );
    }

    #[test]
    fn dump_reports_allocated_ip_with_owner() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);
        svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_A)).unwrap();

        let (allocv4, allocv6, status) = svc.dump().unwrap();
        assert_eq!(allocv4.get("10.0.0.1"), Some(&OWNER_A.to_string()));
        assert!(allocv6.is_empty());
        assert_eq!(status, "IPv4: 1/6 allocated from 10.0.0.0/29");
    }

    #[test]
    fn dump_keys_are_ip_addresses() {
        let svc = dual_stack();
        for _ in 0..3 {
            svc.allocate(None, owner(OWNER_A)).unwrap();
        }

        let (allocv4, allocv6, _) = svc.dump().unwrap();
        assert_eq!(allocv4.len(), 3);
        assert_eq!(allocv6.len(), 3);
        for key in allocv4.keys().chain(allocv6.keys()) {
            key.parse::<IpAddr>().unwrap();
        }
    }

    // --- reserve_local_routes ---

    #[test]
    fn reserve_local_routes_blacklists_only_conflicting_routes() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/24")), None);
        svc.reserve_local_routes(
            "sarena_host",
            &[
                // Blacklisted: a link route with a source and a gateway route.
                route("10.0.0.0/30", "eth0", Some("10.0.0.2"), None),
                route("10.0.0.8/30", "eth1", None, Some("192.168.1.1")),
                // Skipped: via the host device, default route, black hole, IPv6.
                route("10.0.0.16/30", "sarena_host", Some("10.0.0.17"), None),
                route("0.0.0.0/0", "eth0", None, Some("192.168.1.1")),
                route("10.0.0.32/30", "eth0", None, None),
                route("fd00::/120", "eth0", Some("fd00::1"), None),
            ],
        );

        let pod = || owner("pod");
        assert!(matches!(
            svc.allocate_ip(ip("10.0.0.1"), pod()),
            Err(IpamError::Blacklisted(_, owner)) if owner == "local route: 10.0.0.0/30"
        ));
        assert!(matches!(
            svc.allocate_ip(ip("10.0.0.9"), pod()),
            Err(IpamError::Blacklisted(_, _))
        ));
        svc.allocate_ip(ip("10.0.0.17"), pod()).unwrap();
        svc.allocate_ip(ip("10.0.0.33"), pod()).unwrap();
    }

    #[test]
    fn reserve_local_routes_does_nothing_when_ipv4_is_not_configured() {
        let svc = DefaultIpamService::new(gateway_ip(), None, Some(cidrv6("fd00::/120")));
        svc.reserve_local_routes(
            "sarena_host",
            &[route("10.0.0.0/30", "eth0", Some("10.0.0.2"), None)],
        );
        let state = svc.state.read().unwrap();
        assert_eq!(state.blacklisted_by(ip("10.0.0.1")), None);
    }

    // --- IPv4-mapped IPv6 addresses ---

    #[test]
    fn ipv4_mapped_addresses_are_treated_as_ipv4() {
        let svc = DefaultIpamService::new(gateway_ip(), Some(cidrv4("10.0.0.0/29")), None);

        let result = svc
            .allocate_ip(ip("::ffff:10.0.0.1"), owner(OWNER_A))
            .unwrap();
        assert_eq!(result.ip, ip("10.0.0.1"));
        assert_eq!(
            svc.allocate_ip(ip("10.0.0.1"), owner(OWNER_B)),
            Err(IpamError::AlreadyAllocated)
        );

        assert_eq!(svc.release(ip("::ffff:10.0.0.1")).unwrap(), OWNER_A);
        assert!(svc.dump().unwrap().0.is_empty());

        svc.blacklist_ip(ip("::ffff:10.0.0.2"), OWNER_RESERVED);
        assert_eq!(
            svc.allocate_ip(ip("10.0.0.2"), owner(OWNER_A)),
            Err(IpamError::Blacklisted(
                "10.0.0.2".to_string(),
                OWNER_RESERVED.to_string()
            ))
        );
    }

    // --- metrics ---

    #[test]
    fn allocations_and_releases_are_counted_per_family() {
        let recorder = PrometheusBuilder::new()
            .with_recommended_naming(true)
            .build_recorder();
        let handle = recorder.handle();

        metrics::with_local_recorder(&recorder, || {
            let svc = dual_stack();
            // The specific IP first: `allocate` picks a random free IP.
            svc.allocate_ip(ip("10.0.0.5"), owner(OWNER_B)).unwrap(); // ipv4
            svc.allocate(None, owner(OWNER_A)).unwrap(); // ipv4 + ipv6
            svc.release_ip_string(OWNER_A).unwrap(); // ipv4 + ipv6 of pod-a

            // Failures are not counted.
            let _ = svc.allocate_ip(ip("10.0.0.5"), owner(OWNER_B));
            let _ = svc.allocate_ip(ip("fd00::1:1"), owner(OWNER_B)); // out of range
        });

        let rendered = handle.render();
        let count = |action: &str, family: &str| {
            let series = format!(r#"ipam_events_total{{action="{action}",family="{family}"}} "#);
            rendered
                .lines()
                .find_map(|line| line.strip_prefix(&series))
                .unwrap_or_else(|| panic!("{series} missing in:\n{rendered}"))
                .to_string()
        };
        assert_eq!(count("allocate", "ipv4"), "2");
        assert_eq!(count("allocate", "ipv6"), "1");
        assert_eq!(count("release", "ipv4"), "1");
        assert_eq!(count("release", "ipv6"), "1");
    }
}
