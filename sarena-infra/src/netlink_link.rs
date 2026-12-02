use std::{
    collections::{HashMap, hash_map::Entry},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    os::fd::{AsRawFd, RawFd},
    path::{Path, PathBuf},
    time::Duration,
};

use aya::programs::{SchedClassifier, TcAttachType};
use futures::TryStreamExt;
use ipnet::IpNet;
use netlink_packet_route::{
    address::{AddressAttribute, AddressFlags, AddressHeaderFlags, AddressMessage},
    link::{InfoData, InfoKind, InfoVeth, LinkAttribute, LinkFlags, LinkInfo, LinkMessage, State},
    route::{
        RouteAddress, RouteAttribute, RouteHeader, RouteMessage, RouteMetric, RouteProtocol,
        RouteScope, RouteType,
    },
};
use tracing::debug;

use crate::{
    AddressFamily, AddressScope, InfraError, InterfaceAddress, Link, MacAddress, Netns,
    PinnedTcxProgram, Res, ScopedAddress, TcxAttach, route::Route, tcx,
};

/// Recognised `IFLA_INFO_KIND` strings mapped to typed variants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkKind {
    Veth,
    Bridge,
    Dummy,
    Loopback,
    Tun,
    Vlan,
    Macvlan,
    Ipvlan,
    Vxlan,
    Geneve,
    /// Any kind string not explicitly listed above.
    Other(String),
    /// No `IFLA_INFO_KIND` attribute was present (non-loopback physical NICs).
    Unknown,
}

impl From<&InfoKind> for LinkKind {
    fn from(ik: &InfoKind) -> Self {
        match ik {
            InfoKind::Veth => Self::Veth,
            InfoKind::Bridge => Self::Bridge,
            InfoKind::Dummy => Self::Dummy,
            InfoKind::Tun => Self::Tun,
            InfoKind::Vlan => Self::Vlan,
            InfoKind::MacVlan => Self::Macvlan,
            InfoKind::IpVlan => Self::Ipvlan,
            InfoKind::Vxlan => Self::Vxlan,
            InfoKind::Geneve => Self::Geneve,
            // Catch-all: format the debug representation as the "other" string.
            other => Self::Other(format!("{other:?}").to_lowercase()),
        }
    }
}

/// Snapshot of a kernel network interface returned by netlink queries.
///
/// Built from `RTM_NEWLINK` messages; the fields map directly to
/// well-known `IFLA_*` attributes.
#[derive(Debug, Clone)]
pub struct NetlinkLink {
    /// Kernel interface index (`ifindex`).  Stable for the lifetime of the
    /// interface inside the namespace.
    index: u32,

    /// Interface name, e.g. `eth0`, `veth0a2f`.  Up to `IFNAMSIZ - 1` bytes.
    name: String,

    /// Raw `IFF_*` bitfield from the `ifinfomsg` header.
    /// Common bits: `IFF_UP = 0x1`, `IFF_RUNNING = 0x40`,
    /// `IFF_LOOPBACK = 0x8`, `IFF_BROADCAST = 0x2`.
    pub flags: LinkFlags,

    /// Driver kind derived from `IFLA_INFO_KIND` (veth, bridge, …).
    pub kind: LinkKind,

    /// Hardware (MAC) address from `IFLA_ADDRESS`, if present.
    pub mac: Option<MacAddress>,

    /// MTU from `IFLA_MTU`, if present.
    pub mtu: Option<u32>,

    /// Operational state from `IFLA_OPERSTATE` (RFC 2863), `Unknown` when
    /// absent.
    pub oper_state: State,

    /// `IFLA_MASTER` – index of the bridge / bond this interface belongs to.
    pub master_index: Option<u32>,

    /// Absolute path to the network namespace where this Link is located,
    /// if any (e.g. `/run/netns/<name>` or `/proc/<pid>/ns/net`).
    pub netns: Option<PathBuf>,
}

impl NetlinkLink {
    /// Returns `true` if the `IFF_UP` flag is set.
    pub const fn is_up(&self) -> bool {
        self.flags.contains(LinkFlags::Up)
    }

    /// Returns `true` if the `IFF_RUNNING` flag is set.
    pub const fn is_running(&self) -> bool {
        self.flags.contains(LinkFlags::Running)
    }
}

impl Link for NetlinkLink {
    fn ifname(&self) -> &str {
        &self.name
    }

    fn ifindex(&self) -> u32 {
        self.index
    }

    fn mtu(&self) -> Option<u32> {
        self.mtu
    }

    fn is_oper_up(&self) -> bool {
        self.oper_state == State::Up
    }

    fn mac(&self) -> MacAddress {
        // Every net device the kernel creates has a link-layer address;
        // absence here would mean something is wrong at the
        // netlink-parsing level, not a normal case callers should have to
        // handle -- hence `expect`, not another `Result` layer.
        self.mac.expect("kernel always assigns an interface a MAC")
    }

