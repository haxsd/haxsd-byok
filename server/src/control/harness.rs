//! Implements local application control endpoints.
use axum::{extract::State, Json};

use crate::{
    local_app::{CursorHarnessStatus, LaunchCursor, SetMode},
    Result,
};

use super::ControlService;

pub async fn status(State(service): State<ControlService>) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(service.cursor_harness().status().await?))
}

pub async fn initialize_ca(
    State(service): State<ControlService>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(service.cursor_harness().initialize_ca().await?))
}

pub async fn set_mode(
    State(service): State<ControlService>,
    Json(input): Json<SetMode>,
) -> Result<Json<CursorHarnessStatus>> {
    Ok(Json(
        service
            .cursor_harness()
            .set_mode(input.mode, input.force)
            .await?,
    ))
}

/// 启动/重启客户端。请求体可省略：不带 body 时按"先结束再启动"处理，因为用户点这个按钮
/// 的目的几乎总是让新写的代理配置生效。
pub async fn launch_cursor(
    State(service): State<ControlService>,
    body: Option<Json<LaunchCursor>>,
) -> Result<Json<CursorHarnessStatus>> {
    let restart = body.map(|Json(input)| input.restart).unwrap_or(true);
    Ok(Json(service.cursor_harness().launch_cursor(restart).await?))
}
