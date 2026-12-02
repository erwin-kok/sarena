use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, put},
};
use sarena_api_types_v1::ipam;
use serde::Deserialize;

use crate::{
    api_server::error::{ApiError, ApiResult, ApiStatus, Res},
    daemon::Daemon,
    ipam::service::DumpResult,
};

#[derive(Debug, Deserialize)]
pub struct IpamQuery {
    family: Option<String>,
    owner: Option<String>,
}

pub fn routes() -> Router<Daemon> {
    Router::new()
        .route("/", put(allocate))
        .route("/{ip}", put(allocate_ip))
        .route("/{ip}", delete(release_ip))
        .route("/dump", get(dump))
}

pub async fn allocate(
    State(daemon): State<Daemon>,
    Query(query): Query<IpamQuery>,
) -> ApiResult<ipam::IpamAllocateResponse> {
    let response = daemon
        .ipam
        .allocate(query.family, query.owner)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(response))
}

pub async fn allocate_ip(
    State(daemon): State<Daemon>,
    Path(ip): Path<String>,
    Query(query): Query<IpamQuery>,
) -> Res<ApiStatus> {
    daemon
        .ipam
        .allocate_ip_string(&ip, query.owner)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(ApiStatus::Ok)
}

/// Releases the IP `ip`, or, when it is not an IP, all IPs of the owner `ip`.
pub async fn release_ip(State(daemon): State<Daemon>, Path(ip): Path<String>) -> Res<ApiStatus> {
    daemon
        .ipam
        .release_ip_string(&ip)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(ApiStatus::NoContent)
}

pub async fn dump(State(daemon): State<Daemon>) -> ApiResult<DumpResult> {
    let response = daemon
        .ipam
        .dump()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use std::{net::IpAddr, sync::Arc};

    use axum::body::{Body, to_bytes};
    use http::{Method, Request, StatusCode};
    use sarena_data_plane::{EndpointManager, MockDataplaneLoader};
    use serde::de::DeserializeOwned;
    use tower::ServiceExt as _;

    use super::*;
    use crate::ipam::service::DefaultIpamService;

    fn daemon() -> Daemon {
        let ipam = DefaultIpamService::new(
            "10.0.0.5".parse().unwrap(),
            Some("10.0.0.0/29".parse().unwrap()),
            Some("fd00::/125".parse().unwrap()),
        );
        let endpoint_manager =
            EndpointManager::new(Arc::new(MockDataplaneLoader::new()), std::env::temp_dir());
        Daemon::new(ipam, endpoint_manager)
    }

    async fn send(daemon: &Daemon, method: Method, uri: &str) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let response = routes()
            .with_state(daemon.clone())
            .oneshot(request)
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, body.to_vec())
    }

    fn json<T: DeserializeOwned>(body: &[u8]) -> T {
        serde_json::from_slice(body).unwrap()
    }

    fn error_message(body: &[u8]) -> String {
        let value: serde_json::Value = json(body);
        assert_eq!(value["code"], "BAD_REQUEST");
        value["message"].as_str().unwrap().to_string()
    }

    fn dump(daemon: &Daemon) -> DumpResult {
        daemon.ipam.dump().unwrap()
    }

    #[tokio::test]
    async fn allocate_returns_addresses_and_host_addressing() {
        let daemon = daemon();
        let (status, body) = send(&daemon, Method::PUT, "/?owner=pod-a").await;
        assert_eq!(status, StatusCode::OK);

        let response: ipam::IpamAllocateResponse = json(&body);
        assert_eq!(response.host_addressing.ipv4.as_deref(), Some("10.0.0.5"));
        assert_eq!(response.host_addressing.ipv6, None);
        let v4 = response.ipv4.unwrap();
        let v6 = response.ipv6.unwrap();
        v4.ip.parse::<IpAddr>().unwrap();
        v6.ip.parse::<IpAddr>().unwrap();

        let (allocv4, allocv6, _) = dump(&daemon);
        assert_eq!(allocv4[&v4.ip], "pod-a");
        assert_eq!(allocv6[&v6.ip], "pod-a");
    }

    #[tokio::test]
    async fn allocate_with_family_only_allocates_that_family() {
        let daemon = daemon();
        let (status, body) = send(&daemon, Method::PUT, "/?family=ipv6").await;
        assert_eq!(status, StatusCode::OK);

        let response: ipam::IpamAllocateResponse = json(&body);
        assert!(response.ipv4.is_none());
        assert!(response.ipv6.is_some());
    }

    #[tokio::test]
    async fn allocate_ip_allocates_the_address() {
        let daemon = daemon();
        let (status, _) = send(&daemon, Method::PUT, "/10.0.0.2?owner=pod-a").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(dump(&daemon).0["10.0.0.2"], "pod-a");

        // Already allocated.
        let (status, body) = send(&daemon, Method::PUT, "/10.0.0.2?owner=pod-b").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_message(&body), "provided IP is already allocated");
    }

    #[tokio::test]
    async fn allocate_ip_rejects_an_invalid_address() {
        let (status, body) = send(&daemon(), Method::PUT, "/not-an-ip").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error_message(&body), "Invalid IP address: not-an-ip");
    }

    #[tokio::test]
    async fn release_ip_releases_by_address() {
        let daemon = daemon();
        daemon
            .ipam
            .allocate_ip("10.0.0.2".parse().unwrap(), Some("pod-a".to_string()))
            .unwrap();

        let (status, _) = send(&daemon, Method::DELETE, "/10.0.0.2").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        assert!(dump(&daemon).0.is_empty());
    }

    #[tokio::test]
    async fn release_ip_releases_by_owner() {
        let daemon = daemon();
        daemon
            .ipam
            .allocate(None, Some("default/pod-a".to_string()))
            .unwrap();

        // An owner with a `/` must be percent-encoded in the path.
        let (status, _) = send(&daemon, Method::DELETE, "/default%2Fpod-a").await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let (allocv4, allocv6, _) = dump(&daemon);
        assert!(allocv4.is_empty());
        assert!(allocv6.is_empty());
    }

    #[tokio::test]
    async fn release_ip_rejects_an_unknown_owner() {
        let (status, body) = send(&daemon(), Method::DELETE, "/pod-x").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error_message(&body),
            "Invalid IP address or owner name: pod-x"
        );
    }

    #[tokio::test]
    async fn dump_returns_allocations_and_status() {
        let daemon = daemon();
        daemon
            .ipam
            .allocate_ip("10.0.0.2".parse().unwrap(), Some("pod-a".to_string()))
            .unwrap();

        let (status, body) = send(&daemon, Method::GET, "/dump").await;
        assert_eq!(status, StatusCode::OK);

        let (allocv4, allocv6, status): DumpResult = json(&body);
        assert_eq!(allocv4["10.0.0.2"], "pod-a");
        assert!(allocv6.is_empty());
        assert_eq!(
            status,
            "IPv4: 1/6 allocated from 10.0.0.0/29, IPv6: 0/6 allocated from fd00::/125"
        );
    }
}