    async fn set_up(&mut self) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_set_up_impl(&handle, index).await })
                .await
        } else {
            let handle = default_handle()?;
            link_set_up_impl(&handle, index).await
        }
    }

    async fn set_down(&mut self) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_set_down_impl(&handle, index).await })
                .await
        } else {
            let handle = default_handle()?;
            link_set_down_impl(&handle, index).await
        }
    }

    async fn set_mtu(&mut self, mtu: u32) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_set_mtu_impl(&handle, index, mtu).await })
                .await?;
        } else {
            let handle = default_handle()?;
            link_set_mtu_impl(&handle, index, mtu).await?;
        }
        self.mtu = Some(mtu);
        Ok(())
    }

    async fn set_mac(&mut self, mac: MacAddress) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_set_mac_impl(&handle, index, mac).await })
                .await?;
        } else {
            let handle = default_handle()?;
            link_set_mac_impl(&handle, index, mac).await?
        }
        self.mac = Some(mac);
        Ok(())
    }

    async fn set_ns(&mut self, target: &Netns) -> Res<()> {
        let target_raw_fd = target.fd.as_raw_fd();
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_setns_impl(&handle, index, target_raw_fd).await })
                .await?;
        } else {
            let handle = default_handle()?;
            link_setns_impl(&handle, index, target_raw_fd).await?;
        }
        self.netns = Some(target.path.clone());
        Ok(())
    }

    async fn rename(&mut self, new_name: &str) -> Res<()> {
        let index = self.index;
        let owned_name = new_name.to_owned();
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                    .run(move |handle| async move {
                        link_rename_impl(&handle, index, &owned_name).await
                    })
                    .await?;
        } else {
            let handle = default_handle()?;
            link_rename_impl(&handle, index, &owned_name).await?
        }
        new_name.clone_into(&mut self.name);
        Ok(())
    }

    async fn delete(&mut self) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_delete_impl(&handle, index).await })
                .await
        } else {
            let handle = default_handle()?;
            link_delete_impl(&handle, index).await
        }
    }

    async fn add_addr(&mut self, addr: InterfaceAddress) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_add_addr_impl(&handle, index, addr).await })
                .await
        } else {
            let handle = default_handle()?;
            link_add_addr_impl(&handle, index, addr).await
        }
    }

    async fn replace_addr(&mut self, addr: InterfaceAddress) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(
                    move |handle| async move { link_replace_addr_impl(&handle, index, addr).await },
                )
                .await
        } else {
            let handle = default_handle()?;
            link_replace_addr_impl(&handle, index, addr).await
        }
    }

    async fn delete_addr(&mut self, addr: InterfaceAddress) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_del_addr_impl(&handle, index, addr).await })
                .await
        } else {
            let handle = default_handle()?;
            link_del_addr_impl(&handle, index, addr).await
        }
    }

    async fn addresses(&self, family: Option<AddressFamily>) -> Res<Vec<ScopedAddress>> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_addresses_impl(&handle, index, family).await })
                .await
        } else {
            let handle = default_handle()?;
            link_addresses_impl(&handle, index, family).await
        }
    }

    async fn add_gateway(&mut self, gateway: Ipv4Addr) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                    .run(move |handle| async move {
                        link_add_gateway_impl(&handle, index, gateway).await
                    })
                    .await
        } else {
            let handle = default_handle()?;
            link_add_gateway_impl(&handle, index, gateway).await
        }
    }

    async fn add_route(&mut self, route: &Route) -> Res<()> {
        let index = self.index;
        let route = route.clone();
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_add_route_impl(&handle, index, &route).await })
                .await
        } else {
            let handle = default_handle()?;
            link_add_route_impl(&handle, index, &route).await
        }
    }

    async fn upsert_route(&mut self, route: &Route) -> Res<()> {
        let index = self.index;
        let route = route.clone();
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_upsert_route_impl(&handle, index, &route).await })
                .await
        } else {
            let handle = default_handle()?;
            link_upsert_route_impl(&handle, index, &route).await
        }
    }

    async fn delete_route(&mut self, route: &Route) -> Res<()> {
        let index = self.index;
        let route = route.clone();
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_delete_route_impl(&handle, index, &route).await })
                .await
        } else {
            let handle = default_handle()?;
            link_delete_route_impl(&handle, index, &route).await
        }
    }

    async fn lookup_route(&self, route: &Route) -> Res<Option<Route>> {
        let index = self.index;
        let name = self.name.clone();
        let route = route.clone();
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move {
                    link_lookup_route_impl(&handle, index, &name, &route).await
                })
                .await
        } else {
            let handle = default_handle()?;
            link_lookup_route_impl(&handle, index, &name, &route).await
        }
    }

    async fn set_ipv4_forwarding(&mut self, enabled: bool) -> Res<()> {
        let path = format!("/proc/sys/net/ipv4/conf/{}/forwarding", self.name);
        let value = if enabled { "1" } else { "0" };
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |_| async move { sysctl_write(&path, value) })
                .await
        } else {
            sysctl_write(&path, value)
        }
    }

    async fn set_ipv6_forwarding(&mut self, enabled: bool) -> Res<()> {
        let path = format!("/proc/sys/net/ipv6/conf/{}/forwarding", self.name);
        let value = if enabled { "1" } else { "0" };
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |_| async move { sysctl_write(&path, value) })
                .await
        } else {
            sysctl_write(&path, value)
        }
    }

    async fn set_ipv6_disable(&mut self, disable: bool) -> Res<()> {
        let path = format!("/proc/sys/net/ipv6/conf/{}/disable_ipv6", self.name);
        let value = if disable { "1" } else { "0" };
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |_| async move { sysctl_write(&path, value) })
                .await
        } else {
            sysctl_write(&path, value)
        }
    }

    async fn set_rp_filter(&mut self, value: u8) -> Res<()> {
        let path = format!("/proc/sys/net/ipv4/conf/{}/rp_filter", self.name);
        let val = value.to_string();
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |_| async move { sysctl_write(&path, &val) })
                .await
        } else {
            sysctl_write(&path, &val)
        }
    }

    async fn set_accept_local(&mut self, enabled: bool) -> Res<()> {
        let path = format!("/proc/sys/net/ipv4/conf/{}/accept_local", self.name);
        let value = if enabled { "1" } else { "0" };
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |_| async move { sysctl_write(&path, value) })
                .await
        } else {
            sysctl_write(&path, value)
        }
    }

    async fn set_send_redirects(&mut self, enabled: bool) -> Res<()> {
        let path = format!("/proc/sys/net/ipv4/conf/{}/send_redirects", self.name);
        let value = if enabled { "1" } else { "0" };
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |_| async move { sysctl_write(&path, value) })
                .await
        } else {
            sysctl_write(&path, value)
        }
    }

    async fn set_arp(&mut self, enabled: bool) -> Res<()> {
        let index = self.index;
        if let Some(ns) = &self.netns {
            let netns = Netns::open_path(ns)?;
            netns
                .run(move |handle| async move { link_set_arp_impl(&handle, index, enabled).await })
                .await
        } else {
            let handle = default_handle()?;
            link_set_arp_impl(&handle, index, enabled).await
        }
    }
}

