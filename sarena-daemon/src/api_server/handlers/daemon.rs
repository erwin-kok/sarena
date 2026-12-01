use std::env::consts;

use axum::{Json, Router, extract::State, routing::get};
use sarena_api_types_v1::daemon;
use sarena_utils::version;

use crate::{
    api_server::error::{ApiResult, ApiStatus, Res},
    daemon::Daemon,
};

pub fn routes() -> Router<Daemon> {
    Router::new()
        .route("/config", get(get_config))
        .route("/health", get(get_health))
        .route("/debuginfo", get(get_debuginfo))
}

pub async fn get_config(
    State(_daemon): State<Daemon>,
) -> ApiResult<daemon::DaemonConfigurationResponse> {
    let response = daemon::DaemonConfigurationResponse {
        device_mtu: 1500,
        route_mtu: 1500,
    };
    Ok(Json(response))
}

pub async fn get_health(State(_daemon): State<Daemon>) -> Res<ApiStatus> {
    Ok(ApiStatus::Ok)
}

pub async fn get_debuginfo(
    State(_daemon): State<Daemon>,
) -> ApiResult<daemon::DaemonDebugInfoResponse> {
    let response = daemon::DaemonDebugInfoResponse {
        version: daemon::SarenaVersion {
            version: version::VERSION.to_owned(),
            git_hash: version::GIT_HASH.to_owned(),
            build_date: version::BUILD_DATE.to_owned(),
            os: consts::OS.to_owned(),
            arch: consts::ARCH.to_owned(),
        },
    };
    Ok(Json(response))
}
