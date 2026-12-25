//! Diagnostics have no separate anonymous ingestion endpoint: samples are part
//! of device sync, and aggregate reads accept scoped management credentials.
use super::*;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::Query;
type Response = Result<
    (
        [(header::HeaderName, &'static str); 1],
        Json<serde_json::Value>,
    ),
    StatusCode,
>;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    enabled: Option<bool>,
    clear: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Period {
    hours: Option<u32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CodecFilter {
    device: Option<String>,
    before: Option<i64>,
}

impl CodecFilter {
    fn device(&self) -> Result<Option<&str>, StatusCode> {
        let device = self
            .device
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        if device.is_some_and(|name| name.chars().count() > 128) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(device)
    }
}

pub async fn codecs(
    State(app): State<App>,
    headers: HeaderMap,
    filter: Result<Query<CodecFilter>, QueryRejection>,
) -> Response {
    let directory = app.directory.lock().unwrap();
    crate::require_admin_locked(&app, &headers, &directory)?;
    let Query(filter) = filter.map_err(|error| error.status())?;
    if filter.before.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    directory
        .store
        .codec_diagnostics(filter.device()?)
        .map(|v| ([(header::CACHE_CONTROL, "no-store")], Json(v)))
        .map_err(database_error)
}

pub async fn logs(
    State(app): State<App>,
    headers: HeaderMap,
    filter: Result<Query<CodecFilter>, QueryRejection>,
) -> Response {
    let directory = app.directory.lock().unwrap();
    crate::require_admin_locked(&app, &headers, &directory)?;
    let Query(filter) = filter.map_err(|error| error.status())?;
    if filter.before.is_some_and(|before| before <= 0) {
        return Err(StatusCode::BAD_REQUEST);
    }
    directory
        .store
        .diagnostic_logs(filter.device()?, filter.before)
        .map(|v| ([(header::CACHE_CONTROL, "no-store")], Json(v)))
        .map_err(database_error)
}

pub async fn overview(
    State(app): State<App>,
    headers: HeaderMap,
    period: Result<Query<Period>, QueryRejection>,
) -> Response {
    let directory = app.directory.lock().unwrap();
    management_reader(&app, &headers, &directory)?;
    let Query(period) = period.map_err(|error| error.status())?;
    let hours = period.hours.unwrap_or(24);
    if !(1..=168).contains(&hours) {
        return Err(StatusCode::BAD_REQUEST);
    }
    directory
        .store
        .telemetry_overview_hours(hours)
        .map(|v| ([(header::CACHE_CONTROL, "no-store")], Json(v)))
        .map_err(database_error)
}

pub async fn change(
    State(app): State<App>,
    headers: HeaderMap,
    change: Result<Json<Change>, JsonRejection>,
) -> Response {
    let directory = app.directory.lock().unwrap();
    let actor = crate::admin_audit_actor(crate::require_admin_locked(&app, &headers, &directory)?);
    let Json(change) = change.map_err(|error| error.status())?;
    let db = &directory.store;
    let action = match (change.enabled, change.clear) {
        (Some(value), None) => {
            db.set_telemetry(value).map_err(database_error)?;
            if value {
                "telemetry_enabled"
            } else {
                "telemetry_disabled"
            }
        }
        (None, Some(true)) => {
            db.clear_telemetry().map_err(database_error)?;
            "telemetry_cleared"
        }
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    db.audit(action, &actor, "", "");
    db.telemetry_overview()
        .map(|v| ([(header::CACHE_CONTROL, "no-store")], Json(v)))
        .map_err(database_error)
}

pub async fn expire(app: App) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        if let Err(error) = app
            .directory
            .lock()
            .unwrap()
            .store
            .prune_telemetry(store::unix_time())
        {
            database_error(error);
        }
    }
}
