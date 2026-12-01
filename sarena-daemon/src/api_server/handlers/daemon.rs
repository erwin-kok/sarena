use axum::{Json, Router, extract::State, routing::get};
use sarena_api_types_v1::daemon;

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
    State(state): State<Daemon>,
) -> ApiResult<daemon::DaemonConfigurationResponse> {
    let response = state.daemon.config().await?;
    Ok(Json(response))
}

pub async fn get_health(State(state): State<Daemon>) -> Res<ApiStatus> {
    state.daemon.health().await?;
    Ok(ApiStatus::Ok)
}

pub async fn get_debuginfo(
    State(state): State<Daemon>,
) -> ApiResult<daemon::DaemonDebugInfoResponse> {
    let response = state.daemon.debuginfo().await?;
    Ok(Json(response))
}
