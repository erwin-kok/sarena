use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    path::{Path, PathBuf},
};

use aya::programs::{ProgramError, TcAttachType};
use route::Route;
use thiserror::Error;
use tracing::debug;

pub mod address;
mod address_selection;
pub mod mac_address;
pub mod mock_link;
pub mod mock_provisioner;
pub mod netlink_link;
pub mod netlink_provisioner;
pub mod netns;
pub mod route;
pub mod tcx;

#[cfg(any(test, feature = "test-util"))]
pub mod test_support;

pub use address::{AddressFamily, AddressScope, InterfaceAddress, ScopedAddress};
pub use address_selection::{is_global_unicast, is_public_addr};
pub use mac_address::MacAddress;
pub use mock_provisioner::MockNetworkProvisioner;
pub use netlink_provisioner::NetlinkNetworkProvisioner;
pub use netns::{Netns, NetnsGuard};

/// Interface name prefixes whose addresses are excluded from address
/// selection even while the interface is up, see
/// [`NetworkProvisioner::excluded_ips`].
pub const EXCLUDED_LINK_PREFIXES: &[&str] = &["docker"];

/// Everything needed to create one veth pair. Both ends stay in whatever
/// namespace the calling process is already in -- move the peer into a
/// different namespace afterward with [`Link::set_ns`] if needed.
#[derive(Debug, Clone)]
pub struct VethSpec {
    pub host_ifname: String,
    pub host_mac: Option<MacAddress>,

    pub peer_ifname: String,
    pub peer_mac: Option<MacAddress>,
}

/// What `create_veth` hands back.
#[derive(Debug, Clone)]
pub struct VethPair<L> {
    pub host: L,
    pub peer: L,
}

#[allow(async_fn_in_trait)]
pub trait NetworkProvisioner {
    /// Every link this provisioner hands back can also attach/detach TCX
    /// programs -- see [`TcxAttach::upsert_tcx_program`]'s doc comment for
    /// when that's actually allowed to succeed.
    type LinkType: Link + TcxAttach;

    /// Create namespace `name`.
    async fn create_netns(&mut self, name: &str) -> Res<()>;
    /// Delete namespace `name`.
    async fn delete_netns(&mut self, netns: &str) -> Res<()>;
    /// Enable global IP forwarding, when ipv6 == true, also enable ipv6 forwarding.
    async fn enable_ip_forwarding(&mut self, ipv6: bool) -> Res<()>;
    /// Set the reverse-path filter mode globally.
    ///
    /// | value | meaning                                               |
    /// |-------|-------------------------------------------------------|
    /// | `0`   | No filtering                                         |
    /// | `1`   | Strict mode – drop packets that wouldn't be routed   |
    /// |       | back through the same interface (recommended)        |
    /// | `2`   | Loose mode – drop only if there is no route at all   |
    ///
    /// Writes `net.ipv4.conf.all.rp_filter`.
    async fn set_rp_filter(&mut self, value: u8) -> Res<()>;
    /// Create a veth pair per `spec`, returning its host and peer ends.
    async fn create_veth(&mut self, spec: VethSpec) -> Res<VethPair<Self::LinkType>>;
    /// Deleting either end of a veth pair deletes both; takes the host end
    /// since that's the one guaranteed to still be reachable from the
    /// router's own namespace.
    async fn delete_veth(&mut self, veth_pair: &mut VethPair<Self::LinkType>) -> Res<()>;
    /// Delete the link named `name` in the default namespace.
    async fn delete_link(&self, name: &str) -> Res<()>;
    /// Delete the link named `name` inside namespace `ns`.
    async fn delete_link_in_ns(&self, ns: &Netns, name: &str) -> Res<()>;
    /// Look up a link by name in the default namespace.
    async fn get_link(&self, name: &str) -> Res<Self::LinkType>;
    /// Look up a link by name inside namespace `ns`.
    async fn get_link_in_ns(&self, ns: &Netns, name: &str) -> Res<Self::LinkType>;
    /// The routes the kernel would use to reach `ip` from the default
    /// namespace (`ip route get <ip>`), each with its `device` set to the
    /// name of the outgoing link. Fails when `ip` is unreachable.
    async fn route_get(&self, ip: IpAddr) -> Res<Vec<Route>>;
    /// The IPv4 and IPv6 routes of the main routing table in the default
    /// namespace (`ip route show` / `ip -6 route show`), each with its
    /// `device` set to the name of the outgoing link, if it has one.
    async fn list_routes(&self) -> Res<Vec<Route>>;
    /// List all links visible in the default namespace.
    async fn list_links(&self) -> Res<Vec<Self::LinkType>>;
    /// List all links visible inside namespace `ns`.
    async fn list_links_in_ns(&self, ns: &Netns) -> Res<Vec<Self::LinkType>>;

