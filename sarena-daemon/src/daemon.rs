use std::sync::Arc;

use sarena_services::{DaemonService, EndpointService, IpamService};

#[derive(Clone)]
pub struct Daemon {
    pub ipam: Arc<dyn IpamService>,
    pub endpoint: Arc<dyn EndpointService>,
    pub daemon: Arc<dyn DaemonService>,
}

impl Daemon {
    pub fn new(
        ipam: Arc<dyn IpamService>,
        endpoint: Arc<dyn EndpointService>,
        daemon: Arc<dyn DaemonService>,
    ) -> Self {
        Self {
            ipam,
            endpoint,
            daemon,
        }
    }
}
