//! Diagnostics have no separate anonymous ingestion endpoint: samples are part
//! of device sync, and admin access uses the same guard as the rest of the panel.
use super::*;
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

pub async fn overview(
    State(app): State<App>,
    headers: HeaderMap,
    axum::extract::Query(period): axum::extract::Query<Period>,
) -> Response {
    // A prefixed monitor token is never accepted by management or device routes.
    if let Some(reader) = bearer_value(&headers).and_then(|v| v.strip_prefix("rcr-metrics-")) {
        let expected = app.diagnostics_reader.ok_or(StatusCode::UNAUTHORIZED)?;
        if !rcremote::crypto::ct_eq(&expected, &store::token_hash(reader)) {
            return Err(StatusCode::UNAUTHORIZED);
        }
    } else {
        require_admin(&app, &headers)?;
    }
    let hours = period.hours.unwrap_or(24);
    if !(1..=168).contains(&hours) {
        return Err(StatusCode::BAD_REQUEST);
    }
    let directory = app.directory.lock().unwrap();
    directory
        .store
        .telemetry_overview_hours(hours)
        .map(|v| ([(header::CACHE_CONTROL, "no-store")], Json(v)))
        .map_err(database_error)
}

pub async fn change(
    State(app): State<App>,
    headers: HeaderMap,
    Json(change): Json<Change>,
) -> Response {
    require_admin(&app, &headers)?;
    let directory = app.directory.lock().unwrap();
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
    db.audit(action, "admin", "", "");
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
