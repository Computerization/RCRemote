use crate::directory::{PolicyPatch, PolicyPatchError, RelayPatch, RelayPatchError};
use crate::{admin_audit_actor, database_error, require_admin, require_admin_locked, App};
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    Path, Query, State,
};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::time::Instant;

mod accounts;
mod login;
pub(crate) use login::AdminLogins;
#[cfg(test)]
mod tests;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/login", post(login::begin))
        .route("/login/poll", post(login::poll))
        .route("/logout", post(login::logout))
        .route("/console", get(index))
        .route("/console/panel.css", get(styles))
        .route("/console/panel.js", get(script))
        .route("/console/login.js", get(login_script))
        .route("/console/directory.js", get(directory_script))
        .route("/console/list-collapse.js", get(list_collapse_script))
        .route("/overview", get(overview))
        .route("/devices", get(accounts::devices))
        .route("/devices/{device}", delete(revoke_device))
        .route("/devices/{device}/disconnect", post(disconnect_device))
        .route("/users", get(accounts::users))
        .route("/users/{github_id}", patch(accounts::patch_user))
        .route("/sessions/{id}", delete(terminate_session))
        .route("/relays/{node}", patch(patch_relay))
        .route("/relays/{node}/removal/prepare", post(crate::relay_removals::prepare))
        .route("/relays/{node}/removal", post(crate::relay_removals::queue))
        .route("/policy", patch(patch_policy))
}

async fn index(State(app): State<App>) -> impl IntoResponse {
    asset(&app, "text/html", include_str!("../ui/index.html"))
}

async fn styles(State(app): State<App>) -> impl IntoResponse {
    asset(&app, "text/css", include_str!("../ui/panel.css"))
}

async fn script(State(app): State<App>) -> impl IntoResponse {
    asset(&app, "text/javascript", include_str!("../ui/panel.js"))
}

async fn login_script(State(app): State<App>) -> impl IntoResponse {
    asset(&app, "text/javascript", include_str!("../ui/login.js"))
}

async fn directory_script(State(app): State<App>) -> impl IntoResponse {
    asset(&app, "text/javascript", include_str!("../ui/directory.js"))
}

async fn list_collapse_script(State(app): State<App>) -> impl IntoResponse {
    asset(&app, "text/javascript", include_str!("../ui/list-collapse.js"))
}

fn asset(app: &App, mime: &str, content: &'static str) -> axum::response::Response {
    if !app.admin_enabled(&app.directory.lock().unwrap()) {
        return StatusCode::NOT_FOUND.into_response();
    }
    (
        [
            (header::CONTENT_TYPE, format!("{mime}; charset=utf-8")),
            (header::CACHE_CONTROL, "no-store".into()),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".into()),
            (header::REFERRER_POLICY, "no-referrer".into()),
            (
                header::CONTENT_SECURITY_POLICY,
                "default-src 'none'; style-src 'self'; script-src 'self'; connect-src 'self'; \
                 frame-ancestors 'none'; base-uri 'none'; form-action 'none'"
                    .into(),
            ),
        ],
        content,
    )
        .into_response()
}

#[derive(Serialize)]
struct Overview<'a> {
    version: &'static str,
    #[serde(flatten)]
    policy: crate::directory::AdminPolicy,
    presets_kbps: &'a [u32],
    relays: Vec<crate::directory::NodeStatus<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<Vec<crate::directory::AdminDevice>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    totals: Option<crate::store::accounts::DirectoryTotals>,
    sessions: Vec<crate::directory::AdminSession<'a>>,
    audit: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct OverviewQuery {
    #[serde(default)]
    compact: bool,
}

