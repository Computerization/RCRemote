use super::{unix_time, Store};
use crate::directory::PolicyPatch;
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccountRole {
    Member,
    Vip,
    Owner,
}

impl AccountRole {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Member => "member",
            Self::Vip => "vip",
            Self::Owner => "owner",
        }
    }

    fn from_row(row: &Row<'_>, column: usize) -> rusqlite::Result<Self> {
        match row.get_ref(column)?.as_str()? {
            "member" => Ok(Self::Member),
            "vip" => Ok(Self::Vip),
            "owner" => Ok(Self::Owner),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccountStatus {
    Active,
    Suspended,
}

impl AccountStatus {
    pub(crate) fn suspended(self) -> bool {
        matches!(self, Self::Suspended)
    }
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeviceStatus {
    Online,
    Offline,
    Expired,
}

impl DeviceStatus {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Expired => "expired",
        }
    }
}

pub(crate) struct PageFilter {
    pub page: u64,
    pub page_size: u32,
    pub offset: i64,
    pub search: String,
    pub role: Option<AccountRole>,
}

#[derive(Serialize)]
pub(crate) struct Page<T> {
    pub items: Vec<T>,
    pub page: u64,
    pub page_size: u32,
    pub total: u64,
}

impl PageFilter {
    fn result<T>(&self, items: Vec<T>, total: u64) -> Page<T> {
        Page {
            items,
            page: self.page,
            page_size: self.page_size,
            total,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct DeviceRecord {
    pub id: String,
    github_id: String,
    login: String,
    name: String,
    role: AccountRole,
    status: DeviceStatus,
    pub online: bool,
    pub boot_only: bool,
    expires_at: u64,
    pub last_seen_at: Option<u64>,
    pub version: Option<String>,
    pub protocol: Option<u16>,
    pub can_host: Option<bool>,
}

#[derive(Serialize)]
pub(crate) struct AccountRecord {
    github_id: String,
    login: String,
    role: AccountRole,
    administrator: bool,
    status: AccountStatus,
    device_count: u64,
    online_device_count: u64,
}

#[derive(Serialize)]
pub(crate) struct DirectoryTotals {
    devices: DeviceTotals,
    users: AccountTotals,
}

#[derive(Serialize)]
struct DeviceTotals {
    total: u64,
    online: u64,
    offline: u64,
    expired: u64,
}

#[derive(Serialize)]
struct AccountTotals {
    total: u64,
    active: u64,
    suspended: u64,
    online: u64,
}

pub(crate) struct AccountsView<'a> {
    pub online_ids: &'a str,
    pub owner: Option<i64>,
    pub vip_ids: &'a str,
    pub now: u64,
}

const DEVICE_PAGE: &str = "
    WITH matching AS (
        SELECT d.id, d.account, a.login, d.name, d.expires_at, activity.seen_at,
            CASE WHEN d.account=?2 THEN 'owner'
                 WHEN d.account IN (SELECT value FROM json_each(?3)) THEN 'vip'
                 ELSE 'member' END AS role,
            CASE WHEN d.expires_at<=?4 THEN 'expired'
                 WHEN a.suspended=0 AND d.id IN (SELECT value FROM json_each(?1)) THEN 'online'
                 ELSE 'offline' END AS status
        FROM devices d JOIN accounts a USING (account)
        LEFT JOIN device_activity activity ON activity.id=d.id
        WHERE d.account BETWEEN coalesce(?5, 0) AND coalesce(?5, 9223372036854775807)
          AND (?6='' OR instr(lower(a.login),lower(?6))>0 OR instr(CAST(d.account AS TEXT),?6)>0
               OR instr(lower(d.name),lower(?6))>0 OR instr(d.id,lower(?6))>0)
    ) ";
const DEVICE_FILTER: &str =
    "FROM matching WHERE (?7 IS NULL OR status=?7) AND (?8 IS NULL OR role=?8)";

const ACCOUNT_PAGE: &str = "
    WITH online_accounts AS (
        SELECT d.account, count(*) AS device_count
        FROM json_each(?1) live CROSS JOIN devices d ON d.id=live.value
        WHERE d.expires_at>?4 GROUP BY d.account
    ), matching AS (
        SELECT a.account, a.login, a.suspended,
            CASE WHEN a.account=?2 THEN 'owner'
                 WHEN a.account IN (SELECT value FROM json_each(?3)) THEN 'vip'
                 ELSE 'member' END AS role,
            CASE WHEN a.suspended=1 THEN 0 ELSE coalesce(live.device_count, 0) END AS online_count
        FROM accounts a LEFT JOIN online_accounts live USING (account)
        WHERE (?5='' OR instr(lower(a.login),lower(?5))>0 OR instr(CAST(a.account AS TEXT),?5)>0)
    ) ";
const ACCOUNT_FILTER: &str = "FROM matching
    WHERE (?6 IS NULL OR suspended=?6) AND (?7 IS NULL OR role=?7)
      AND (?8 IS NULL OR (online_count>0)=?8)";

impl Store {
    pub(super) fn register_account(db: &Connection, account: u64, login: &str) -> rusqlite::Result<bool> {
        db.execute(
            "INSERT INTO accounts(account,login) VALUES (?,?)
             ON CONFLICT(account) DO UPDATE SET login=excluded.login WHERE accounts.suspended=0",
            params![account, login],
        ).map(|changed| changed != 0)
    }

    pub(crate) fn register_admin_account(&self, account: u64, login: &str) -> rusqlite::Result<bool> {
        Self::register_account(&self.0, account, login)
    }

    pub(crate) fn admin_account_active(&self, account: u64) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM accounts WHERE account=? AND suspended=0)",
            [account],
            |row| row.get(0),
        )
    }

    pub(super) fn initialize_accounts(db: &mut Connection) -> rusqlite::Result<()> {
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS accounts (
                account INTEGER PRIMARY KEY, login TEXT NOT NULL,
                suspended INTEGER NOT NULL DEFAULT 0 CHECK (suspended IN (0,1))
             );
             CREATE TABLE IF NOT EXISTS device_activity (id TEXT PRIMARY KEY, seen_at INTEGER NOT NULL);
             CREATE INDEX IF NOT EXISTS devices_account_id ON devices(account,id);
             CREATE INDEX IF NOT EXISTS devices_expires_at ON devices(expires_at);
             CREATE TRIGGER IF NOT EXISTS delete_device_activity AFTER DELETE ON devices BEGIN
                DELETE FROM device_activity WHERE id=OLD.id;
             END;
             INSERT INTO accounts (account,login)
             SELECT account,login FROM (
                SELECT d.account,d.login,
                    row_number() OVER (PARTITION BY d.account ORDER BY d.expires_at DESC,d.id DESC) AS newest
                FROM devices d WHERE NOT EXISTS (SELECT 1 FROM accounts a WHERE a.account=d.account)
             ) WHERE newest=1;",
        )?;
        tx.commit()
    }

    pub(crate) fn record_device_activity(&self, id: &str, seen_at: u64) {
        let result = self.0.execute(
            "INSERT INTO device_activity(id,seen_at)
                 SELECT ?,? WHERE EXISTS (SELECT 1 FROM devices WHERE id=?1)
                 ON CONFLICT(id) DO UPDATE SET seen_at=max(device_activity.seen_at,excluded.seen_at)",
            params![id, seen_at],
        );
        if let Err(error) = result {
            eprintln!("无法保存设备最后在线时间 / {error}");
        }
    }

    pub(crate) fn active_devices(&self, online_ids: &str) -> rusqlite::Result<Vec<(String, u64)>> {
        let mut statement = self.0.prepare_cached(
            "SELECT d.id,d.account FROM json_each(?) live CROSS JOIN devices d ON d.id=live.value
             JOIN accounts a USING (account) WHERE d.expires_at>? AND a.suspended=0",
        )?;
        let rows = statement.query_map(params![online_ids, unix_time()], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
        rows.collect()
    }

    pub(crate) fn device_page(
        &self,
        view: &AccountsView<'_>,
        filter: &PageFilter,
        github_id: Option<i64>,
        status: Option<DeviceStatus>,
    ) -> rusqlite::Result<Page<DeviceRecord>> {
        let tx = self.0.unchecked_transaction()?;
        let status = status.map(DeviceStatus::as_str);
        let role = filter.role.map(AccountRole::as_str);
        let args = [
            &view.online_ids as &dyn rusqlite::ToSql,
            &view.owner,
            &view.vip_ids,
            &view.now,
            &github_id,
            &filter.search,
            &status,
            &role,
        ];
        let total = tx
            .prepare_cached(&format!("{DEVICE_PAGE} SELECT count(*) {DEVICE_FILTER}"))?
            .query_row(args.as_slice(), |row| row.get(0))?;
        let mut items = Vec::new();
        if (filter.offset as u64) < total {
            let mut statement = tx.prepare_cached(&format!(
                "{DEVICE_PAGE} SELECT id,account,login,name,role,status,expires_at,seen_at
                 {DEVICE_FILTER} ORDER BY account,id LIMIT ?9 OFFSET ?10"
            ))?;
            let mut bindings = args.to_vec();
            bindings.extend([&filter.page_size as &dyn rusqlite::ToSql, &filter.offset]);
            let rows = statement.query_map(bindings.as_slice(), |row| {
                let status = match row.get_ref(5)?.as_str()? {
                    "online" => DeviceStatus::Online,
                    "offline" => DeviceStatus::Offline,
                    "expired" => DeviceStatus::Expired,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(DeviceRecord {
                    id: row.get(0)?,
                    github_id: row.get::<_, u64>(1)?.to_string(),
                    login: row.get(2)?,
                    name: row.get(3)?,
                    role: AccountRole::from_row(row, 4)?,
                    status,
                    online: matches!(status, DeviceStatus::Online),
                    boot_only: false,
                    expires_at: row.get(6)?,
                    last_seen_at: row.get(7)?,
                    version: None,
                    protocol: None,
                    can_host: None,
                })
            })?;
            items = rows.collect::<rusqlite::Result<_>>()?;
        }
        tx.commit()?;
        Ok(filter.result(items, total))
    }

    pub(crate) fn account_page(
        &self,
        view: &AccountsView<'_>,
        filter: &PageFilter,
        status: Option<AccountStatus>,
        online: Option<bool>,
        is_administrator: impl Fn(u64) -> bool,
    ) -> rusqlite::Result<Page<AccountRecord>> {
        let tx = self.0.unchecked_transaction()?;
        let suspended = status.map(AccountStatus::suspended);
        let role = filter.role.map(AccountRole::as_str);
        let args = [
            &view.online_ids as &dyn rusqlite::ToSql,
            &view.owner,
            &view.vip_ids,
            &view.now,
            &filter.search,
            &suspended,
            &role,
            &online,
        ];
        let total = tx
            .prepare_cached(&format!("{ACCOUNT_PAGE} SELECT count(*) {ACCOUNT_FILTER}"))?
            .query_row(args.as_slice(), |row| row.get(0))?;
        let mut items = Vec::new();
        if (filter.offset as u64) < total {
            let mut statement = tx.prepare_cached(&format!(
                "{ACCOUNT_PAGE} SELECT account,login,suspended,role,
                    (SELECT count(*) FROM devices d WHERE d.account=matching.account), online_count
                 {ACCOUNT_FILTER} ORDER BY account LIMIT ?9 OFFSET ?10"
            ))?;
            let mut bindings = args.to_vec();
            bindings.extend([&filter.page_size as &dyn rusqlite::ToSql, &filter.offset]);
            let rows = statement.query_map(bindings.as_slice(), |row| {
                let github_id = row.get::<_, u64>(0)?;
                Ok(AccountRecord {
                    github_id: github_id.to_string(),
                    administrator: is_administrator(github_id),
                    login: row.get(1)?,
                    status: if row.get::<_, bool>(2)? {
                        AccountStatus::Suspended
                    } else {
                        AccountStatus::Active
                    },
                    role: AccountRole::from_row(row, 3)?,
                    device_count: row.get(4)?,
                    online_device_count: row.get(5)?,
                })
            })?;
            items = rows.collect::<rusqlite::Result<_>>()?;
        }
        tx.commit()?;
        Ok(filter.result(items, total))
    }

    pub(crate) fn directory_totals(&self, online_ids: &str) -> rusqlite::Result<DirectoryTotals> {
        self.0.prepare_cached(
            "WITH live AS (
                SELECT count(*) AS devices, count(DISTINCT d.account) AS users
                FROM json_each(?1) live CROSS JOIN devices d ON d.id=live.value
                JOIN accounts a USING (account) WHERE d.expires_at>?2 AND a.suspended=0
             )
             SELECT (SELECT count(*) FROM devices), (SELECT count(*) FROM devices WHERE expires_at<=?2),
                    live.devices, (SELECT count(*) FROM accounts),
                    (SELECT count(*) FROM accounts WHERE suspended=1), live.users FROM live",
        )?.query_row(params![online_ids, unix_time()], |row| {
            let total: u64 = row.get(0)?;
            let expired: u64 = row.get(1)?;
            let online: u64 = row.get(2)?;
            let accounts: u64 = row.get(3)?;
            let suspended: u64 = row.get(4)?;
            Ok(DirectoryTotals {
                devices: DeviceTotals { total, online, offline: total - online - expired, expired },
                users: AccountTotals {
                    total: accounts,
                    active: accounts - suspended,
                    suspended,
                    online: row.get(5)?,
                },
            })
        })
    }

    pub(crate) fn update_account(
        &mut self,
        id: i64,
        status: Option<AccountStatus>,
        vip_change: Option<(AccountRole, &PolicyPatch)>,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current_status: Option<bool> = tx
            .query_row(
                "SELECT suspended FROM accounts WHERE account=?",
                [id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(current_status) = current_status else {
            return Ok(false);
        };
        let target = id.to_string();
        if let Some(status) = status.filter(|status| status.suspended() != current_status) {
            tx.execute(
                "UPDATE accounts SET suspended=? WHERE account=?",
                params![status.suspended(), id],
            )?;
            let action = if status.suspended() {
                "user_suspended"
            } else {
                "user_resumed"
            };
            Self::record(&tx, action, actor, &target, "")?;
        }
        if let Some((role, patch)) = vip_change {
            Self::write_policy_override(&tx, patch)?;
            let action = if matches!(role, AccountRole::Vip) {
                "user_vip_granted"
            } else {
                "user_vip_revoked"
            };
            Self::record(&tx, action, actor, &target, "")?;
        }
        tx.commit()?;
        Ok(true)
    }
}

#[cfg(test)]
mod tests;