    /// Addresses in the default namespace that must not be picked when
    /// selecting a node address: those on links that are not operationally
    /// up (they aren't reachable) and on links whose name starts with one of
    /// [`EXCLUDED_LINK_PREFIXES`] (e.g. `docker0`).
    ///
    /// Note that the loopback device reports an operational state of
    /// `UNKNOWN`, not `UP`, so its addresses are excluded too.
    ///
    /// A link whose addresses can't be read (e.g. because it was deleted
    /// after being listed) is skipped.
    async fn excluded_ips(&self) -> Res<Vec<IpAddr>> {
        let mut excluded = Vec::new();
        for link in self.list_links().await? {
            let has_excluded_prefix = EXCLUDED_LINK_PREFIXES
                .iter()
                .any(|prefix| link.ifname().starts_with(prefix));
            if link.is_oper_up() && !has_excluded_prefix {
                continue;
            }
            match link.addresses(None).await {
                Ok(addrs) => excluded.extend(addrs.into_iter().map(|scoped| scoped.addr.ip)),
                Err(err) => debug!(
                    ifname = link.ifname(),
                    %err,
                    "skipping link whose addresses can't be listed"
                ),
            }
        }
        Ok(excluded)
    }

    /// The node's IPv4 address: the lowest global IPv4 address, preferring
    /// public over private ones.
    ///
    /// - `ifname`: only consider that link's addresses. When it doesn't exist, or has no usable
    ///   address, all links are considered.
    /// - `preferred`: returned when it is among the candidates (e.g. an address restored from a
    ///   previous run), unless it is private while public candidates exist.
    ///
    /// Universe-scope addresses are tried first, then site and user-defined
    /// scopes; link- and host-scope addresses are never returned. When
    /// searching all links, [`Self::excluded_ips`] are skipped.
    async fn first_global_ipv4(
        &self,
        ifname: Option<&str>,
        preferred: Option<Ipv4Addr>,
    ) -> Res<Ipv4Addr> {
        let ip = address_selection::first_global_addr(
            self,
            ifname,
            preferred.map(IpAddr::V4),
            AddressFamily::V4,
        )
        .await?;
        match ip {
            IpAddr::V4(ip) => Ok(ip),
            IpAddr::V6(_) => unreachable!("addresses are filtered to IPv4"),
        }
    }

    /// The node's IPv6 address, see [`Self::first_global_ipv4`].
    async fn first_global_ipv6(
        &self,
        ifname: Option<&str>,
        preferred: Option<Ipv6Addr>,
    ) -> Res<Ipv6Addr> {
        let ip = address_selection::first_global_addr(
            self,
            ifname,
            preferred.map(IpAddr::V6),
            AddressFamily::V6,
        )
        .await?;
        match ip {
            IpAddr::V6(ip) => Ok(ip),
            IpAddr::V4(_) => unreachable!("addresses are filtered to IPv6"),
        }
    }

