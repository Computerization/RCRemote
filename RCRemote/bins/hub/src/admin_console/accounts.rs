use crate::directory::AccountPatchError;
use crate::store::accounts::{AccountRole, AccountStatus, DeviceStatus, PageFilter};
use crate::{admin_audit_actor, database_error, require_admin, require_admin_locked, App};
use axum::extract::{
    rejection::{JsonRejection, QueryRejection},
    Path, Query, State,
};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::Json;
use serde::Deserialize;
use std::time::Instant;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery<S> {
    page: Option<u64>,
    page_size: Option<u32>,
    q: Option<String>,
    status: Option<S>,
    role: Option<AccountRole>,
    github_id: Option<String>,
    presence: Option<Presence>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Presence {
    Online,
    Offline,
}

impl<S> ListQuery<S> {
    fn page_filter(&self) -> Result<PageFilter, StatusCode> {
        let page = self.page.unwrap_or(1);
        let page_size = self.page_size.unwrap_or(50);
        if !(1..=200).contains(&page_size) {
            return Err(StatusCode::BAD_REQUEST);
        }
        let offset = page
            .checked_sub(1)
            .and_then(|page| page.checked_mul(u64::from(page_size)))
            .and_then(|offset| i64::try_from(offset).ok())
            .ok_or(StatusCode::BAD_REQUEST)?;
        let search = self.q.as_deref().unwrap_or_default().trim();
        if search.chars().count() > 256 || search.chars().any(char::is_control) {
            return Err(StatusCode::BAD_REQUEST);
        }
        Ok(PageFilter {
            page,
            page_size,
            offset,
            search: search.into(),
            role: self.role,
        })
    }
}

fn github_id(raw: &str) -> Result<i64, StatusCode> {
    raw.parse::<i64>()
        .ok()
        .filter(|id| *id > 0 && raw.bytes().all(|byte| byte.is_ascii_digit()))
        .ok_or(StatusCode::BAD_REQUEST)
}

pub(super) async fn devices(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<ListQuery<DeviceStatus>>, QueryRejection>,
) -> Result<impl IntoResponse, StatusCode> {
    require_admin(&app, &headers)?;
    let Query(query) = query.map_err(|error| error.status())?;
    if query.presence.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let filters = query.page_filter()?;
    let github_id = query.github_id.as_deref().map(github_id).transpose()?;
    let page = app
        .directory
        .lock()
        .unwrap()
        .admin_device_page(&filters, github_id, query.status, Instant::now())
        .map_err(database_error)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)))
}

pub(super) async fn users(
    State(app): State<App>,
    headers: HeaderMap,
    query: Result<Query<ListQuery<AccountStatus>>, QueryRejection>,
) -> Result<impl IntoResponse, StatusCode> {
    let directory = app.directory.lock().unwrap();
    require_admin_locked(&app, &headers, &directory)?;
    let Query(query) = query.map_err(|error| error.status())?;
    if query.github_id.is_some() {
        return Err(StatusCode::BAD_REQUEST);
    }
    let filters = query.page_filter()?;
    let online = query
        .presence
        .map(|presence| matches!(presence, Presence::Online));
    let page = directory
        .admin_account_page(&filters, query.status, online, Instant::now(), |id| {
            app.is_administrator(&directory, id)
        })
        .map_err(database_error)?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(page)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AccountPatch {
    role: Option<AccountRole>,
    status: Option<AccountStatus>,
}

pub(super) async fn patch_user(
    State(app): State<App>,
    headers: HeaderMap,
    Path(id): Path<String>,
    request: Result<Json<AccountPatch>, JsonRejection>,
) -> Result<StatusCode, StatusCode> {
    let mut directory = app.directory.lock().unwrap();
    let account = require_admin_locked(&app, &headers, &directory)?;
    let id = github_id(&id)?;
    let Json(patch) = request.map_err(|error| error.status())?;
    if patch.role.is_none() && patch.status.is_none() {
        return Err(StatusCode::BAD_REQUEST);
    }
    if account == Some(id as u64) && matches!(patch.role, Some(AccountRole::Vip)) {
        return Err(StatusCode::FORBIDDEN);
    }
    directory
        .patch_admin_account(
            id,
            patch.role,
            patch.status,
            Instant::now(),
            &admin_audit_actor(account),
        )
        .map_err(|error| match error {
            AccountPatchError::NotFound => StatusCode::NOT_FOUND,
            AccountPatchError::Owner => StatusCode::CONFLICT,
            AccountPatchError::Database(error) => database_error(error),
        })?;
    if matches!(patch.status, Some(AccountStatus::Suspended)) {
        app.admin_logins.revoke_account(id as u64);
    }
    Ok(StatusCode::NO_CONTENT)
}
