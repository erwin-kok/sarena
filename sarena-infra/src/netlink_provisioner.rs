use std::net::IpAddr;

use crate::{
    Link, Netns, NetworkProvisioner, Res, VethPair, VethSpec,
    netlink_link::{self, NetlinkLink, create_veth_pair, sysctl_write},
    route::Route,
};

#[derive(Debug, Default, Clone, Copy)]
pub struct NetlinkNetworkProvisioner;

impl NetworkProvisioner for NetlinkNetworkProvisioner {
    type LinkType = NetlinkLink;

    async fn create_netns(&mut self, name: &str) -> Res<()> {
        Netns::create(name).await
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn delete_netns(&mut self, name: &str) -> Res<()> {
        Netns::delete(name)
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn enable_ip_forwarding(&mut self, ipv6: bool) -> Res<()> {
        sysctl_write("/proc/sys/net/ipv4/ip_forward", "1")?;
        sysctl_write("/proc/sys/net/ipv4/conf/all/forwarding", "1")?;
        if ipv6 {
            sysctl_write("/proc/sys/net/ipv6/conf/all/forwarding", "1")?;
        }
        Ok(())
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn set_rp_filter(&mut self, value: u8) -> Res<()> {
        let val = value.to_string();
        sysctl_write("/proc/sys/net/ipv4/conf/all/rp_filter", &val)?;
        Ok(())
    }

    async fn create_veth(&mut self, spec: VethSpec) -> Res<VethPair<Self::LinkType>> {
        let (host, peer) = create_veth_pair(
            &spec.host_ifname,
            &spec.peer_ifname,
            spec.host_mac,
            spec.peer_mac,
        )
        .await?;

        Ok(VethPair { host, peer })
    }

    async fn delete_veth(&mut self, veth_pair: &mut VethPair<Self::LinkType>) -> Res<()> {
        // deleting the host will automatically also delete the peer.
        veth_pair.host.delete().await
    }

    async fn delete_link(&self, name: &str) -> Res<()> {
        self.get_link(name).await?.delete().await
    }

    async fn delete_link_in_ns(&self, ns: &Netns, name: &str) -> Res<()> {
        self.get_link_in_ns(ns, name).await?.delete().await
    }

    async fn get_link(&self, name: &str) -> Res<Self::LinkType> {
        netlink_link::get_link_by_name(name).await
    }

    async fn get_link_in_ns(&self, ns: &Netns, name: &str) -> Res<Self::LinkType> {
        netlink_link::get_link_by_name_in_ns(ns, name).await
    }

    async fn route_get(&self, ip: IpAddr) -> Res<Vec<Route>> {
        netlink_link::route_get(ip).await
    }

    async fn list_routes(&self) -> Res<Vec<Route>> {
        netlink_link::list_routes().await
    }

    async fn list_links(&self) -> Res<Vec<Self::LinkType>> {
        netlink_link::list_links().await
    }

    async fn list_links_in_ns(&self, ns: &Netns) -> Res<Vec<Self::LinkType>> {
        netlink_link::list_links_in_ns(ns).await
    }
}