    /// The node's local addresses of `family`: every address that is neither
    /// link-local, loopback nor one of [`Self::excluded_ips`], plus the
    /// link-local addresses of `host_ifname` (when that link exists).
    ///
    /// A link whose addresses can't be read (e.g. because it was deleted
    /// after being listed) is skipped.
    async fn local_addresses(&self, family: AddressFamily, host_ifname: &str) -> Res<Vec<IpAddr>> {
        let excluded = self.excluded_ips().await?;

        let mut addresses = Vec::new();
        for link in self.list_links().await? {
            match link.addresses(Some(family)).await {
                Ok(addrs) => addresses.extend(
                    addrs
                        .into_iter()
                        .filter(|scoped| scoped.scope != AddressScope::LINK)
                        .map(|scoped| scoped.addr.ip)
                        .filter(|ip| !ip.is_loopback() && !excluded.contains(ip)),
                ),
                Err(err) => debug!(
                    ifname = link.ifname(),
                    %err,
                    "skipping link whose addresses can't be listed"
                ),
            }
        }

        match self.get_link(host_ifname).await {
            Ok(host) => addresses.extend(
                host.addresses(Some(family))
                    .await?
                    .into_iter()
                    .filter(|scoped| scoped.scope == AddressScope::LINK)
                    .map(|scoped| scoped.addr.ip),
            ),
            Err(InfraError::LinkNotFound(_)) => {}
            Err(err) => return Err(err),
        }

        Ok(addresses)
    }
}

#[allow(async_fn_in_trait)]
pub trait Link {
    /// This link's interface name.
    fn ifname(&self) -> &str;
    /// This link's kernel interface index.
    fn ifindex(&self) -> u32;
    /// This link's MTU, when known.
    fn mtu(&self) -> Option<u32>;
    /// This link's hardware (MAC) address.
    fn mac(&self) -> MacAddress;
    /// Whether this link's operational state (`IFLA_OPERSTATE`) is `UP`, i.e.
    /// it can actually pass traffic -- unlike `IFF_UP`, which only says it
    /// was administratively brought up.
    fn is_oper_up(&self) -> bool;

