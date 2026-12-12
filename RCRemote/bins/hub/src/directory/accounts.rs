use super::{Directory, OFFLINE_AFTER};
use crate::directory::PolicyPatch;
use crate::store::accounts::{
    AccountRecord, AccountRole, AccountStatus, AccountsView, DeviceRecord, DeviceStatus,
    DirectoryTotals, Page, PageFilter,
};
use crate::store::unix_time;
use std::collections::HashSet;
use std::time::Instant;

#[derive(Debug)]
pub(crate) enum AccountPatchError {
    NotFound,
    Owner,
    Database(rusqlite::Error),
}

impl Directory {
    fn online_ids(&self, now: Instant) -> String {
        let unix_now = unix_time();
        let ids: HashSet<_> = self
            .sessions
            .iter()
            .filter(|(_, session)| now.saturating_duration_since(session.updated) < OFFLINE_AFTER)
            .map(|(id, _)| id)
            .chain(
                self.boot_leases
                    .iter()
                    .filter(|(_, lease)| lease.live(now, unix_now))
                    .map(|(id, _)| id),
            )
            .collect();
        serde_json::to_string(&ids).expect("device IDs serialize as strings")
    }

    fn accounts_view<'a>(&self, online_ids: &'a str, vip_ids: &'a str) -> AccountsView<'a> {
        AccountsView {
            online_ids,
            owner: self
                .relay_policy
                .accounts
                .owner_github_user
                .and_then(|id| i64::try_from(id).ok()),
            vip_ids,
            now: unix_time(),
        }
    }

    fn vip_ids(&self) -> String {
        serde_json::to_string(&self.relay_policy.accounts.vip_github_users)
            .expect("GitHub IDs serialize as integers")
    }

    pub(crate) fn admin_device_page(
        &self,
        filters: &PageFilter,
        github_id: Option<i64>,
        status: Option<DeviceStatus>,
        now: Instant,
    ) -> rusqlite::Result<Page<DeviceRecord>> {
        let online = self.online_ids(now);
        let vips = self.vip_ids();
        let view = self.accounts_view(&online, &vips);
        let mut page = self.store.device_page(&view, filters, github_id, status)?;
        let unix_now = unix_time();
        for device in page.items.iter_mut().filter(|device| device.online) {
            if let Some(session) = self
                .sessions
                .get(&device.id)
                .filter(|session| now.saturating_duration_since(session.updated) < OFFLINE_AFTER)
            {
                device.last_seen_at = device.last_seen_at.max(Some(session.seen_at));
                device.version = Some(session.device.version.clone());
                device.protocol = Some(session.device.protocol);
                device.can_host = Some(session.device.can_host);
            } else if let Some(lease) = self
                .boot_leases
                .get(&device.id)
                .filter(|lease| lease.live(now, unix_now))
            {
                device.boot_only = true;
                device.last_seen_at = device.last_seen_at.max(Some(lease.seen_at));
            }
        }
        Ok(page)
    }

    pub(crate) fn admin_account_page(
        &self,
        filters: &PageFilter,
        status: Option<AccountStatus>,
        online: Option<bool>,
        now: Instant,
        is_administrator: impl Fn(u64) -> bool,
    ) -> rusqlite::Result<Page<AccountRecord>> {
        let online_ids = self.online_ids(now);
        let vips = self.vip_ids();
        self.store.account_page(
            &self.accounts_view(&online_ids, &vips),
            filters,
            status,
            online,
            is_administrator,
        )
    }

    pub(crate) fn admin_directory_totals(&self, now: Instant) -> rusqlite::Result<DirectoryTotals> {
        self.store.directory_totals(&self.online_ids(now))
    }

    pub(crate) fn patch_admin_account(
        &mut self,
        id: i64,
        role: Option<AccountRole>,
        status: Option<AccountStatus>,
        now: Instant,
        actor: &str,
    ) -> Result<(), AccountPatchError> {
        let account = id as u64;
        let accounts = &self.relay_policy.accounts;
        if accounts.owner_github_user == Some(account) || matches!(role, Some(AccountRole::Owner)) {
            return Err(AccountPatchError::Owner);
        }
        let vip_change = role.and_then(|role| {
            let target_vip = matches!(role, AccountRole::Vip);
            let is_vip = accounts.vip_github_users.contains(&account);
            (is_vip != target_vip).then(|| {
                let mut vips = accounts.vip_github_users.clone();
                if target_vip {
                    vips.insert(account);
                } else {
                    vips.remove(&account);
                }
                let patch = PolicyPatch::with_vips(&vips);
                (role, vips, patch)
            })
        });
        let found = self
            .store
            .update_account(
                id,
                status,
                vip_change.as_ref().map(|(role, _, patch)| (*role, patch)),
                actor,
            )
            .map_err(AccountPatchError::Database)?;
        if !found {
            return Err(AccountPatchError::NotFound);
        }
        if let Some((_, vips, _)) = vip_change {
            self.relay_policy.accounts.vip_github_users = vips;
        }
        if matches!(status, Some(AccountStatus::Suspended)) {
            let devices: HashSet<_> = self
                .sessions
                .iter()
                .filter_map(|(id, session)| (session.owner == account).then(|| id.clone()))
                .collect();
            self.end_admin_links(now, |link| {
                devices.contains(&link.controller) || devices.contains(&link.host)
            });
            self.sessions.retain(|id, _| !devices.contains(id));
            self.forget_account_device_updates(account);
            self.boot_leases.retain(|_, lease| lease.device.account != account);
            self.tick(now);
        }
        Ok(())
    }
}
