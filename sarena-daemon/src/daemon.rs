use std::sync::Arc;

use sarena_data_plane::EndpointManager;

use crate::ipam::service::DefaultIpamService;

#[derive(Clone)]
pub struct Daemon {
    pub ipam: Arc<DefaultIpamService>,
    pub endpoint_manager: Arc<EndpointManager>,
}

impl Daemon {
    pub fn new(ipam: DefaultIpamService, endpoint_manager: EndpointManager) -> Self {
        Self {
            ipam: Arc::new(ipam),
            endpoint_manager: Arc::new(endpoint_manager),
        }
    }
}
