use std::{collections::HashMap, net::IpAddr, path::Path};

use crate::{
    InfraError, Link, MacAddress, Netns, NetworkProvisioner, Res, VethPair, VethSpec,
    mock_link::MockLink, route::Route,
};

#[derive(Debug, Default)]
pub struct MockNetworkProvisioner {
    pub netns_created: Vec<String>,
    pub netns_deleted: Vec<String>,
    pub ipv_forwarding_calls: Vec<bool>,
    pub rp_filter_calls: Vec<u8>,
    pub veths_created: Vec<VethSpec>,
    pub veths_deleted: Vec<VethPair<MockLink>>,
    pub links: Vec<MockLink>,
    /// What [`NetworkProvisioner::route_get`] returns per destination; no
    /// routes for destinations not listed.
    pub routes_to: HashMap<IpAddr, Vec<Route>>,
    /// What [`NetworkProvisioner::list_routes`] returns.
    pub routes: Vec<Route>,
    next_ifindex: u32,
}

#[allow(clippy::unused_async_trait_impl)]
impl NetworkProvisioner for MockNetworkProvisioner {
    type LinkType = MockLink;

    async fn create_netns(&mut self, name: &str) -> Res<()> {
        self.netns_created.push(name.to_owned());
        Ok(())
    }

    async fn delete_netns(&mut self, name: &str) -> Res<()> {
        self.netns_deleted.push(name.to_owned());
        Ok(())
    }

    async fn enable_ip_forwarding(&mut self, ipv6: bool) -> Res<()> {
        self.ipv_forwarding_calls.push(ipv6);
        Ok(())
    }

    async fn set_rp_filter(&mut self, value: u8) -> Res<()> {
        self.rp_filter_calls.push(value);
        Ok(())
    }

    async fn create_veth(&mut self, spec: VethSpec) -> Res<VethPair<Self::LinkType>> {
        self.next_ifindex += 1;
        let host_ifindex = self.next_ifindex;
        self.next_ifindex += 1;
        let peer_ifindex = self.next_ifindex;

        let pair = VethPair {
            host: MockLink {
                ifname: spec.host_ifname.clone(),
                ifindex: host_ifindex,
                mac: spec.host_mac.unwrap_or(MacAddress([
                    0x02,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    host_ifindex as u8,
                ])),
                peer_ifname: Some(spec.peer_ifname.clone()),
                ..Default::default()
            },
            peer: MockLink {
                ifname: spec.peer_ifname.clone(),
                ifindex: peer_ifindex,
                mac: spec.peer_mac.unwrap_or(MacAddress([
                    0x02,
                    0x00,
                    0x00,
                    0x00,
                    0x00,
                    peer_ifindex as u8,
                ])),
                peer_ifname: Some(spec.host_ifname.clone()),
                ..Default::default()
            },
        };
        self.links.push(pair.host.clone());
        self.links.push(pair.peer.clone());
        self.veths_created.push(spec);
        Ok(pair)
    }

    async fn delete_veth(&mut self, veth_pair: &mut VethPair<Self::LinkType>) -> Res<()> {
        self.veths_deleted.push(veth_pair.clone());
        veth_pair.host.delete().await?;
        veth_pair.peer.delete().await?;
        Ok(())
    }

    async fn delete_link(&self, name: &str) -> Res<()> {
        self.get_link_in_ns_impl(None, name)?.delete().await
    }

    async fn delete_link_in_ns(&self, ns: &Netns, name: &str) -> Res<()> {
        self.get_link_in_ns_impl(Some(&ns.path), name)?
            .delete()
            .await
    }

    async fn get_link(&self, name: &str) -> Res<Self::LinkType> {
        self.get_link_in_ns_impl(None, name)
    }

    async fn get_link_in_ns(&self, ns: &Netns, name: &str) -> Res<Self::LinkType> {
        self.get_link_in_ns_impl(Some(&ns.path), name)
    }

    async fn route_get(&self, ip: IpAddr) -> Res<Vec<Route>> {
        Ok(self.routes_to.get(&ip).cloned().unwrap_or_default())
    }

    async fn list_routes(&self) -> Res<Vec<Route>> {
        Ok(self.routes.clone())
    }

    async fn list_links(&self) -> Res<Vec<Self::LinkType>> {
        Ok(self.list_links_in_ns_impl(None))
    }

    async fn list_links_in_ns(&self, ns: &Netns) -> Res<Vec<Self::LinkType>> {
        Ok(self.list_links_in_ns_impl(Some(&ns.path)))
    }
}

#[allow(clippy::unused_async_trait_impl)]
impl MockNetworkProvisioner {
    pub fn add_link(&mut self, link: MockLink) {
        self.links.push(link);
    }