impl TcxAttach for NetlinkLink {
    type Program = SchedClassifier;

    fn upsert_tcx_program(
        &mut self,
        prog: &mut SchedClassifier,
        bpffs_dir: impl AsRef<Path>,
        attach_type: TcAttachType,
    ) -> Res<PinnedTcxProgram> {
        // See `TcxAttach::upsert_tcx_program`'s doc comment: only a link in
        // the caller's own namespace can have a program attached, since a
        // pin created from here would land in the wrong place otherwise.
        if let Some(netns) = &self.netns {
            return Err(InfraError::TcxRequiresLocalLink {
                ifname: self.name.clone(),
                netns: netns.clone(),
            });
        }
        tcx::upsert_tcx(self, prog, bpffs_dir, attach_type)
    }

    fn has_tcx_link(&mut self, program: &str, attach_type: TcAttachType) -> Res<bool> {
        tcx::has_tcx(self, program, attach_type)
    }
}

pub(crate) async fn create_veth_pair(
    name: &str,
    peer_name: &str,
    mac: Option<MacAddress>,
    peer_mac: Option<MacAddress>,
) -> Res<(NetlinkLink, NetlinkLink)> {
    let handle = default_handle()?;

    // MACs go in the create request itself rather than a follow-up
    // `set_mac`: a link created with an explicit address gets
    // `addr_assign_type = set`, which udev's `MACAddressPolicy=persistent`
    // leaves alone. Setting it afterwards races with udev processing the
    // `add` uevent, which can overwrite the MAC we just set.
    let mut peer_msg = LinkMessage::default();
    peer_msg
        .attributes
        .push(LinkAttribute::IfName(peer_name.to_owned()));
    if let Some(mac) = peer_mac {
        peer_msg
            .attributes
            .push(LinkAttribute::Address(mac.0.to_vec()));
    }

    let mut msg = LinkMessage::default();
    msg.attributes.push(LinkAttribute::IfName(name.to_owned()));
    if let Some(mac) = mac {
        msg.attributes.push(LinkAttribute::Address(mac.0.to_vec()));
    }
    msg.attributes.push(LinkAttribute::LinkInfo(vec![
        LinkInfo::Kind(InfoKind::Veth),
        LinkInfo::Data(InfoData::Veth(InfoVeth::Peer(peer_msg))),
    ]));

    handle
        .link()
        .add(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)?;

    let link = get_link_impl(&handle, name).await?;
    let peer = get_link_impl(&handle, peer_name).await?;
    Ok((link, peer))
}

/// Return the [`Link`] with the given *name*.
pub(crate) async fn get_link_by_name(name: &str) -> Res<NetlinkLink> {
    let handle = default_handle()?;
    let name = name.to_owned();
    get_link_impl(&handle, &name).await
}

/// Return the [`Link`] with the given *name* inside namespace `ns`.
pub(crate) async fn get_link_by_name_in_ns(ns: &Netns, name: &str) -> Res<NetlinkLink> {
    let netns = Netns::open_path(&ns.path)?;
    let name = name.to_owned();
    let mut link = netns
        .run(move |handle| async move { get_link_impl(&handle, &name).await })
        .await?;
    // `parse_link` (called from inside the entered namespace above) has no
    // way to know its own name -- stamp it here so the returned snapshot
    // actually reflects where it was fetched from, instead of always
    // looking like a default-namespace link.
    link.netns = Some(ns.path.clone());
    Ok(link)
}

/// Return all interfaces visible in the default namespace.
pub(crate) async fn list_links() -> Res<Vec<NetlinkLink>> {
    let handle = default_handle()?;
    list_links_impl(&handle).await
}

/// Return all interfaces visible inside namespace `ns`.
pub(crate) async fn list_links_in_ns(ns: &Netns) -> Res<Vec<NetlinkLink>> {
    let netns = Netns::open_path(&ns.path)?;
    let mut links = netns
        .run(move |handle| async move { list_links_impl(&handle).await })
        .await?;
    // See `get_link_by_name_in_ns` -- same reasoning.
    for link in &mut links {
        link.netns = Some(ns.path.clone());
    }
    Ok(links)
}

