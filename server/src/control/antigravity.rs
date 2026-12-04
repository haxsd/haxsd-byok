//! Antigravity integration control endpoints.

use axum::{extract::State, Json};
use serde::Deserialize;

use crate::{
    antigravity::{AntigravitySettings, AntigravityStatus, TakeoverStatus},
    Result,
};

use super::ControlService;

pub async fn status(State(service): State<ControlService>) -> Result<Json<AntigravityStatus>> {
    Ok(Json(service.antigravity_status().await?))
}

pub async fn update(
    State(service): State<ControlService>,
    Json(settings): Json<AntigravitySettings>,
) -> Result<Json<AntigravityStatus>> {
    Ok(Json(service.update_antigravity(settings).await?))
}

pub async fn launch(State(service): State<ControlService>) -> Result<Json<AntigravityStatus>> {
    service.launch_antigravity().await?;
    Ok(Json(service.antigravity_status().await?))
}

pub async fn takeover_status(
    State(service): State<ControlService>,
) -> Result<Json<TakeoverStatus>> {
    Ok(Json(service.antigravity_takeover_status().await?))
}

#[derive(Deserialize)]
pub struct TakeoverRequest {
    pub action: TakeoverAction,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TakeoverAction {
    Apply,
    Revert,
}

pub async fn takeover(
    State(service): State<ControlService>,
    Json(request): Json<TakeoverRequest>,
) -> Result<Json<TakeoverStatus>> {
    let status = match request.action {
        TakeoverAction::Apply => service.apply_antigravity_takeover().await?,
        TakeoverAction::Revert => service.revert_antigravity_takeover().await?,
    };
    Ok(Json(status))
}
