use std::net::IpAddr;

use ipnet::{Ipv4Net, Ipv6Net};

use crate::PinRoot;

pub struct DataPlaneConfig {
    pub gateway_ip: IpAddr,
    pub internal_ip: IpAddr,
    pub ipam_ipv4_subnet: Option<Ipv4Net>,
    pub ipam_ipv6_subnet: Option<Ipv6Net>,
    pub pin_root: PinRoot,
}
