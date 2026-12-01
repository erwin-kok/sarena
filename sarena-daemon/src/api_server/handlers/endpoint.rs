use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use axum::{
    Json, Router,
    extract::{Path as AxumPath, State},
    routing::{delete, get, put},
};
use ipnet::IpNet;
use sarena_api_types_v1::endpoint::{self, Addressing};
use sarena_data_plane::{EndpointPersist, EndpointSpec};
use sarena_infra::MacAddress;
use tracing::info;

use crate::{
    api_server::error::{ApiError, ApiResult, ApiStatus, Res},
    daemon::Daemon,
};

pub fn routes() -> Router<Daemon> {
    Router::new()
        .route("/{attachment_id}", put(create_endpoint))
        .route("/{attachment_id}", delete(delete_endpoint))
        .route("/{attachment_id}/health", get(endpoint_health))
}

pub async fn create_endpoint(
    State(daemon): State<Daemon>,
    AxumPath(attachment_id): AxumPath<String>,
    Json(request): Json<endpoint::EndpointCreateRequest>,
) -> ApiResult<endpoint::EndpointCreateResponse> {
    info!("create endpoint {attachment_id}: {:?}", request);

    if daemon
        .endpoint_manager
        .lookup_container_id(&request.container_id)
        .is_some()
    {
        return Err(ApiError::bad_request(format!(
            "endpoint for container {} already exists",
            request.container_id,
        )));
    }

    let ipv4 = parse_ipv4(request.ipv4.as_ref())?;
    let ipv6 = parse_ipv6(request.ipv6.as_ref())?;

    if let Some(ip) = ipv4
        && daemon.endpoint_manager.lookup_ipv4(ip).is_some()
    {
        return Err(ApiError::bad_request(format!(
            "Ipv4 {ip} is already in use",
        )));
    }

    if let Some(ip) = ipv6
        && daemon.endpoint_manager.lookup_ipv6(ip).is_some()
    {
        return Err(ApiError::bad_request(format!(
            "Ipv6 {ip} is already in use",
        )));
    }

    let host_mac = MacAddress::parse(&request.host_mac).expect("parse host mac");
    let container_mac = MacAddress::parse(&request.container_mac).expect("parse container mac");
    let lease = daemon
        .endpoint_manager
        .allocate_new_id()
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;
    let endpoint = EndpointPersist {
        id: lease.id(),
        spec: EndpointSpec {
            container_name: None,
            container_id: Some(request.container_id),
            docker_network_id: None,
            docker_endpoint: None,
            host_iface_name: request.host_iface_name,
            host_iface_index: request.host_iface_index,
            container_mac,
            host_mac,
            ipv4,
            ipv6,
            k8s_ns: Some(request.k8s_namespace),
            k8s_pod_name: Some(request.k8s_pod_name),
        },
    };

    let ep = daemon
        .endpoint_manager
        .add_endpoint(&endpoint)
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let id = lease.commit();
    info!("endpoint {attachment_id} created with id {id}");

    ep.regenerate()
        .await
        .map_err(|e| ApiError::BadRequest(e.to_string()))?;

    let response = endpoint::EndpointCreateResponse {};
    Ok(Json(response))
}

pub async fn delete_endpoint(
    State(_daemon): State<Daemon>,
    AxumPath(attachment_id): AxumPath<String>,
) -> Res<ApiStatus> {
    info!("delete endpoint {attachment_id}");
    Ok(ApiStatus::NoContent)
}

pub async fn endpoint_health(
    State(_daemon): State<Daemon>,
    AxumPath(attachment_id): AxumPath<String>,
) -> ApiResult<endpoint::EndpointHealthResponse> {
    info!("endpoint health {attachment_id}");

    let response = endpoint::EndpointHealthResponse {
        heatlh: endpoint::EndpointHealthStatus::Ok,
    };
    Ok(Json(response))
}

fn parse_ipv4(addr: Option<&Addressing>) -> Res<Option<Ipv4Addr>> {
    let Some(addr) = addr else {
        return Ok(None);
    };
    let ip = &addr.ip;
    let ip = ip
        .parse::<IpNet>()
        .map(|net| net.addr())
        .or_else(|_| ip.parse::<IpAddr>())
        .map_err(|e| ApiError::bad_request(format!("error parsing ip address {ip}: {e}")))?;
    match ip {
        IpAddr::V4(ipv4) => Ok(Some(ipv4)),
        IpAddr::V6(_) => Err(ApiError::bad_request(
            "error parsing ipv4 address".to_string(),
        )),
    }
}

fn parse_ipv6(addr: Option<&Addressing>) -> Res<Option<Ipv6Addr>> {
    let Some(addr) = addr else {
        return Ok(None);
    };
    let ip = &addr.ip;
    let ip = ip
        .parse::<IpNet>()
        .map(|net| net.addr())
        .or_else(|_| ip.parse::<IpAddr>())
        .map_err(|e| ApiError::bad_request(format!("error parsing ip address {ip}: {e}")))?;
    match ip {
        IpAddr::V4(_) => Err(ApiError::bad_request(
            "error parsing ipv6 address".to_string(),
        )),
        IpAddr::V6(ipv6) => Ok(Some(ipv6)),
    }
}
