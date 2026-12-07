use crate::{database_error, require_admin, App};
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{delete, get};
use axum::{Json, Router};
use serde::Serialize;

#[cfg(test)]
mod tests;

pub(crate) fn routes() -> Router<App> {
    Router::new()
        .route("/console", get(index))
        .route("/console/panel.css", get(styles))
        .route("/console/panel.js", get(script))
        .route("/overview", get(overview))
        .route("/devices/{device}", delete(revoke_device))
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

fn asset(app: &App, mime: &str, content: &'static str) -> axum::response::Response {
    if app.admin_hash.is_none() {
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
    relays: Vec<crate::directory::NodeStatus<'a>>,
    devices: Vec<crate::directory::AdminDevice>,
    audit: Vec<serde_json::Value>,
}

async fn overview(
    State(app): State<App>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, StatusCode> {
    require_admin(&app, &headers)?;
    let directory = app.directory.lock().unwrap();
    let snapshot = Overview {
        version: rcremote::VERSION_STR,
        policy: directory.admin_policy(),
        relays: directory.node_status(),
        devices: directory.admin_devices().map_err(database_error)?,
        audit: directory.store.recent_audit().map_err(database_error)?,
    };
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(snapshot).into_response()))
}

async fn revoke_device(
    State(app): State<App>,
    headers: HeaderMap,
    Path(device): Path<String>,
) -> Result<StatusCode, StatusCode> {
    require_admin(&app, &headers)?;
    if !rcremote::relay::valid_secret(&device) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let revoked = app
        .directory
        .lock()
        .unwrap()
        .store
        .revoke(&device, "device_revoked")
        .map_err(database_error)?;
    if revoked {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(StatusCode::NOT_FOUND)
    }
}
