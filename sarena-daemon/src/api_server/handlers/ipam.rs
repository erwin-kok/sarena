use std::{collections::HashMap, net::IpAddr};

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, put},
};
use http::HeaderMap;
use sarena_api_types_v1::ipam;
use serde::Deserialize;

use crate::{
    api_server::error::{ApiError, ApiResult, ApiStatus, Res},
    daemon::Daemon,
};

#[derive(Debug, Deserialize)]
pub struct IpamQuery {
    family: Option<String>,
    owner: Option<String>,
    pool: Option<String>,
}

pub fn routes() -> Router<Daemon> {
    Router::new()
        .route("/", put(allocate))
        .route("/{ip}", put(allocate_ip))
        .route("/{ip}", delete(release_ip))
        .route("/dump", get(dump))
}

pub async fn allocate(
    State(state): State<Daemon>,
    Query(query): Query<IpamQuery>,
    headers: HeaderMap,
) -> ApiResult<ipam::IpamAllocateResponse> {
    let expiration = headers
        .get("expiration")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<bool>().ok())
        .unwrap_or(false);
    let response = state
        .ipam
        .allocate(query.family, query.owner, query.pool, expiration)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(response))
}

pub async fn allocate_ip(
    State(state): State<Daemon>,
    Path(ip): Path<String>,
    Query(query): Query<IpamQuery>,
) -> Res<ApiStatus> {
    let ip: IpAddr = ip
        .parse()
        .map_err(|_| ApiError::bad_request(format!("Invalid IP address: {ip}")))?;
    state
        .ipam
        .allocate_ip(ip, query.owner, query.pool)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(ApiStatus::Ok)
}

pub async fn release_ip(
    State(state): State<Daemon>,
    Path(ip): Path<String>,
    Query(query): Query<IpamQuery>,
) -> Res<ApiStatus> {
    let ip: IpAddr = ip
        .parse()
        .map_err(|_| ApiError::bad_request(format!("Invalid IP address: {ip}")))?;
    state
        .ipam
        .release(ip, query.pool)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(ApiStatus::NoContent)
}

pub async fn dump(
    State(state): State<Daemon>,
) -> ApiResult<(HashMap<String, String>, HashMap<String, String>, String)> {
    let response = state
        .ipam
        .dump()
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    Ok(Json(response))
}