    /// Bring this link up (set `IFF_UP`).
    async fn set_up(&mut self) -> Res<()>;
    /// Bring this link down (clear `IFF_UP`).
    async fn set_down(&mut self) -> Res<()>;
    /// Set this link's MTU.
    async fn set_mtu(&mut self, mtu: u32) -> Res<()>;
    /// Set this link's hardware (MAC) address.
    async fn set_mac(&mut self, mac: MacAddress) -> Res<()>;
    /// Move this link into a different network namespace.
    async fn set_ns(&mut self, target: &Netns) -> Res<()>;
    /// Rename this link.
    async fn rename(&mut self, new_name: &str) -> Res<()>;
    /// Delete this link. Deleting either end of a veth pair deletes both.
    async fn delete(&mut self) -> Res<()>;
    /// Add a new address to this link (fails if an identical entry already
    /// exists). Accepts either an IPv4 or an IPv6 network; for IPv6, the
    /// address is added with `IFA_F_NODAD` (skipping duplicate address
    /// detection), matching how e.g. veth ends are typically brought up.
    async fn add_addr(&mut self, addr: InterfaceAddress) -> Res<()>;
    /// Add `addr` to this link, replacing any existing entry with the same
    /// ip+prefix (equivalent to `ip addr replace`). Unlike [`Link::add_addr`],
    /// this does not fail if an identical entry already exists; unlike
    /// [`Link::delete_addr`], it does not touch other, differently-addressed
    /// entries already configured on the link.
    async fn replace_addr(&mut self, addr: InterfaceAddress) -> Res<()>;
    /// Remove `addr` from this link.
    async fn delete_addr(&mut self, addr: InterfaceAddress) -> Res<()>;
    /// All addresses currently configured on this link with their scope,
    /// optionally filtered to a single address family (`None` returns both).
    async fn addresses(&self, family: Option<AddressFamily>) -> Res<Vec<ScopedAddress>>;
    /// Add (replacing any existing one) the default route (`0.0.0.0/0`) via
    /// `gateway`, routed out through this link.
    async fn add_gateway(&mut self, gateway: Ipv4Addr) -> Res<()>;
    /// Add (replacing any existing matching entry) `route` via this link.
    async fn add_route(&mut self, route: &Route) -> Res<()>;
    /// Installs `route` via this link, replacing an existing route to the
    /// same prefix. Unlike [`Self::add_route`], `route.scope`,
    /// `route.proto` and `route.kind` are used as given (a local route
    /// without an explicit scope gets host scope).
    ///
    /// A route with a nexthop (`prefix via nexthop`) first gets the direct
    /// route to that nexthop (`nexthop dev <link>`) installed, so the
    /// nexthop is reachable. As the kernel may not have that direct route
    /// available right away, installing `route` is retried a few times; when
    /// it still fails, the direct route to the nexthop is removed again.
    async fn upsert_route(&mut self, route: &Route) -> Res<()>;
    /// Removes the route to `route.prefix` via this link, in `route.table`.
    /// Only for IPv4, `route.scope` must match too. Fails when there is no
    /// such route.
    async fn delete_route(&mut self, route: &Route) -> Res<()>;
    /// The installed route via this link with the prefix, nexthop and scope
    /// of `route` (the scope as [`Self::upsert_route`] would install it), in
    /// `route.table` (the main table when `None`). `None` when there is no
    /// such route.
    async fn lookup_route(&self, route: &Route) -> Res<Option<Route>>;
    /// Enable or disable IPv4 forwarding on this link.
    ///
    /// Writes `net.ipv4.conf.<link>.forwarding`.
    async fn set_ipv4_forwarding(&mut self, enabled: bool) -> Res<()>;
    /// Enable or disable IPv6 forwarding on this link.
    ///
    /// Writes `net.ipv6.conf.<link>.forwarding`.
    async fn set_ipv6_forwarding(&mut self, enabled: bool) -> Res<()>;
    /// Disable (or re-enable) IPv6 on this link.
    ///
    /// Writes `net.ipv6.conf.<link>.disable_ipv6`.
    /// Setting `disable = true` prevents the kernel from assigning any IPv6
    /// addresses to the interface, which is often desirable for veth
    /// host-ends.
    async fn set_ipv6_disable(&mut self, disable: bool) -> Res<()>;
    /// Set the reverse-path filter mode on this link.
    ///
    /// | value | meaning                                               |
    /// |-------|-------------------------------------------------------|
    /// | `0`   | No filtering                                         |
    /// | `1`   | Strict mode – drop packets that wouldn't be routed   |
    /// |       | back through the same interface (recommended)        |
    /// | `2`   | Loose mode – drop only if there is no route at all   |
    ///
    /// Writes `net.ipv4.conf.<link>.rp_filter`.
    async fn set_rp_filter(&mut self, value: u8) -> Res<()>;
    /// Accept or reject packets with a local source address arriving on
    /// this link.
    ///
    /// Writes `net.ipv4.conf.<link>.accept_local`.
    async fn set_accept_local(&mut self, enabled: bool) -> Res<()>;
    /// Enable or disable sending ICMP redirects from this link.
    ///
    /// Writes `net.ipv4.conf.<link>.send_redirects`.
    async fn set_send_redirects(&mut self, enabled: bool) -> Res<()>;
    /// Enable or disable ARP on this link (`IFF_NOARP`). `enabled = false`
    /// sets `IFF_NOARP` (no ARP requests are sent or answered for this
    /// device); `enabled = true` clears it, the kernel default.
    async fn set_arp(&mut self, enabled: bool) -> Res<()>;
}

#[derive(Debug, Clone)]
pub struct PinnedTcxProgram {
    /// The (possibly truncated) program name -- part of the pin filename,
    /// but *not* unique on its own: see `ifname`.
    pub name: String,
    /// The pinned `bpf_link`'s kernel ID.
    pub link_id: u32,
}

impl PinnedTcxProgram {
    /// Detach this program: unpins the bpffs link created by
    /// `TcxAttach::upsert_tcx_program`. Self-contained -- doesn't need the
    /// device passed back in, since the pin path was already fixed (device
    /// + program name) at attach time.
    pub fn detach(&self, bpffs_dir: impl AsRef<Path>) -> Res<()> {
        tcx::detach_tcx_program(&bpffs_dir, &self.name)
    }
}

#[allow(async_fn_in_trait)]
pub trait TcxAttach {
    type Program;

