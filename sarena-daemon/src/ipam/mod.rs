use thiserror::Error;

use crate::ipam::family::Family;

pub mod bitmap;
pub mod blacklist;
pub mod family;
pub mod host_scope;
pub mod service;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum IpamError {
    #[error("IPv4 allocation disabled")]
    Ipv4Disabled,

    #[error("IPv6 allocation disabled")]
    Ipv6Disabled,

    /// The family is enabled but the local node has no allocation range for
    /// it (yet).
    #[error("{0} allocation range unavailable")]
    MissingAllocationRange(Family),

    #[error("IP {0} is blacklisted, owned by {1}")]
    Blacklisted(String, String),

    #[error("Invalid IP address: {0}")]
    InvalidIp(String),

    #[error("Invalid IP address or owner name: {0}")]
    InvalidIpOrOwner(String),

    #[error("range is full")]
    RangeFull,

    #[error("provided IP is already allocated")]
    AlreadyAllocated,

    #[error("provided IP is not in the valid range. The range of valid IPs is {valid_range}")]
    NotInRange { valid_range: String },

    #[error("expiration timer already registered")]
    ExpirationTimerAlreadyRegistered,

    #[error("no expiration timer registered")]
    NoExpirationTimer,

    #[error("UUID mismatch, not stopping expiration timer")]
    ExpirationTimerUuidMismatch,
}

pub type Res<T> = Result<T, IpamError>;