async fn overview(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<OverviewQuery>, QueryRejection>,
) -> Result<impl IntoResponse, StatusCode> {
    require_admin(&app, &headers)?;
    let Query(query) = query.map_err(|error| error.status())?;
    let directory = app.directory.lock().unwrap();
    let now = Instant::now();
    let snapshot = Overview {
        version: rcremote::VERSION_STR,
        policy: directory.admin_policy(),
        presets_kbps: directory.policy_presets_kbps(),
        relays: directory.node_status(),
        devices: (!query.compact)
            .then(|| directory.admin_devices())
            .transpose()
            .map_err(database_error)?,
        totals: query.compact
            .then(|| directory.admin_directory_totals(now))
            .transpose()
            .map_err(database_error)?,
        sessions: directory.admin_sessions(now),
        audit: directory.store.recent_audit().map_err(database_error)?,
    };
    Ok((
        [(header::CACHE_CONTROL, "no-store")],
        Json(snapshot).into_response(),
    ))
}

async fn revoke_device(
    State(app): State<App>,
    headers: HeaderMap,
    Path(device): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let mut directory = app.directory.lock().unwrap();
    let actor = admin_audit_actor(require_admin_locked(&app, &headers, &directory)?);
    validate_id(&device)?;
    mutation_result(directory.revoke_device(&device, Instant::now(), &actor))
}

async fn disconnect_device(
    State(app): State<App>,
    headers: HeaderMap,
    Path(device): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let mut directory = app.directory.lock().unwrap();
    let actor = admin_audit_actor(require_admin_locked(&app, &headers, &directory)?);
    validate_id(&device)?;
    mutation_result(directory.disconnect_device(&device, Instant::now(), &actor))
}

async fn terminate_session(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<StatusCode, StatusCode> {
    let mut directory = app.directory.lock().unwrap();
    let actor = admin_audit_actor(require_admin_locked(&app, &headers, &directory)?);
    validate_id(&id)?;
    mutation_result(directory.terminate_session(&id, Instant::now(), &actor))
}

fn validate_id(id: &str) -> Result<(), StatusCode> {
    if rcremote::relay::valid_secret(id) {
        Ok(())
    } else {
        Err(StatusCode::BAD_REQUEST)
    }
}

fn mutation_result(changed: rusqlite::Result<bool>) -> Result<StatusCode, StatusCode> {
    if changed.map_err(database_error)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}

async fn patch_relay(
    State(app): State<App>,
    headers: HeaderMap,
    Path(node): Path<String>,
    request: Result<Json<RelayPatch>, JsonRejection>,
) -> Result<StatusCode, (StatusCode, &'static str)> {
    let mut directory = app.directory.lock().unwrap();
    let actor = admin_audit_actor(
        require_admin_locked(&app, &headers, &directory)
            .map_err(|status| (status, "需要组织管理员权限"))?,
    );
    let Json(patch) = request.map_err(|error| (error.status(), "中继配置格式无效"))?;
    directory
        .patch_relay(&node, patch, &actor)
        .map_err(|error| match error {
            RelayPatchError::NotFound => (StatusCode::NOT_FOUND, "找不到该中继节点"),
            RelayPatchError::Removing => (StatusCode::CONFLICT, "该中继节点正在移除"),
            RelayPatchError::Invalid(message) => (StatusCode::BAD_REQUEST, message),
            RelayPatchError::Database(error) => (database_error(error), "无法保存中继配置"),
        })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn patch_policy(
    State(app): State<App>,
    headers: HeaderMap,
    request: Result<Json<PolicyPatch>, JsonRejection>,
) -> Result<StatusCode, (StatusCode, String)> {
    let mut directory = app.directory.lock().unwrap();
    let account = require_admin_locked(&app, &headers, &directory)
        .map_err(|status| (status, "需要组织管理员权限".into()))?;
    let Json(patch) = request.map_err(|error| (error.status(), "组织策略格式无效".into()))?;
    directory
        .patch_policy(patch, account, &admin_audit_actor(account))
        .map_err(|error| match error {
            PolicyPatchError::SelfVipGrant => (StatusCode::FORBIDDEN, "不能给自己的账号授予 VIP 档位".into()),
            PolicyPatchError::Invalid(message) => (StatusCode::BAD_REQUEST, message),
            PolicyPatchError::Database(error) => (database_error(error), "无法保存组织策略".into()),
        })?;
    Ok(StatusCode::NO_CONTENT)
}