    fn get_link_in_ns_impl(&self, ns: Option<&Path>, name: &str) -> Res<MockLink> {
        self.links
            .iter()
            .find(|l| l.ifname == name && l.netns.as_deref() == ns)
            .cloned()
            .ok_or_else(|| InfraError::LinkNotFound(name.to_owned()))
    }

    fn list_links_in_ns_impl(&self, ns: Option<&Path>) -> Vec<MockLink> {
        self.links
            .iter()
            .filter(|l| l.netns.as_deref() == ns)
            .cloned()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;
    use crate::{AddressFamily, AddressScope, MacAddress, Res};

    async fn provision_and_start_port<P: NetworkProvisioner>(
        network_provisioner: &mut P,
    ) -> Res<VethPair<P::LinkType>> {
        let mut pair = network_provisioner
            .create_veth(VethSpec {
                host_ifname: "veth-test0".to_owned(),
                peer_ifname: "veth-test1".to_owned(),
                host_mac: Some(MacAddress([0x02, 0x00, 0x00, 0x00, 0x00, 0x01])),
                peer_mac: None,
            })
            .await?;
        pair.host.set_up().await?;
        Ok(pair)
    }

    #[tokio::test]
    async fn mock_records_veth_creation_and_link_operations() {
        let mut mock = MockNetworkProvisioner::default();
        mock.create_netns("test-ns").await.unwrap();

        let pair = provision_and_start_port(&mut mock).await.unwrap();

        assert_eq!(
            pair.host.mac(),
            MacAddress([0x02, 0x00, 0x00, 0x00, 0x00, 0x01])
        );
        assert_eq!(pair.host.up_calls, 1);
        assert_eq!(mock.veths_created.len(), 1);
        assert_eq!(mock.netns_created, vec!["test-ns".to_owned()]);
    }

    #[tokio::test]
    async fn excluded_ips_covers_down_and_prefixed_links_only() {
        let link = |ifname: &str, oper_up: bool, addr: &str| MockLink {
            ifname: ifname.to_owned(),
            oper_up,
            addr_calls: vec![addr.parse().unwrap()],
            ..MockLink::default()
        };

        let mut mock = MockNetworkProvisioner::default();
        mock.add_link(link("eth0", true, "192.168.1.10/24"));
        mock.add_link(link("eth1", false, "10.1.0.1/16"));
        mock.add_link(link("docker0", true, "172.17.0.1/16"));
        mock.add_link(link("lo", false, "127.0.0.1/8"));

        let excluded: Vec<IpAddr> = mock.excluded_ips().await.unwrap();
        let expected: Vec<IpAddr> = ["10.1.0.1", "172.17.0.1", "127.0.0.1"]
            .iter()
            .map(|ip| ip.parse().unwrap())
            .collect();
        assert_eq!(excluded, expected);
    }

    #[tokio::test]
    async fn local_addresses_skip_link_local_loopback_and_excluded() {
        let ip = |ip: &str| -> IpAddr { ip.parse().unwrap() };
        let link = |ifname: &str, oper_up: bool, addrs: &[(&str, AddressScope)]| MockLink {
            ifname: ifname.to_owned(),
            oper_up,
            addr_calls: addrs
                .iter()
                .map(|(addr, _)| addr.parse().unwrap())
                .collect(),
            addr_scopes: addrs
                .iter()
                .map(|(addr, scope)| (addr.split('/').next().unwrap().parse().unwrap(), *scope))
                .collect(),
            ..MockLink::default()
        };

        let mut mock = MockNetworkProvisioner::default();
        mock.add_link(link(
            "eth0",
            true,
            &[
                ("192.168.1.10/24", AddressScope::UNIVERSE),
                ("2001:db8::10/64", AddressScope::UNIVERSE),
                ("fe80::1/64", AddressScope::LINK),
            ],
        ));
        mock.add_link(link(
            "docker0",
            true,
            &[("172.17.0.1/16", AddressScope::UNIVERSE)],
        ));
        mock.add_link(link("lo", true, &[("127.0.0.1/8", AddressScope::HOST)]));
        mock.add_link(link(
            "sarena_host",
            true,
            &[
                ("10.1.0.1/32", AddressScope::UNIVERSE),
                ("169.254.0.1/32", AddressScope::LINK),
            ],
        ));

        let v4 = mock
            .local_addresses(AddressFamily::V4, "sarena_host")
            .await
            .unwrap();
        assert_eq!(v4, [ip("192.168.1.10"), ip("10.1.0.1"), ip("169.254.0.1")]);

        let v6 = mock
            .local_addresses(AddressFamily::V6, "sarena_host")
            .await
            .unwrap();
        assert_eq!(v6, [ip("2001:db8::10")]);

        // Without the host link, there are no link-local addresses.
        let v4 = mock
            .local_addresses(AddressFamily::V4, "missing")
            .await
            .unwrap();
        assert_eq!(v4, [ip("192.168.1.10"), ip("10.1.0.1")]);
    }
}