    fn upsert_tcx_program(
        &mut self,
        prog: &mut Self::Program,
        bpffs_dir: impl AsRef<Path>,
        attach_type: TcAttachType,
    ) -> Res<PinnedTcxProgram>;
    fn has_tcx_link(&mut self, program: &str, attach_type: TcAttachType) -> Res<bool>;
}

#[derive(Debug, Error)]
pub enum InfraError {
    #[error("MAC address must be 6 bytes, got {0}")]
    InvalidMac(usize),

    #[error("failed to open network namespace {name:?}")]
    OpenNamespace {
        name: String,
        #[source]
        source: std::io::Error,
    },

    #[error("setns into {path:?} failed")]
    SetNs {
        path: String,
        #[source]
        source: nix::errno::Errno,
    },

    #[error("failed to restore original namespace via {path:?} after operation completed")]
    RestoreNamespace {
        path: String,
        #[source]
        source: nix::errno::Errno,
    },

    #[error("io error: {0}")]
    Runtime(#[source] std::io::Error),

    #[error("dedicated namespace-operation thread panicked before returning a result")]
    ThreadPanicked,

    #[error("failed to spawn dedicated namespace-operation thread")]
    SpawnThread(#[source] std::io::Error),

    #[error("netlink operation failed")]
    Netlink(#[source] rtnetlink::Error),

    #[error("link {0:?} not found")]
    LinkNotFound(String),

    #[error("namespace {0:?} already exists")]
    NamespaceExists(String),

    #[error("namespace {0:?} does not exist")]
    NamespaceNotFound(String),

    #[error(
        "cannot attach a TCX program to link {ifname:?}: it lives in namespace {netns:?}, not the caller's own"
    )]
    TcxRequiresLocalLink { ifname: String, netns: PathBuf },

    #[error("failed to create namespace (unshare)")]
    CreateNamespace(#[source] nix::errno::Errno),

    #[error("mount failed for {target:?}")]
    Mount {
        target: String,
        #[source]
        source: nix::errno::Errno,
    },

    #[error("unmount failed for {target:?}")]
    Unmount {
        target: String,
        #[source]
        source: nix::errno::Errno,
    },

    #[error("flock on netns lock file failed")]
    Flock(#[source] nix::errno::Errno),

    #[error("I/O error during {context}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },

    #[error("BPF query failed during {context} (errno {errno})")]
    BpfQuery { context: String, errno: i32 },

    #[error("eBPF program error: {0}")]
    ProgramError(#[from] ProgramError),

    #[error("link error: {0}")]
    LinkError(#[from] aya::programs::links::LinkError),

    /// No `bpf_link` is pinned at this path (`BPF_OBJ_GET` returned
    /// `ENOENT`) - e.g. this is the first-ever attach for this
    /// device/program, or the pin was removed out from under us.
    #[error("no bpf link pinned at {0:?}")]
    NotExist(PathBuf),

    /// The `bpf_link` pinned at this path is defunct: its target
    /// network device has been removed/unregistered while the link
    /// itself stayed pinned in bpffs. `bpf_link_update` returns
    /// `ENOLINK` in exactly this case - see `tcx_link_update` in the
    /// kernel's `kernel/bpf/tcx.c`, which checks `tcx->dev == NULL`
    /// (`dev` is nulled by `tcx_uninstall` when the device goes away,
    /// while the link/pin itself survives).
    #[error("bpf link pinned at {0:?} is defunct (its target device is gone)")]
    NoLink(PathBuf),

    #[error("pin error: {0}")]
    PinError(#[from] aya::pin::PinError),

    #[error("invalid route: {0}")]
    InvalidRoute(String),

    #[error("route to {0} not found")]
    RouteNotFound(ipnet::IpNet),

    #[error("invalid prefix: {0} (max: {1})")]
    PrefixLenError(u8, u8),

    #[error("no global {0:?} address found")]
    NoGlobalAddress(AddressFamily),

    #[error("error parsing interface address: {0}")]
    InterfaceAddressParseError(String),
}

pub type Res<T> = Result<T, InfraError>;
