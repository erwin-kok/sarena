use std::{collections::HashMap, net::IpAddr};

use ipnet::IpNet;

/// Addresses and networks that are never allocated, each with the owner
/// that blacklisted it.
#[derive(Default)]
pub struct Blacklist {
    ips: HashMap<IpAddr, String>,
    ip_nets: Vec<(IpNet, String)>,
}

impl Blacklist {
    pub fn add(&mut self, ip: IpAddr, owner: &str) {
        self.ips.insert(ip, owner.to_string());
    }

    pub fn add_net(&mut self, ip_net: IpNet, owner: &str) {
        self.ip_nets.push((ip_net, owner.to_string()));
    }

    /// The owner of the blacklist entry containing `ip`, if any.
    pub fn owner_of(&self, ip: IpAddr) -> Option<&str> {
        if let Some(owner) = self.ips.get(&ip) {
            return Some(owner);
        }
        self.ip_nets
            .iter()
            .find(|(net, _)| net.contains(&ip))
            .map(|(_, owner)| owner.as_str())
    }

    /// Whether `ip` is blacklisted.
    pub fn contains(&self, ip: IpAddr) -> bool {
        self.owner_of(ip).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn net(s: &str) -> IpNet {
        s.parse().unwrap()
    }

    #[test]
    fn empty_blacklist_contains_nothing() {
        let blacklist = Blacklist::default();
        assert!(!blacklist.contains(ip("10.0.0.1")));
        assert_eq!(blacklist.owner_of(ip("fd00::1")), None);
    }

    #[test]
    fn exact_ip_matches_only_that_ip() {
        let mut blacklist = Blacklist::default();
        blacklist.add(ip("10.0.0.1"), "router");
        blacklist.add(ip("fd00::1"), "router6");

        assert_eq!(blacklist.owner_of(ip("10.0.0.1")), Some("router"));
        assert_eq!(blacklist.owner_of(ip("fd00::1")), Some("router6"));
        assert!(!blacklist.contains(ip("10.0.0.2")));
        assert!(!blacklist.contains(ip("fd00::2")));
    }

    #[test]
    fn adding_an_ip_again_replaces_its_owner() {
        let mut blacklist = Blacklist::default();
        blacklist.add(ip("10.0.0.1"), "first");
        blacklist.add(ip("10.0.0.1"), "second");
        assert_eq!(blacklist.owner_of(ip("10.0.0.1")), Some("second"));
    }

    #[test]
    fn network_matches_every_ip_inside_it() {
        let mut blacklist = Blacklist::default();
        blacklist.add_net(net("10.0.0.0/30"), "local route");
        blacklist.add_net(net("fd00::/126"), "local route6");

        for inside in ["10.0.0.0", "10.0.0.1", "10.0.0.3"] {
            assert_eq!(blacklist.owner_of(ip(inside)), Some("local route"));
        }
        assert_eq!(blacklist.owner_of(ip("fd00::3")), Some("local route6"));
        assert!(!blacklist.contains(ip("10.0.0.4")));
        assert!(!blacklist.contains(ip("fd00::4")));
    }

    #[test]
    fn exact_ip_wins_over_network() {
        let mut blacklist = Blacklist::default();
        blacklist.add_net(net("10.0.0.0/24"), "network");
        blacklist.add(ip("10.0.0.1"), "exact");

        assert_eq!(blacklist.owner_of(ip("10.0.0.1")), Some("exact"));
        assert_eq!(blacklist.owner_of(ip("10.0.0.2")), Some("network"));
    }

    #[test]
    fn first_added_network_wins_when_networks_overlap() {
        let mut blacklist = Blacklist::default();
        blacklist.add_net(net("10.0.0.0/24"), "wide");
        blacklist.add_net(net("10.0.0.0/30"), "narrow");
        assert_eq!(blacklist.owner_of(ip("10.0.0.1")), Some("wide"));
    }
}
