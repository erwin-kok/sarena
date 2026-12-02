use std::{
    fmt,
    net::{Ipv4Addr, Ipv6Addr},
};

use ipnet::{Ipv4Net, Ipv6Net};

pub mod init;

/// The local node: its identity, its own addresses and the ranges endpoint
/// addresses are allocated from.
#[derive(Debug, Clone, Default)]
pub struct LocalNode {
    /// Identity of the node, see [`Self::is_local`].
    pub identity: NodeIdentity,

    /// IPv4 address the node is reachable at from outside.
    pub ipv4_address: Option<Ipv4Addr>,
    /// IPv4 address of the node on the internal (pod-facing) network.
    pub ipv4_router_address: Option<Ipv4Addr>,
    /// IPv4 range endpoint addresses are allocated from.
    pub ipv4_allocation_range: Option<Ipv4Net>,

    /// IPv6 address of the node.
    pub ipv6_address: Option<Ipv6Addr>,
    /// IPv6 address of the node-side router endpoints use as their gateway.
    pub ipv6_router_address: Option<Ipv6Addr>,
    /// IPv6 range endpoint addresses are allocated from.
    pub ipv6_allocation_range: Option<Ipv6Net>,
}

impl LocalNode {
    /// Whether `node` is this node, i.e. has its identity.
    pub fn is_local(&self, node: &Node) -> bool {
        node.identity == self.identity
    }
}

/// Identity of a node: its name, unique within its cluster.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct NodeIdentity {
    pub name: String,
    pub cluster: String,
}

impl fmt::Display for NodeIdentity {
    /// `cluster/name`, or just `name` when the cluster is unnamed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.cluster.is_empty() {
            f.write_str(&self.name)
        } else {
            write!(f, "{}/{}", self.cluster, self.name)
        }
    }
}

/// A node of the cluster, local or remote, as seen by the node handler.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Node {
    pub identity: NodeIdentity,
    /// IPv4 address other nodes reach this node at; the tunnel endpoint of
    /// both its IPv4 and IPv6 allocation ranges.
    pub ipv4_address: Option<Ipv4Addr>,
    /// IPv6 address other nodes reach this node at.
    pub ipv6_address: Option<Ipv6Addr>,
    /// IPv4 range the node allocates endpoint addresses from.
    pub ipv4_allocation_range: Option<Ipv4Net>,
    /// IPv6 range the node allocates endpoint addresses from.
    pub ipv6_allocation_range: Option<Ipv6Net>,
    /// Index of the key traffic to this node is encrypted with; 0 when
    /// encryption is disabled.
    pub encryption_key: u8,
}
