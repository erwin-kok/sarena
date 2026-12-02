use std::{net::IpAddr, sync::Arc};

use async_trait::async_trait;
use ipnet::IpNet;
use sarena_infra::{
    InterfaceAddress, Link as _, MacAddress, NetlinkNetworkProvisioner, NetworkProvisioner as _,
    route::Route,
};
use sarena_shared::EndpointConfig;

use crate::{
    AyaBackend, DataPlane, DataPlaneError, DataplaneLoader, DefaultDataplaneLoader,
    EndpointConfigMap, Loader, LoaderEndpoint, PinRoot,
    config::DataPlaneConfig,
    error::Res,
    netlink::{SARENA_HOST, setup_host_device},
};

#[derive(Clone)]
pub struct DefaultDataPlane {
    inner: Arc<DefaultDataPlaneInner>,
}

#[async_trait]
impl DataPlane for DefaultDataPlane {
    type Error = DataPlaneError;

    async fn shutdown(self) -> Res<()> {
        let inner = Arc::into_inner(self.inner).ok_or(DataPlaneError::StillShared)?;
        inner.dataplane_loader.shutdown().await
    }

    fn loader(&self) -> Arc<dyn DataplaneLoader> {
        self.inner.dataplane_loader.clone()
    }
}

impl DefaultDataPlane {
    pub async fn new(config: &DataPlaneConfig) -> Res<Self> {
        let data_plane = start_control_plane(config).await?;
        Ok(Self {
            inner: Arc::new(data_plane),
        })
    }
}

pub struct DefaultDataPlaneInner {
    dataplane_loader: Arc<dyn DataplaneLoader>,
}

async fn start_control_plane(config: &DataPlaneConfig) -> Res<DefaultDataPlaneInner> {
    let pin_root = config.pin_root.clone();

    std::fs::create_dir_all(pin_root.globals_dir()).expect("creating globals dir");

    let backend = AyaBackend::new(pin_root.clone());
    let loader: Loader<AyaBackend> = Loader::new(backend, pin_root.clone());

    let loader_handle: Arc<dyn DataplaneLoader> =
        Arc::new(DefaultDataplaneLoader::spawn(loader, 16));

    loader_handle.load_global_maps().await?;

    let mut network_provisioner = NetlinkNetworkProvisioner;

    network_provisioner.set_rp_filter(0).await?;

    let (mut host, _) = setup_host_device(
        &mut network_provisioner,
        1500,
        InterfaceAddress {
            ip: config.internal_ip,
            prefix_len: 32,
        },
    )
    .await?;

    if let Some(prefix) = config.ipam_ipv4_subnet {
        let route = Route {
            nexthop: Some(config.internal_ip),
            local: Some(config.internal_ip),
            prefix: IpNet::V4(prefix),
            mtu: Some(1500),
            ..Default::default()
        };
        host.add_route(&route).await?;
    }

    loader_handle
        .add_loader_endpoint(&LoaderEndpoint::Host {
            link: SARENA_HOST.to_string(),
        })
        .await?;

    set_endpoint_config(host.mac(), config.internal_ip, &pin_root);

    Ok(DefaultDataPlaneInner {
        dataplane_loader: loader_handle,
    })
}

fn set_endpoint_config(host_mac: MacAddress, addr: IpAddr, pin_root: &PinRoot) {
    let ipv4 = match addr {
        IpAddr::V4(addr) => addr,
        IpAddr::V6(_) => panic!("expected IPv4 address"),
    };
    EndpointConfigMap::for_link(pin_root, SARENA_HOST)
        .expect("open endpoint_config map")
        .set(EndpointConfig {
            endpoint_id: 0,
            host_mac: host_mac.0,
            ipv4: Some(ipv4),
            ipv6: None,
        })
        .expect("set endpoint config");
}