/// Convert a raw `RTM_NEWLINK` message into a [`Link`].
fn parse_link(msg: LinkMessage) -> NetlinkLink {
    let index = msg.header.index;

    let flags = msg.header.flags;

    let mut name = String::new();
    let mut kind = LinkKind::Unknown;
    let mut mac: Option<MacAddress> = None;
    let mut mtu: Option<u32> = None;
    let mut master_index: Option<u32> = None;
    let mut oper_state = State::Unknown;

    for attr in &msg.attributes {
        match attr {
            LinkAttribute::IfName(n) => name.clone_from(n),
            LinkAttribute::Mtu(m) => mtu = Some(*m),
            LinkAttribute::Controller(idx) => master_index = Some(*idx),
            LinkAttribute::OperState(state) => oper_state = *state,
            LinkAttribute::Address(bytes) if bytes.len() == 6 => {
                let mut arr = [0u8; 6];
                arr.copy_from_slice(bytes);
                mac = Some(MacAddress(arr));
            }
            LinkAttribute::LinkInfo(infos) => {
                for info in infos {
                    if let LinkInfo::Kind(ik) = info {
                        kind = LinkKind::from(ik);
                    }
                }
            }
            _ => {}
        }
    }

    // Loopback has no IFLA_INFO_KIND; detect via IFF_LOOPBACK (bit 3).
    if kind == LinkKind::Unknown && flags.contains(LinkFlags::Loopback) {
        kind = LinkKind::Loopback;
    }

    NetlinkLink {
        index,
        name,
        flags,
        kind,
        mac,
        mtu,
        oper_state,
        master_index,
        netns: None,
    }
}

/// Convert a raw `RTM_NEWADDR` message into an [`InterfaceAddress`].
/// `IFA_LOCAL` (this interface's own address) is preferred over
/// `IFA_ADDRESS` (which, for point-to-point links, is the *peer's*
/// address instead) -- the two coincide for ordinary broadcast-type
/// interfaces such as veth/ethernet. Returns `None` if neither attribute
/// is present, or if the kernel-reported prefix length is invalid for the
/// address family (neither should happen in practice).
fn parse_address(msg: AddressMessage) -> Option<ScopedAddress> {
    let ip = msg
        .attributes
        .iter()
        .find_map(|attr| match attr {
            AddressAttribute::Local(ip) => Some(*ip),
            _ => None,
        })
        .or_else(|| {
            msg.attributes.iter().find_map(|attr| match attr {
                AddressAttribute::Address(ip) => Some(*ip),
                _ => None,
            })
        })?;

    Some(ScopedAddress {
        addr: InterfaceAddress::new(ip, msg.header.prefix_len).ok()?,
        scope: AddressScope(msg.header.scope.into()),
    })
}

/// Fetch a single link by name; called from within an active namespace.
async fn get_link_impl(handle: &rtnetlink::Handle, name: &str) -> Res<NetlinkLink> {
    // `match_name` makes this a targeted (non-dump) RTM_GETLINK: a name the
    // kernel doesn't recognize comes back as an ENODEV netlink error, not
    // an empty stream. The `ok_or_else` below is retained as a fallback in
    // case some kernel version instead returns a successful empty result.
    let msg = match handle
        .link()
        .get()
        .match_name(name.to_owned())
        .execute()
        .try_next()
        .await
    {
        Ok(msg) => msg,
        Err(rtnetlink::Error::NetlinkError(err))
            if err
                .code
                .is_some_and(|code| code.get() == -(nix::errno::Errno::ENODEV as i32)) =>
        {
            return Err(InfraError::LinkNotFound(name.to_owned()));
        }
        Err(err) => return Err(InfraError::Netlink(err)),
    };

    msg.map(parse_link)
        .ok_or_else(|| InfraError::LinkNotFound(name.to_owned()))
}

/// List all links; called from within an active namespace.
async fn list_links_impl(handle: &rtnetlink::Handle) -> Res<Vec<NetlinkLink>> {
    handle
        .link()
        .get()
        .execute()
        .map_ok(parse_link)
        .try_collect::<Vec<_>>()
        .await
        .map_err(InfraError::Netlink)
}

/// Bring the link with the given index up; called from within an active namespace.
async fn link_set_up_impl(handle: &rtnetlink::Handle, index: u32) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.header.flags = LinkFlags::Up;
    msg.header.change_mask = LinkFlags::Up;
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Bring the link with the given index down; called from within an active namespace.
async fn link_set_down_impl(handle: &rtnetlink::Handle, index: u32) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.header.flags = LinkFlags::empty();
    msg.header.change_mask = LinkFlags::Up;
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

