use crate::directory::{RemovalAction, RemovalError};
use crate::{bearer, database_error, require_admin_locked, App};
use axum::extract::{rejection::JsonRejection, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::{Deserialize, Serialize};
use std::time::Instant;

type ApiError = (StatusCode, &'static str);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Confirmation {
    confirmation: String,
}

#[derive(Serialize)]
pub(crate) struct Reply {
    job: Option<String>,
}

pub(crate) async fn prepare(
    State(app): State<App>,
    Path(node): Path<String>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    let mut directory = app.directory.lock().unwrap();
    require_admin_locked(&app, &headers, &directory)
        .map_err(|status| (status, "需要组织管理员权限"))?;
    let confirmation = directory
        .prepare_relay_removal(&node, Instant::now())
        .map_err(api_error)?;
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(Confirmation { confirmation }),
    ))
}

pub(crate) async fn queue(
    State(app): State<App>,
    Path(node): Path<String>,
    headers: HeaderMap,
    request: Result<Json<Confirmation>, JsonRejection>,
) -> Result<StatusCode, ApiError> {
    let mut directory = app.directory.lock().unwrap();
    let actor = crate::admin_audit_actor(
        require_admin_locked(&app, &headers, &directory)
            .map_err(|status| (status, "需要组织管理员权限"))?,
    );
    let Json(request) = request.map_err(|error| (error.status(), "删除确认格式无效"))?;
    directory
        .queue_relay_removal(&node, &request.confirmation, Instant::now(), &actor)
        .map_err(api_error)?;
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) async fn relay_action(
    State(app): State<App>,
    Path(node): Path<String>,
    headers: HeaderMap,
    request: Result<Json<RemovalAction>, JsonRejection>,
) -> Result<Json<Reply>, ApiError> {
    let key = bearer(&headers).map_err(|status| (status, "需要中继节点密钥"))?;
    let Json(action) = request.map_err(|error| (error.status(), "中继移除请求格式无效"))?;
    let job = app
        .directory
        .lock()
        .unwrap()
        .relay_removal(&node, key, action, Instant::now())
        .map_err(api_error)?;
    Ok(Json(Reply { job }))
}

fn api_error(error: RemovalError) -> ApiError {
    match error {
        RemovalError::NotFound => (StatusCode::NOT_FOUND, "找不到该中继节点"),
        RemovalError::Unauthorized => (StatusCode::UNAUTHORIZED, "中继节点密钥无效"),
        RemovalError::NotReady => (StatusCode::CONFLICT, "中继节点尚未报告可远程清理"),
        RemovalError::InProgress => (StatusCode::CONFLICT, "该中继节点已安排移除"),
        RemovalError::Confirmation => (StatusCode::CONFLICT, "删除确认无效或已过期，请重新确认"),
        RemovalError::WrongJob => (StatusCode::CONFLICT, "移除任务无效或状态已变化"),
        RemovalError::Busy => (StatusCode::CONFLICT, "等待中继节点空闲"),
        RemovalError::Database(error) => (database_error(error), "无法保存中继节点移除状态"),
    }
}
