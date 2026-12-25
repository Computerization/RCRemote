use crate::directory::Node;
use crate::store::{QueueError, RelayUpdate};
use crate::{bearer, database_error, require_admin, App};
use axum::extract::{rejection::JsonRejection, Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use catalog::{Catalog, CatalogError};
use rcremote::crypto::ct_eq;
use rcremote::relay_update::{stable_version, RelayUpdateReply, RelayUpdateRequest};
use serde::Deserialize;

pub mod catalog;
#[cfg(test)]
mod tests;

type AdminError = (StatusCode, &'static str);

pub async fn versions(State(app): State<App>, headers: HeaderMap) -> impl IntoResponse {
    let result = match require_admin(&app, &headers) {
        Ok(_) => catalog::release_versions(&app.relay_catalog)
            .await
            .map(Json)
            .map_err(|error| {
                let status = match error {
                    catalog::ReleaseVersionsError::RateLimited => StatusCode::SERVICE_UNAVAILABLE,
                    _ => StatusCode::BAD_GATEWAY,
                };
                (status, error.message())
            }),
        Err(status) => Err((status, "需要组织管理员权限")),
    };
    ([(header::CACHE_CONTROL, "private, no-store")], result)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueRequest {
    version: String,
}

pub async fn poll(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(request): Json<RelayUpdateRequest>,
) -> Result<Json<RelayUpdateReply>, StatusCode> {
    let token = bearer(&headers)?;
    let mut directory = app.directory.lock().unwrap();
    let node = find_node(&directory.nodes, &id)
        .filter(|node| ct_eq(node.root_key.as_bytes(), token.as_bytes()))
        .ok_or(StatusCode::UNAUTHORIZED)?;
    if !node.config.allow_updates {
        return Ok(Json(RelayUpdateReply { command: None }));
    }
    let credential = node.credential_fingerprint();
    let installed = stable_version(&request.version).ok_or(StatusCode::BAD_REQUEST)?;
    let command = directory
        .store
        .poll_relay_update(&id, &credential, request, installed)
        .map_err(database_error)?;
    Ok(Json(RelayUpdateReply { command }))
}

pub async fn list(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<Json<Vec<RelayUpdate>>, StatusCode> {
    let directory = app.directory.lock().unwrap();
    crate::require_admin_locked(&app, &headers, &directory)?;
    directory.store.relay_updates()
        .map(Json)
        .map_err(database_error)
}

pub async fn queue(
    State(app): State<App>,
    Path(node): Path<String>,
    headers: HeaderMap,
    request: Result<Json<QueueRequest>, JsonRejection>,
) -> Result<Json<RelayUpdate>, AdminError> {
    require_admin(&app, &headers).map_err(|status| (status, "需要组织管理员权限"))?;
    let Json(request) = request.map_err(|error| (error.status(), "中继更新请求格式无效"))?;
    let version = Catalog::target_version(&request.version).map_err(catalog_error)?;
    {
        let directory = app.directory.lock().unwrap();
        let credential = require_opt_in(&directory.nodes, &node)?.credential_fingerprint();
        directory
            .store
            .check_relay_update_target(&node, &credential, version)
            .map_err(queue_error)?;
    }
    let catalog = Catalog::fetch(&app.relay_catalog, version)
        .await
        .map_err(catalog_error)?;
    let mut directory = app.directory.lock().unwrap();
    crate::require_admin_locked(&app, &headers, &directory)
        .map_err(|status| (status, "需要组织管理员权限"))?;
    let credential = require_opt_in(&directory.nodes, &node)?.credential_fingerprint();
    directory
        .store
        .queue_relay_update(&node, &credential, &catalog)
        .map(Json)
        .map_err(queue_error)
}

fn catalog_error(error: CatalogError) -> AdminError {
    let status = match error {
        CatalogError::Version => StatusCode::BAD_REQUEST,
        CatalogError::Missing => StatusCode::UNPROCESSABLE_ENTITY,
        CatalogError::Unavailable | CatalogError::Invalid => StatusCode::BAD_GATEWAY,
    };
    (status, error.message())
}

fn queue_error(error: QueueError) -> AdminError {
    match error {
        QueueError::NotPolled => (StatusCode::CONFLICT, "等待节点首次发送更新轮询"),
        QueueError::NotNewer => (StatusCode::CONFLICT, "目标版本须高于节点上报的已安装版本"),
        QueueError::Removing => (StatusCode::CONFLICT, "该中继节点正在移除"),
        QueueError::Database(error) => (database_error(error), "无法保存中继更新"),
    }
}

pub async fn cancel(
    State(app): State<App>,
    Path(node): Path<String>,
    headers: HeaderMap,
) -> Result<StatusCode, StatusCode> {
    let mut directory = app.directory.lock().unwrap();
    crate::require_admin_locked(&app, &headers, &directory)?;
    let credential = find_node(&directory.nodes, &node)
        .ok_or(StatusCode::NOT_FOUND)?
        .credential_fingerprint();
    if !directory
        .store
        .cancel_relay_update(&node, &credential)
        .map_err(|error| queue_error(error).0)?
    {
        return Err(StatusCode::NOT_FOUND);
    }
    Ok(StatusCode::NO_CONTENT)
}

pub fn require_opt_in<'a>(nodes: &'a [Node], id: &str) -> Result<&'a Node, AdminError> {
    let node = find_node(nodes, id).ok_or((StatusCode::NOT_FOUND, "找不到该中继节点"))?;
    if !node.config.allow_updates {
        return Err((StatusCode::FORBIDDEN, "该中继节点尚未开启 allow_updates"));
    }
    Ok(node)
}

pub(crate) fn find_node<'a>(nodes: &'a [Node], id: &str) -> Option<&'a Node> {
    nodes.iter().find(|node| node.config.public.id == id)
}