async fn link_set_arp_impl(handle: &rtnetlink::Handle, index: u32, enabled: bool) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.header.flags = if enabled {
        LinkFlags::empty()
    } else {
        LinkFlags::Noarp
    };
    msg.header.change_mask = LinkFlags::Noarp;
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Set the MTU of the link with the given index; called from within an active namespace.
async fn link_set_mtu_impl(handle: &rtnetlink::Handle, index: u32, mtu: u32) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.attributes.push(LinkAttribute::Mtu(mtu));
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Set the MAC address of the link with the given index; called from within an active namespace.
async fn link_set_mac_impl(handle: &rtnetlink::Handle, index: u32, mac: MacAddress) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.attributes.push(LinkAttribute::Address(mac.0.to_vec()));
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Add a new address on the link with the given index (fails if an
/// identical entry already exists); called from within an active
/// namespace. IPv6 addresses are added with `IFA_F_NODAD` -- skipping
/// duplicate address detection, which would otherwise leave the address
/// `tentative` (and generally unusable) for a few seconds after being
/// added.
async fn link_add_addr_impl(
    handle: &rtnetlink::Handle,
    index: u32,
    addr: InterfaceAddress,
) -> Res<()> {
    build_add_addr_request(handle, index, addr)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Add `addr` to the link with the given index, replacing any existing
/// entry with the same ip+prefix (equivalent to `ip addr replace`); called
/// from within an active namespace.
async fn link_replace_addr_impl(
    handle: &rtnetlink::Handle,
    index: u32,
    addr: InterfaceAddress,
) -> Res<()> {
    build_add_addr_request(handle, index, addr)
        .replace()
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Build (without executing) an address-add request for `addr` on the link
/// with the given index, with IPv6 `IFA_F_NODAD` applied -- shared by
/// `link_add_addr_impl` and `link_replace_addr_impl`, which differ only in
/// whether `.replace()` is set before executing.
fn build_add_addr_request(
    handle: &rtnetlink::Handle,
    index: u32,
    addr: InterfaceAddress,
) -> rtnetlink::AddressAddRequest {
    let mut request = handle.address().add(index, addr.ip, addr.prefix_len);
    if addr.ip.is_ipv6() {
        let message = request.message_mut();
        message.header.flags |= AddressHeaderFlags::Nodad;
        message
            .attributes
            .push(AddressAttribute::Flags(AddressFlags::Nodad));
    }
    request
}

/// Delete an address from the link with the given index; called from within
/// an active namespace.
async fn link_del_addr_impl(
    handle: &rtnetlink::Handle,
    index: u32,
    addr: InterfaceAddress,
) -> Res<()> {
    let message = match addr.ip {
        IpAddr::V4(ip) => rtnetlink::AddressMessageBuilder::<Ipv4Addr>::new()
            .index(index)
            .address(ip, addr.prefix_len)
            .build(),
        IpAddr::V6(ip) => rtnetlink::AddressMessageBuilder::<Ipv6Addr>::new()
            .index(index)
            .address(ip, addr.prefix_len)
            .build(),
    };
    handle
        .address()
        .del(message)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// List addresses configured on the link with the given index, optionally
/// filtered to a single address family; called from within an active
/// namespace.
async fn link_addresses_impl(
    handle: &rtnetlink::Handle,
    index: u32,
    family: Option<AddressFamily>,
) -> Res<Vec<ScopedAddress>> {
    let addrs: Vec<Option<ScopedAddress>> = handle
        .address()
        .get()
        .set_link_index_filter(index)
        .execute()
        .map_ok(parse_address)
        .try_collect()
        .await
        .map_err(InfraError::Netlink)?;

    Ok(addrs
        .into_iter()
        .flatten()
        .filter(|scoped| family.is_none_or(|f| f.matches(&scoped.addr.ip)))
        .collect())
}

/// Add (replacing any existing one) the default route via `gateway`,
/// routed out through the link with the given index; called from within an
/// active namespace.
async fn link_add_gateway_impl(
    handle: &rtnetlink::Handle,
    index: u32,
    gateway: Ipv4Addr,
) -> Res<()> {
    let route = rtnetlink::RouteMessageBuilder::<Ipv4Addr>::new()
        .gateway(gateway)
        .output_interface(index)
        .build();
    handle
        .route()
        .add(route)
        .replace()
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Adds `route` via the link with the given index; called from within an
/// active namespace.
///
/// Scope defaults to universe, but drops to link-local when there's no
/// nexthop (an on-link/directly-connected route) -- this is computed from
/// `route.nexthop`, overriding whatever `route.scope` already holds,
/// exactly like the reference implementation this is ported from (which
/// likewise ignores its own route's `Scope` field here in favor of
/// deriving it from whether a nexthop is present).
async fn link_add_route_impl(handle: &rtnetlink::Handle, index: u32, route: &Route) -> Res<()> {
    let mut builder: rtnetlink::RouteMessageBuilder =
        rtnetlink::RouteMessageBuilder::<IpAddr>::new()
            .destination_prefix(route.prefix.addr(), route.prefix.prefix_len())
            .map_err(|e| InfraError::InvalidRoute(e.to_string()))?
            .output_interface(index);

    builder = match route.nexthop {
        Some(nexthop) => builder
            .gateway(nexthop)
            .map_err(|e| InfraError::InvalidRoute(e.to_string()))?,
        None => builder.scope(RouteScope::Link),
    };

    if let Some(local) = route.local {
        builder = builder
            .pref_source(local)
            .map_err(|e| InfraError::InvalidRoute(e.to_string()))?;
    }

    if let Some(table) = route.table {
        builder = builder.table_id(table);
    }

    let mut request = handle.route().add(builder.build()).replace();
    if let Some(mtu) = route.mtu {
        request
            .message_mut()
            .attributes
            .push(RouteAttribute::Metrics(vec![RouteMetric::Mtu(mtu)]));
    }

    request.execute().await.map_err(InfraError::Netlink)
}

/// How often [`link_upsert_route_impl`] tries to install a route.
const ROUTE_REPLACE_MAX_TRIES: u32 = 10;
/// How long [`link_upsert_route_impl`] waits between tries.
const ROUTE_REPLACE_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// The scope `route` is installed with: `route.scope`, except that a local
/// route without a (non-universe) scope gets host scope.
fn route_scope(route: &Route) -> RouteScope {
    match route.scope {
        Some(scope) if scope != RouteScope::Universe => scope,
        _ if route.kind == Some(RouteType::Local) => RouteScope::Host,
        _ => RouteScope::Universe,
    }
}

fn invalid_route(err: impl std::fmt::Display) -> InfraError {
    InfraError::InvalidRoute(err.to_string())
}

/// The kernel route message installing `route` via the link with the given
/// index.
fn route_message(index: u32, route: &Route) -> Res<RouteMessage> {
    let mut builder = rtnetlink::RouteMessageBuilder::<IpAddr>::new()
        .destination_prefix(route.prefix.addr(), route.prefix.prefix_len())
        .map_err(invalid_route)?
        .output_interface(index)
        .scope(route_scope(route));

    if let Some(nexthop) = route.nexthop {
        builder = builder.gateway(nexthop).map_err(invalid_route)?;
    }
    if let Some(local) = route.local {
        builder = builder.pref_source(local).map_err(invalid_route)?;
    }
    if let Some(proto) = route.proto {
        builder = builder.protocol(proto);
    }
    if let Some(table) = route.table {
        builder = builder.table_id(table);
    }
    if let Some(kind) = route.kind {
        builder = builder.kind(kind);
    }
    if let Some(priority) = route.priority {
        builder = builder.priority(priority);
    }

    let mut message = builder.build();
    // An MTU of 0 means "not set".
    if let Some(mtu) = route.mtu.filter(|&mtu| mtu != 0) {
        message
            .attributes
            .push(RouteAttribute::Metrics(vec![RouteMetric::Mtu(mtu)]));
    }
    Ok(message)
}

/// The direct (L2) route making `nexthop` reachable via the link with the
/// given index: `nexthop dev <link>`, in `route.table`.
fn nexthop_route_message(index: u32, route: &Route, nexthop: IpAddr) -> Res<RouteMessage> {
    let host_prefix_len = match nexthop {
        IpAddr::V4(_) => 32,
        IpAddr::V6(_) => 128,
    };
    let mut builder = rtnetlink::RouteMessageBuilder::<IpAddr>::new()
        .destination_prefix(nexthop, host_prefix_len)
        .map_err(invalid_route)?
        .output_interface(index);
    // The kernel reports IPv6 routes with universe scope whatever scope they
    // were added with, so only IPv4 gets link scope.
    if nexthop.is_ipv4() {
        builder = builder.scope(RouteScope::Link);
    }
    if let Some(table) = route.table {
        builder = builder.table_id(table);
    }
    Ok(builder.build())
}

/// Installs `route` via the link with the given index, see
/// [`Link::upsert_route`]; called from within an active namespace.
async fn link_upsert_route_impl(handle: &rtnetlink::Handle, index: u32, route: &Route) -> Res<()> {
    let message = route_message(index, route)?;
    let nexthop_message = route
        .nexthop
        .map(|nexthop| nexthop_route_message(index, route, nexthop))
        .transpose()?;

    if let Some(nexthop_message) = &nexthop_message {
        handle
            .route()
            .add(nexthop_message.clone())
            .replace()
            .execute()
            .await
            .map_err(InfraError::Netlink)?;
    }

    // Right after adding the route to the nexthop, the kernel may still
    // reject a route via that nexthop (EINVAL), so retry.
    let mut tries = 1;
    let err = loop {
        match handle
            .route()
            .add(message.clone())
            .replace()
            .execute()
            .await
        {
            Ok(()) => return Ok(()),
            Err(err) if tries == ROUTE_REPLACE_MAX_TRIES => break err,
            Err(err) => {
                debug!(%route, %err, tries, "unable to install route, retrying");
                tries += 1;
                tokio::time::sleep(ROUTE_REPLACE_RETRY_INTERVAL).await;
            }
        }
    };

    if let Some(nexthop_message) = nexthop_message
        && let Err(err) = handle.route().del(nexthop_message).execute().await
    {
        debug!(%route, %err, "unable to remove route to nexthop");
    }
    Err(InfraError::Netlink(err))
}

/// Removes the route to `route.prefix` via the link with the given index,
/// see [`Link::delete_route`]; called from within an active namespace.
async fn link_delete_route_impl(handle: &rtnetlink::Handle, index: u32, route: &Route) -> Res<()> {
    // Deleting an IPv6 route with a nexthop or preferred source set fails, so
    // match on the prefix only.
    let mut builder = rtnetlink::RouteMessageBuilder::<IpAddr>::new()
        .destination_prefix(route.prefix.addr(), route.prefix.prefix_len())
        .map_err(invalid_route)?
        .output_interface(index);
    if let Some(table) = route.table {
        builder = builder.table_id(table);
    }
    let mut message = builder.build();
    // Unspecified protocol and type match any; universe scope (0) matches any
    // scope. Only IPv4 routes can be selected by scope.
    message.header.protocol = RouteProtocol::Unspec;
    message.header.kind = RouteType::Unspec;
    message.header.scope = match route.prefix {
        IpNet::V4(_) => route.scope.unwrap_or_default(),
        IpNet::V6(_) => RouteScope::Universe,
    };

    match handle.route().del(message).execute().await {
        Ok(()) => Ok(()),
        Err(rtnetlink::Error::NetlinkError(err))
            if err.raw_code() == -(nix::errno::Errno::ESRCH as i32) =>
        {
            Err(InfraError::RouteNotFound(route.prefix))
        }
        Err(err) => Err(InfraError::Netlink(err)),
    }
}

/// The parts of a kernel route [`link_lookup_route_impl`] matches on and
/// returns.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InstalledRoute {
    prefix: IpNet,
    oif: Option<u32>,
    table: u32,
    scope: RouteScope,
    gateway: Option<IpAddr>,
    pref_source: Option<IpAddr>,
    mtu: Option<u32>,
}

impl InstalledRoute {
    fn into_route(self, device: Option<String>) -> Route {
        Route {
            prefix: self.prefix,
            nexthop: self.gateway,
            local: self.pref_source,
            device,
            mtu: self.mtu,
            scope: Some(self.scope),
            table: Some(self.table),
            ..Route::default()
        }
    }
}

fn route_address(address: &RouteAddress) -> Option<IpAddr> {
    match address {
        RouteAddress::Inet(ip) => Some(IpAddr::V4(*ip)),
        RouteAddress::Inet6(ip) => Some(IpAddr::V6(*ip)),
        _ => None,
    }
}

/// Parses a route dumped by the kernel; `None` for non-IP routes.
fn parse_route(message: &RouteMessage) -> Option<InstalledRoute> {
    let unspecified = match message.header.address_family {
        netlink_packet_route::AddressFamily::Inet => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        netlink_packet_route::AddressFamily::Inet6 => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
        _ => return None,
    };
    let mut route = InstalledRoute {
        // A default route has no destination attribute.
        prefix: IpNet::new(unspecified, message.header.destination_prefix_length).ok()?,
        oif: None,
        table: u32::from(message.header.table),
        scope: message.header.scope,
        gateway: None,
        pref_source: None,
        mtu: None,
    };
    for attribute in &message.attributes {
        match attribute {
            RouteAttribute::Destination(address) => {
                let ip = route_address(address)?;
                route.prefix = IpNet::new(ip, message.header.destination_prefix_length).ok()?;
            }
            RouteAttribute::Oif(index) => route.oif = Some(*index),
            RouteAttribute::Table(table) => route.table = *table,
            RouteAttribute::Gateway(address) => route.gateway = route_address(address),
            RouteAttribute::PrefSource(address) => route.pref_source = route_address(address),
            RouteAttribute::Metrics(metrics) => {
                route.mtu = metrics.iter().find_map(|metric| match metric {
                    RouteMetric::Mtu(mtu) => Some(*mtu),
                    _ => None,
                });
            }
            _ => {}
        }
    }
    Some(route)
}

/// Whether `installed` is the route `route` via the link with the given
/// index describes, see [`Link::lookup_route`].
fn route_matches(installed: &InstalledRoute, index: u32, route: &Route) -> bool {
    installed.oif == Some(index)
        && installed.table == route.table.unwrap_or(u32::from(RouteHeader::RT_TABLE_MAIN))
        && installed.prefix == route.prefix
        && installed.scope == route_scope(route)
        && installed.gateway == route.nexthop
}

/// Finds the installed route matching `route` via the link with the given
/// index and name, see [`Link::lookup_route`]; called from within an active
/// namespace.
async fn link_lookup_route_impl(
    handle: &rtnetlink::Handle,
    index: u32,
    name: &str,
    route: &Route,
) -> Res<Option<Route>> {
    let mut filter = RouteMessage::default();
    filter.header.address_family = match route.prefix {
        IpNet::V4(_) => netlink_packet_route::AddressFamily::Inet,
        IpNet::V6(_) => netlink_packet_route::AddressFamily::Inet6,
    };
    let messages: Vec<RouteMessage> = handle
        .route()
        .get(filter)
        .execute()
        .try_collect()
        .await
        .map_err(InfraError::Netlink)?;

    Ok(messages
        .iter()
        .filter_map(parse_route)
        .find(|installed| route_matches(installed, index, route))
        .map(|installed| installed.into_route(Some(name.to_owned()))))
}

/// The routes the kernel would use to reach `ip`, see
/// [`crate::NetworkProvisioner::route_get`].
pub(crate) async fn route_get(ip: IpAddr) -> Res<Vec<Route>> {
    let handle = default_handle()?;
    route_get_impl(&handle, ip).await
}

/// See [`route_get`]; called from within an active namespace.
async fn route_get_impl(handle: &rtnetlink::Handle, ip: IpAddr) -> Res<Vec<Route>> {
    let host_prefix_len = if ip.is_ipv4() { 32 } else { 128 };
    // A destination makes this a route lookup (`RTM_GETROUTE` without
    // `NLM_F_DUMP`), not a dump of the routing table.
    let message = rtnetlink::RouteMessageBuilder::<IpAddr>::new()
        .destination_prefix(ip, host_prefix_len)
        .map_err(invalid_route)?
        .build();
    let messages: Vec<RouteMessage> = handle
        .route()
        .get(message)
        .execute()
        .try_collect()
        .await
        .map_err(InfraError::Netlink)?;

    let mut routes = Vec::new();
    for installed in messages.iter().filter_map(parse_route) {
        let device = match installed.oif {
            Some(index) => Some(link_name_by_index(handle, index).await?),
            None => None,
        };
        routes.push(installed.into_route(device));
    }
    Ok(routes)
}

/// The routes of the main table, see [`crate::NetworkProvisioner::list_routes`].
pub(crate) async fn list_routes() -> Res<Vec<Route>> {
    let handle = default_handle()?;
    list_routes_impl(&handle).await
}

/// See [`list_routes`]; called from within an active namespace.
async fn list_routes_impl(handle: &rtnetlink::Handle) -> Res<Vec<Route>> {
    let mut routes = Vec::new();
    let mut link_names: HashMap<u32, String> = HashMap::new();

    for address_family in [
        netlink_packet_route::AddressFamily::Inet,
        netlink_packet_route::AddressFamily::Inet6,
    ] {
        let mut filter = RouteMessage::default();
        filter.header.address_family = address_family;
        let messages: Vec<RouteMessage> = handle
            .route()
            .get(filter)
            .execute()
            .try_collect()
            .await
            .map_err(InfraError::Netlink)?;

        for installed in messages.iter().filter_map(parse_route) {
            if installed.table != u32::from(RouteHeader::RT_TABLE_MAIN) {
                continue;
            }
            let mut device = None;
            if let Some(index) = installed.oif {
                if let Entry::Vacant(entry) = link_names.entry(index) {
                    entry.insert(link_name_by_index(handle, index).await?);
                }
                device = link_names.get(&index).cloned();
            }
            routes.push(installed.into_route(device));
        }
    }

    Ok(routes)
}

/// The name of the link with the given index; called from within an active
/// namespace.
async fn link_name_by_index(handle: &rtnetlink::Handle, index: u32) -> Res<String> {
    handle
        .link()
        .get()
        .match_index(index)
        .execute()
        .try_next()
        .await
        .map_err(InfraError::Netlink)?
        .map(|msg| parse_link(msg).name)
        .ok_or_else(|| InfraError::LinkNotFound(format!("index {index}")))
}

/// Rename the link with the given index; called from within an active namespace.
async fn link_rename_impl(handle: &rtnetlink::Handle, index: u32, new_name: &str) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.attributes
        .push(LinkAttribute::IfName(new_name.to_owned()));
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Delete the link with the given index; called from within an active namespace.
async fn link_delete_impl(handle: &rtnetlink::Handle, index: u32) -> Res<()> {
    handle
        .link()
        .del(index)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

/// Move the link with the given index into the namespace referenced by
/// `target_raw_fd`; called from within an active namespace.
async fn link_setns_impl(handle: &rtnetlink::Handle, index: u32, target_raw_fd: RawFd) -> Res<()> {
    let mut msg = LinkMessage::default();
    msg.header.index = index;
    msg.attributes.push(LinkAttribute::NetNsFd(target_raw_fd));
    handle
        .link()
        .set(msg)
        .execute()
        .await
        .map_err(InfraError::Netlink)
}

fn default_handle() -> Res<rtnetlink::Handle> {
    let (conn, handle, _) = rtnetlink::new_connection().map_err(InfraError::Runtime)?;
    tokio::spawn(conn);
    Ok(handle)
}

pub(crate) fn sysctl_write(path: &str, value: &str) -> Res<()> {
    std::fs::write(path, value).map_err(|e| InfraError::Io {
        context: format!("write {path}"),
        source: e,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(prefix: &str) -> Route {
        Route {
            prefix: prefix.parse().unwrap(),
            ..Route::default()
        }
    }

    #[test]
    fn route_scope_defaults_to_universe_and_host_for_local_routes() {
        let mut r = route("10.0.0.0/8");
        assert_eq!(route_scope(&r), RouteScope::Universe);

        r.kind = Some(RouteType::Local);
        assert_eq!(route_scope(&r), RouteScope::Host);

        r.scope = Some(RouteScope::Link);
        assert_eq!(route_scope(&r), RouteScope::Link);
    }

    #[test]
    fn parse_route_reads_prefix_gateway_and_mtu() {
        let mut r = route("10.2.0.0/16");
        r.nexthop = Some("10.1.0.1".parse().unwrap());
        r.local = Some("10.1.0.1".parse().unwrap());
        r.mtu = Some(1400);
        let mut message = route_message(7, &r).unwrap();
        message.attributes.push(RouteAttribute::Oif(7));

        let installed = parse_route(&message).unwrap();

        assert_eq!(installed.prefix, r.prefix);
        assert_eq!(installed.gateway, r.nexthop);
        assert_eq!(installed.pref_source, r.local);
        assert_eq!(installed.mtu, Some(1400));
        assert_eq!(installed.table, u32::from(RouteHeader::RT_TABLE_MAIN));
        assert!(route_matches(&installed, 7, &r));
    }

    #[test]
    fn route_matches_requires_link_table_prefix_scope_and_gateway() {
        let mut r = route("10.2.0.0/16");
        r.nexthop = Some("10.1.0.1".parse().unwrap());
        let installed = InstalledRoute {
            prefix: r.prefix,
            oif: Some(7),
            table: u32::from(RouteHeader::RT_TABLE_MAIN),
            scope: RouteScope::Universe,
            gateway: r.nexthop,
            pref_source: None,
            mtu: None,
        };
        assert!(route_matches(&installed, 7, &r));

        assert!(!route_matches(&installed, 8, &r));
        assert!(!route_matches(
            &InstalledRoute {
                table: 100,
                ..installed.clone()
            },
            7,
            &r
        ));
        assert!(!route_matches(
            &InstalledRoute {
                prefix: "10.2.0.0/24".parse().unwrap(),
                ..installed.clone()
            },
            7,
            &r
        ));
        assert!(!route_matches(
            &InstalledRoute {
                scope: RouteScope::Link,
                ..installed.clone()
            },
            7,
            &r
        ));
        assert!(!route_matches(
            &InstalledRoute {
                gateway: None,
                ..installed.clone()
            },
            7,
            &r
        ));

        r.table = Some(100);
        assert!(route_matches(
            &InstalledRoute {
                table: 100,
                ..installed
            },
            7,
            &r
        ));
    }

    #[test]
    fn default_route_has_unspecified_prefix() {
        let mut message = RouteMessage::default();
        message.header.address_family = netlink_packet_route::AddressFamily::Inet;

        let installed = parse_route(&message).unwrap();

        assert_eq!(installed.prefix, "0.0.0.0/0".parse::<IpNet>().unwrap());
    }
}
