use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) mod accounts;
mod policy_override;
mod telemetry;
mod relay_overrides;
mod relay_removals;
mod relay_updates;
pub(crate) use relay_removals::{relay_revocation, RemovalJob, RemovalState};
pub use relay_updates::{QueueError, RelayUpdate};

pub const SESSION_SECONDS: u64 = 30 * 24 * 60 * 60;

pub fn unix_time() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub fn token_hash(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

#[derive(Serialize)]
pub struct Identity {
    pub id: String,
    #[serde(skip)]
    pub host_epoch: Option<String>,
    pub account: u64,
    pub login: String,
    pub name: String,
    pub expires_at: u64,
}

pub struct Store(Connection);

pub(crate) enum TokenRotation {
    Rotated(String),
    Unchanged,
    Unauthorized,
    Conflict,
}

impl Store {
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let mut db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(2))?;
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS devices (
                id TEXT PRIMARY KEY, account INTEGER NOT NULL, login TEXT NOT NULL,
                name TEXT NOT NULL, expires_at INTEGER NOT NULL, token_hash BLOB NOT NULL UNIQUE
             );
             CREATE TABLE IF NOT EXISTS audit (
                seq INTEGER PRIMARY KEY, at INTEGER NOT NULL, action TEXT NOT NULL,
                actor TEXT NOT NULL, target TEXT NOT NULL, node TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_overrides (
                node TEXT PRIMARY KEY, settings TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_removals (
                node TEXT PRIMARY KEY, job TEXT NOT NULL, credential BLOB NOT NULL,
                state TEXT NOT NULL CHECK (state IN ('queued','cleaning','failed')), detail TEXT
             );
             CREATE TABLE IF NOT EXISTS relay_revocations (
                fingerprint BLOB PRIMARY KEY
             );
             CREATE TABLE IF NOT EXISTS relay_removal_receipts (
                fingerprint BLOB PRIMARY KEY
             );
             CREATE TABLE IF NOT EXISTS relay_policy_override (
                id INTEGER PRIMARY KEY CHECK (id=1), settings TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_update_nodes (
                node TEXT PRIMARY KEY, asset TEXT NOT NULL, installed_version TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS relay_updates (
                node TEXT PRIMARY KEY, asset TEXT NOT NULL, id TEXT NOT NULL, version TEXT NOT NULL,
                sha256 TEXT NOT NULL, size INTEGER NOT NULL, state TEXT NOT NULL, detail TEXT,
                queued_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
             );",
        )?;
        {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS device_host_epochs (
                    device_id TEXT PRIMARY KEY, host_epoch TEXT NOT NULL
                 );",
            )?;
            let has_epoch = {
                let mut columns = tx.prepare("PRAGMA table_info(devices)")?;
                let names = columns.query_map([], |row| row.get::<_, String>(1))?;
                let mut found = false;
                for name in names {
                    found |= name? == "host_epoch";
                }
                found
            };
            if has_epoch {
                let conflict: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM devices d JOIN device_host_epochs e ON e.device_id=d.id
                     WHERE d.host_epoch IS NOT NULL AND d.host_epoch != e.host_epoch)",
                    [],
                    |row| row.get(0),
                )?;
                if conflict {
                    return Err(rusqlite::Error::SqliteFailure(
                        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
                        Some("conflicting device epochs; migration aborted".into()),
                    ));
                }
                tx.execute(
                    "INSERT INTO device_host_epochs(device_id,host_epoch)
                     SELECT id,host_epoch FROM devices WHERE host_epoch IS NOT NULL
                     ON CONFLICT(device_id) DO NOTHING",
                    [],
                )?;
                tx.execute("ALTER TABLE devices DROP COLUMN host_epoch", [])?;
            }
            tx.execute_batch(
                "CREATE TRIGGER IF NOT EXISTS delete_device_host_epoch AFTER DELETE ON devices BEGIN
                    DELETE FROM device_host_epochs WHERE device_id=OLD.id;
                 END;",
            )?;
            tx.commit()?;
        }
        Self::initialize_accounts(&mut db)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS forced_signouts (
                digest BLOB PRIMARY KEY, expires_at INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS device_inventory (
                id TEXT PRIMARY KEY, version TEXT NOT NULL, protocol INTEGER NOT NULL,
                can_host INTEGER NOT NULL, hardware TEXT
             );
             CREATE TRIGGER IF NOT EXISTS delete_device_inventory AFTER DELETE ON devices BEGIN
                DELETE FROM device_inventory WHERE id=OLD.id;
             END;"
        )?;
        let store = Self(db);
        store.init_telemetry()?;
        Ok(store)
    }

    pub fn user(&self, hash: &[u8; 32]) -> rusqlite::Result<Option<Identity>> {
        self.token_identity(hash, false)
    }

    pub(crate) fn logout_identity(&self, hash: &[u8; 32]) -> rusqlite::Result<Option<Identity>> {
        self.token_identity(hash, true)
    }

    fn token_identity(
        &self,
        hash: &[u8; 32],
        allow_suspended: bool,
    ) -> rusqlite::Result<Option<Identity>> {
        self.0
            .prepare_cached(
                "SELECT d.id, d.account, a.login, d.name, d.expires_at, e.host_epoch
                 FROM devices d JOIN accounts a USING (account)
                 LEFT JOIN device_host_epochs e ON e.device_id=d.id
                 WHERE d.token_hash=? AND d.expires_at>? AND (a.suspended=0 OR ?)",
            )?
            .query_row(params![hash, unix_time(), allow_suspended], Self::identity)
            .optional()
    }

    pub fn devices(&self) -> rusqlite::Result<Vec<Identity>> {
        let mut statement = self.0.prepare(
            "SELECT d.id,d.account,d.login,d.name,d.expires_at,e.host_epoch
             FROM devices d LEFT JOIN device_host_epochs e ON e.device_id=d.id
             WHERE d.expires_at>? ORDER BY d.account,d.name,d.id",
        )?;
        let records = statement.query_map([unix_time()], Self::identity)?;
        records.collect()
    }

    pub(crate) fn save_inventory(&self, id: &str, request: &rcremote::hub::SyncRequest, can_host: bool) -> rusqlite::Result<()> {
        let hardware = request.device_cards.as_ref().and_then(|cards| cards.hardware.as_ref())
            .filter(|h| [&h.platform, &h.cpu, &h.gpu, &h.display].iter().all(|s| s.len() <= 256 && !s.chars().any(char::is_control)))
            .and_then(|h| serde_json::to_string(h).ok());
        let version: String = request.version.chars().filter(|c| !c.is_control()).take(32).collect();
        self.0.execute(
            "INSERT INTO device_inventory VALUES(?,?,?,?,?)
             ON CONFLICT(id) DO UPDATE SET version=excluded.version, protocol=excluded.protocol,
             can_host=excluded.can_host, hardware=coalesce(excluded.hardware,device_inventory.hardware)",
            params![id, version, request.protocol, can_host, hardware],
        )?;
        Ok(())
    }

    pub(crate) fn owned_device(&self, account: u64, id: &str) -> rusqlite::Result<Option<rcremote::hub::DeviceDetails>> {
        self.0.query_row(
            "SELECT d.name,a.seen_at,i.version,i.protocol,i.can_host,i.hardware FROM devices d
             LEFT JOIN device_activity a ON a.id=d.id LEFT JOIN device_inventory i ON i.id=d.id
             WHERE d.account=? AND d.id=? AND d.expires_at>?",
            params![account, id, unix_time()],
            |row| Ok(rcremote::hub::DeviceDetails {
                id: id.to_owned(), name: row.get(0)?, last_seen: row.get(1)?, online: false,
                version: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                protocol: row.get(3)?, can_host: row.get(4)?,
                hardware: row.get::<_, Option<String>>(5)?.and_then(|s| serde_json::from_str(&s).ok()),
            }),
        ).optional()
    }

    pub(crate) fn seen_account_devices(
        &self,
        account: u64,
        except: &str,
    ) -> rusqlite::Result<Vec<rcremote::hub::OfflineDevice>> {
        let mut statement = self.0.prepare_cached(
            "SELECT d.id, d.name FROM devices d JOIN device_activity activity ON activity.id=d.id
             WHERE d.account=? AND d.id<>? AND d.expires_at>? ORDER BY d.name, d.id",
        )?;
        let devices = statement.query_map(params![account, except, unix_time()], |row| {
            Ok(rcremote::hub::OfflineDevice { id: row.get(0)?, name: row.get(1)? })
        })?;
        devices.collect()
    }

    pub(crate) fn boot_device(&self, id: &str) -> rusqlite::Result<Option<Identity>> {
        self.0
            .prepare_cached(
                "SELECT d.id,d.account,a.login,d.name,d.expires_at,NULL
                 FROM devices d JOIN accounts a USING (account)
                 WHERE d.id=? AND d.expires_at>? AND a.suspended=0",
            )?
            .query_row(params![id, unix_time()], Self::identity)
            .optional()
    }

    pub(crate) fn device_exists(&self, id: &str) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE id=? AND expires_at>?)",
            params![id, unix_time()],
            |row| row.get(0),
        )
    }

    pub fn recent_audit(&self) -> rusqlite::Result<Vec<serde_json::Value>> {
        let mut statement = self.0.prepare(
            "SELECT seq,at,action,actor,target,node FROM audit ORDER BY seq DESC LIMIT 200",
        )?;
        let events = statement.query_map([], |row| {
            Ok(serde_json::json!({
                "sequence": row.get::<_, u64>(0)?, "unix_time": row.get::<_, u64>(1)?,
                "action": row.get::<_, String>(2)?, "actor": row.get::<_, String>(3)?,
                "target": row.get::<_, String>(4)?, "node": row.get::<_, String>(5)?,
            }))
        })?;
        events.collect()
    }

    fn identity(row: &rusqlite::Row<'_>) -> rusqlite::Result<Identity> {
        Ok(Identity {
            id: row.get(0)?,
            account: row.get(1)?,
            login: row.get(2)?,
            name: row.get(3)?,
            expires_at: row.get(4)?,
            host_epoch: row.get(5)?,
        })
    }

    pub fn enroll(
        &mut self,
        id: &str,
        account: u64,
        login: &str,
        token: &str,
    ) -> rusqlite::Result<bool> {
        let tx = self.0.transaction()?;
        let now = unix_time();
        if !Self::register_account(&tx, account, login)? {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO devices(id,account,login,name,expires_at,token_hash) VALUES(?,?,?,?,?,?)",
            params![
                id,
                account,
                login,
                "",
                now + SESSION_SECONDS,
                &token_hash(token)
            ],
        )?;
        Self::record(&tx, "device_enrolled", &account.to_string(), id, "")?;
        tx.commit()?;
        Ok(true)
    }

    pub(crate) fn rotate_token(
        &mut self,
        current: &[u8; 32],
        replacement: &[u8; 32],
        allow: impl FnOnce(u64) -> bool,
    ) -> rusqlite::Result<TokenRotation> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = unix_time();
        let device: Option<(String, u64, Option<String>)> = tx
            .query_row(
                "SELECT d.id,d.account,e.host_epoch FROM devices d JOIN accounts a USING (account)
                 LEFT JOIN device_host_epochs e ON e.device_id=d.id
                 WHERE d.token_hash=? AND d.expires_at>? AND a.suspended=0",
                params![current, now],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((id, account, previous_epoch)) = device.filter(|(_, account, _)| allow(*account))
        else {
            return Ok(TokenRotation::Unauthorized);
        };
        if rcremote::crypto::ct_eq(current, replacement) {
            tx.commit()?;
            return Ok(TokenRotation::Unchanged);
        }
        let epoch = loop {
            let candidate = rcremote::relay::random_secret();
            if previous_epoch.as_deref() != Some(&candidate) {
                break candidate;
            }
        };
        let changed = tx.execute(
            "UPDATE devices SET token_hash=?1
             WHERE id=?2 AND token_hash=?3 AND expires_at>?4
               AND EXISTS (SELECT 1 FROM accounts a WHERE a.account=devices.account AND a.suspended=0)
               AND NOT EXISTS (SELECT 1 FROM devices other WHERE other.token_hash=?1)",
            params![replacement, id, current, now],
        )?;
        if changed == 0 {
            return Ok(TokenRotation::Conflict);
        }
        tx.execute(
            "INSERT INTO device_host_epochs(device_id,host_epoch) VALUES(?,?)
             ON CONFLICT(device_id) DO UPDATE SET host_epoch=excluded.host_epoch",
            params![id, epoch],
        )?;
        Self::record(&tx, "device_token_rotated", &account.to_string(), &id, "")?;
        tx.commit()?;
        Ok(TokenRotation::Rotated(id))
    }

    pub fn rename(&self, id: &str, name: &str) {
        if let Err(error) = self
            .0
            .execute("UPDATE devices SET name=? WHERE id=?", params![name, id])
        {
            eprintln!("无法保存设备名称 / {error}");
        }
    }

    pub fn revoke(&mut self, id: &str, action: &str) -> rusqlite::Result<bool> {
        self.revoke_as(id, action, "")
    }

    pub(crate) fn forced_signout(&self, digest: &[u8; 32]) -> rusqlite::Result<bool> {
        self.0.query_row("SELECT EXISTS(SELECT 1 FROM forced_signouts WHERE digest=? AND expires_at>?)",
            params![digest, unix_time()], |row| row.get(0))
    }

    pub(crate) fn revoke_as(
        &mut self,
        id: &str,
        action: &str,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        let tx = self.0.transaction()?;
        if action == "device_revoked" {
            // Only explicit removal signs the matching local account out.
            // Keep a non-authorizing receipt until the original grant expires.
            tx.execute("DELETE FROM forced_signouts WHERE expires_at<=?", [unix_time()])?;
            tx.execute("INSERT OR REPLACE INTO forced_signouts SELECT token_hash,expires_at FROM devices WHERE id=?", [id])?;
        }
        let removed = tx.execute("DELETE FROM devices WHERE id=?", [id])? != 0;
        if removed {
            Self::record(&tx, action, actor, id, "")?;
        }
        tx.commit()?;
        Ok(removed)
    }

    pub(crate) fn record_admin(
        &self,
        action: &str,
        target: &str,
        node: &str,
        actor: &str,
    ) -> rusqlite::Result<()> {
        Self::record(&self.0, action, actor, target, node)
    }

    pub fn audit(&self, action: &str, actor: &str, target: &str, node: &str) {
        if let Err(error) = Self::record(&self.0, action, actor, target, node) {
            eprintln!("审计日志写入失败 / {error}");
        }
    }

    fn record(
        db: &Connection,
        action: &str,
        actor: &str,
        target: &str,
        node: &str,
    ) -> rusqlite::Result<()> {
        db.execute(
            "INSERT INTO audit(at,action,actor,target,node) VALUES(?,?,?,?,?)",
            params![unix_time(), action, actor, target, node],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_enrollment_and_revocation_survive_restart() {
        let temp =
            std::env::temp_dir().join(format!("rcrhub-{}", rcremote::relay::random_secret()));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        let secret = rcremote::relay::random_secret();
        let digest = token_hash(&secret);
        {
            let mut store = Store::open(&database).unwrap();
            store.enroll("device", 42, "account", &secret).unwrap();
            store.rename("device", "office");
        }
        {
            let mut store = Store::open(&database).unwrap();
            let user = store.user(&digest).unwrap().unwrap();
            assert_eq!(user.name, "office");
            assert!(store.revoke(&user.id, "device_revoked").unwrap());
        }
        {
            let store = Store::open(&database).unwrap();
            assert!(store.user(&digest).unwrap().is_none());
            assert_eq!(store.recent_audit().unwrap()[0]["action"], "device_revoked");
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn rotation_rolls_back_on_database_failure_and_rejects_expired_devices_and_tokens() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let old = rcremote::relay::random_secret();
        let other = rcremote::relay::random_secret();
        let new = rcremote::relay::random_secret();
        store.enroll("device", 42, "account", &old).unwrap();
        store.enroll("other", 42, "account", &other).unwrap();
        store
            .0
            .execute("UPDATE devices SET expires_at=0 WHERE id='other'", [])
            .unwrap();
        assert!(matches!(
            store
                .rotate_token(&token_hash(&old), &token_hash(&other), |_| true)
                .unwrap(),
            TokenRotation::Conflict
        ));
        assert!(matches!(
            store
                .rotate_token(&token_hash(&other), &token_hash(&new), |_| true)
                .unwrap(),
            TokenRotation::Unauthorized
        ));
        store.0.execute_batch(
            "CREATE TRIGGER fail_rotation BEFORE INSERT ON audit
             WHEN NEW.action='device_token_rotated' BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        ).unwrap();
        assert!(store
            .rotate_token(&token_hash(&old), &token_hash(&new), |_| true)
            .is_err());
        assert!(store.user(&token_hash(&old)).unwrap().is_some());
        assert!(store
            .user(&token_hash(&old))
            .unwrap()
            .unwrap()
            .host_epoch
            .is_none());
        assert!(store.user(&token_hash(&new)).unwrap().is_none());
        assert!(store
            .recent_audit()
            .unwrap()
            .iter()
            .all(|event| event["action"] != "device_token_rotated"));
    }

    #[test]
    fn legacy_schema_migrates_and_rotation_epoch_survives_restart_and_retry() {
        let temp =
            std::env::temp_dir().join(format!("rcrhub-epoch-{}", rcremote::relay::random_secret()));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        let old = rcremote::relay::random_secret();
        let new = rcremote::relay::random_secret();
        let next = rcremote::relay::random_secret();
        {
            let db = Connection::open(&database).unwrap();
            db.execute_batch(
                "CREATE TABLE devices (
                id TEXT PRIMARY KEY, account INTEGER NOT NULL, login TEXT NOT NULL,
                name TEXT NOT NULL, expires_at INTEGER NOT NULL, token_hash BLOB NOT NULL UNIQUE
            );",
            )
            .unwrap();
            db.execute(
                "INSERT INTO devices VALUES('device',42,'account','PC',?,?)",
                params![unix_time() + SESSION_SECONDS, token_hash(&old)],
            )
            .unwrap();
        }
        let epoch;
        {
            let mut store = Store::open(&database).unwrap();
            assert!(store
                .user(&token_hash(&old))
                .unwrap()
                .unwrap()
                .host_epoch
                .is_none());
            assert!(matches!(
                store
                    .rotate_token(&token_hash(&old), &token_hash(&new), |_| true)
                    .unwrap(),
                TokenRotation::Rotated(_)
            ));
            epoch = store
                .user(&token_hash(&new))
                .unwrap()
                .unwrap()
                .host_epoch
                .unwrap();
            assert!(rcremote::relay::valid_secret(&epoch));
            assert!(matches!(
                store
                    .rotate_token(&token_hash(&new), &token_hash(&new), |_| true)
                    .unwrap(),
                TokenRotation::Unchanged
            ));
            assert_eq!(
                store
                    .user(&token_hash(&new))
                    .unwrap()
                    .unwrap()
                    .host_epoch
                    .as_deref(),
                Some(epoch.as_str())
            );
        }
        {
            let mut store = Store::open(&database).unwrap();
            assert_eq!(
                store
                    .user(&token_hash(&new))
                    .unwrap()
                    .unwrap()
                    .host_epoch
                    .as_deref(),
                Some(epoch.as_str())
            );
            assert!(matches!(
                store
                    .rotate_token(&token_hash(&new), &token_hash(&next), |_| true)
                    .unwrap(),
                TokenRotation::Rotated(_)
            ));
            let later = store
                .user(&token_hash(&next))
                .unwrap()
                .unwrap()
                .host_epoch
                .unwrap();
            assert!(rcremote::relay::valid_secret(&later));
            assert_ne!(later, epoch);
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn old_hub_six_value_insert_and_delete_work_after_epoch_rotation() {
        let temp = std::env::temp_dir().join(format!(
            "rcrhub-legacy-insert-{}",
            rcremote::relay::random_secret()
        ));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        let old = rcremote::relay::random_secret();
        let new = rcremote::relay::random_secret();
        let legacy_token = rcremote::relay::random_secret();
        let epoch;
        {
            let mut store = Store::open(&database).unwrap();
            store.enroll("device", 42, "account", &old).unwrap();
            assert!(matches!(
                store
                    .rotate_token(&token_hash(&old), &token_hash(&new), |_| true)
                    .unwrap(),
                TokenRotation::Rotated(_)
            ));
            epoch = store
                .user(&token_hash(&new))
                .unwrap()
                .unwrap()
                .host_epoch
                .unwrap();
        }
        {
            let mut legacy = Connection::open(&database).unwrap();
            let columns: u32 = legacy
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('devices')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(columns, 6);
            let tx = legacy.transaction().unwrap();
            tx.execute("INSERT INTO accounts(account,login) VALUES (?,?) ON CONFLICT(account) DO UPDATE SET login=excluded.login WHERE accounts.suspended=0", params![43, "other"]).unwrap();
            tx.execute(
                "INSERT INTO devices VALUES(?,?,?,?,?,?)",
                params![
                    "legacy",
                    43,
                    "other",
                    "",
                    unix_time() + SESSION_SECONDS,
                    token_hash(&legacy_token)
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        {
            let store = Store::open(&database).unwrap();
            assert_eq!(
                store
                    .user(&token_hash(&new))
                    .unwrap()
                    .unwrap()
                    .host_epoch
                    .as_deref(),
                Some(epoch.as_str())
            );
            assert!(store
                .user(&token_hash(&legacy_token))
                .unwrap()
                .unwrap()
                .host_epoch
                .is_none());
            assert_eq!(store.devices().unwrap().len(), 2);
        }
        {
            let legacy = Connection::open(&database).unwrap();
            legacy
                .execute("DELETE FROM devices WHERE id=?", ["device"])
                .unwrap();
            let epochs: u32 = legacy
                .query_row(
                    "SELECT count(*) FROM device_host_epochs WHERE device_id=?",
                    ["device"],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(epochs, 0);
        }
        let store = Store::open(&database).unwrap();
        assert!(store.user(&token_hash(&new)).unwrap().is_none());
        assert!(store.user(&token_hash(&legacy_token)).unwrap().is_some());
        drop(store);
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn seven_column_database_moves_epochs_to_side_table_without_losing_schema() {
        let temp = std::env::temp_dir().join(format!(
            "rcrhub-seven-columns-{}",
            rcremote::relay::random_secret()
        ));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        let secret = rcremote::relay::random_secret();
        let epoch = rcremote::relay::random_secret();
        let legacy_token = rcremote::relay::random_secret();
        {
            let db = Connection::open(&database).unwrap();
            db.execute_batch(
                "CREATE TABLE devices (id TEXT PRIMARY KEY,account INTEGER NOT NULL,login TEXT NOT NULL,
                    name TEXT NOT NULL,expires_at INTEGER NOT NULL,token_hash BLOB NOT NULL UNIQUE,host_epoch TEXT);
                 CREATE INDEX devices_account_id ON devices(account,id);
                 CREATE TABLE device_activity (id TEXT PRIMARY KEY, seen_at INTEGER NOT NULL);
                 CREATE TRIGGER delete_device_activity AFTER DELETE ON devices BEGIN
                    DELETE FROM device_activity WHERE id=OLD.id;
                 END;",
            ).unwrap();
            db.execute(
                "INSERT INTO devices VALUES(?,?,?,?,?,?,?)",
                params![
                    "device",
                    42,
                    "account",
                    "PC",
                    unix_time() + SESSION_SECONDS,
                    token_hash(&secret),
                    epoch
                ],
            )
            .unwrap();
            db.execute("INSERT INTO device_activity VALUES('device',1)", [])
                .unwrap();
            let error = db
                .execute(
                    "INSERT INTO devices VALUES(?,?,?,?,?,?)",
                    params![
                        "legacy",
                        43,
                        "other",
                        "",
                        unix_time() + SESSION_SECONDS,
                        token_hash(&legacy_token)
                    ],
                )
                .unwrap_err();
            assert!(error.to_string().contains("7 columns but 6 values"));
        }
        {
            let store = Store::open(&database).unwrap();
            assert_eq!(
                store
                    .user(&token_hash(&secret))
                    .unwrap()
                    .unwrap()
                    .host_epoch
                    .as_deref(),
                Some(epoch.as_str())
            );
            let columns: u32 = store
                .0
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('devices')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(columns, 6);
            let preserved: u32 = store.0.query_row("SELECT count(*) FROM sqlite_master WHERE name IN ('devices_account_id','delete_device_activity','delete_device_host_epoch')", [], |row| row.get(0)).unwrap();
            assert_eq!(preserved, 3);
        }
        {
            let mut legacy = Connection::open(&database).unwrap();
            let tx = legacy.transaction().unwrap();
            tx.execute(
                "INSERT INTO accounts(account,login) VALUES(?,?)",
                params![43, "other"],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO devices VALUES(?,?,?,?,?,?)",
                params![
                    "legacy",
                    43,
                    "other",
                    "",
                    unix_time() + SESSION_SECONDS,
                    token_hash(&legacy_token)
                ],
            )
            .unwrap();
            tx.commit().unwrap();
        }
        {
            let store = Store::open(&database).unwrap();
            assert_eq!(
                store
                    .user(&token_hash(&secret))
                    .unwrap()
                    .unwrap()
                    .host_epoch
                    .as_deref(),
                Some(epoch.as_str())
            );
            assert!(store
                .user(&token_hash(&legacy_token))
                .unwrap()
                .unwrap()
                .host_epoch
                .is_none());
            store
                .0
                .execute("DELETE FROM devices WHERE id='device'", [])
                .unwrap();
            for table in ["device_activity", "device_host_epochs"] {
                let count: u32 = store
                    .0
                    .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                        row.get(0)
                    })
                    .unwrap();
                assert_eq!(count, 0);
            }
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn conflicting_seven_column_migration_leaves_both_epochs_intact() {
        let temp = std::env::temp_dir().join(format!(
            "rcrhub-epoch-conflict-{}",
            rcremote::relay::random_secret()
        ));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        {
            let db = Connection::open(&database).unwrap();
            db.execute_batch(
                "CREATE TABLE devices (id TEXT PRIMARY KEY,account INTEGER NOT NULL,login TEXT NOT NULL,
                    name TEXT NOT NULL,expires_at INTEGER NOT NULL,token_hash BLOB NOT NULL UNIQUE,host_epoch TEXT);
                 CREATE TABLE device_host_epochs (device_id TEXT PRIMARY KEY,host_epoch TEXT NOT NULL);
                 INSERT INTO devices VALUES('device',42,'account','PC',9999999999,X'01','column-epoch');
                 INSERT INTO device_host_epochs VALUES('device','table-epoch');",
            ).unwrap();
        }
        assert!(Store::open(&database).is_err());
        {
            let db = Connection::open(&database).unwrap();
            let column: String = db
                .query_row(
                    "SELECT host_epoch FROM devices WHERE id='device'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            let side: String = db
                .query_row(
                    "SELECT host_epoch FROM device_host_epochs WHERE device_id='device'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(column, "column-epoch");
            assert_eq!(side, "table-epoch");
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn interrupted_seven_column_migration_rolls_back_copied_epochs() {
        let temp = std::env::temp_dir().join(format!(
            "rcrhub-epoch-migration-failure-{}",
            rcremote::relay::random_secret()
        ));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        {
            let db = Connection::open(&database).unwrap();
            db.execute_batch(
                "CREATE TABLE devices (id TEXT PRIMARY KEY,account INTEGER NOT NULL,login TEXT NOT NULL,
                    name TEXT NOT NULL,expires_at INTEGER NOT NULL,token_hash BLOB NOT NULL UNIQUE,host_epoch TEXT);
                 CREATE TABLE device_host_epochs (device_id TEXT PRIMARY KEY,host_epoch TEXT NOT NULL);
                 INSERT INTO devices VALUES('first',42,'account','PC1',9999999999,X'01','epoch-first');
                 INSERT INTO devices VALUES('second',42,'account','PC2',9999999999,X'02','epoch-second');
                 INSERT INTO devices VALUES('existing',42,'account','PC3',9999999999,X'03',NULL);
                 INSERT INTO device_host_epochs VALUES('existing','epoch-existing');
                 CREATE TRIGGER fail_second_epoch BEFORE INSERT ON device_host_epochs
                 WHEN NEW.device_id='second' AND EXISTS
                    (SELECT 1 FROM device_host_epochs WHERE device_id='first')
                 BEGIN SELECT RAISE(FAIL, 'interrupted epoch migration'); END;",
            ).unwrap();
        }

        let error = Store::open(&database).err().unwrap();
        assert!(error.to_string().contains("interrupted epoch migration"));
        {
            let db = Connection::open(&database).unwrap();
            let columns: u32 = db
                .query_row(
                    "SELECT count(*) FROM pragma_table_info('devices')",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(columns, 7);
            let mut statement = db
                .prepare("SELECT id,name,hex(token_hash),host_epoch FROM devices ORDER BY id")
                .unwrap();
            let devices: Vec<(String, String, String, Option<String>)> = statement
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                devices,
                vec![
                    ("existing".into(), "PC3".into(), "03".into(), None),
                    (
                        "first".into(),
                        "PC1".into(),
                        "01".into(),
                        Some("epoch-first".into())
                    ),
                    (
                        "second".into(),
                        "PC2".into(),
                        "02".into(),
                        Some("epoch-second".into())
                    ),
                ]
            );
            let epochs: Vec<(String, String)> = db
                .prepare("SELECT device_id,host_epoch FROM device_host_epochs ORDER BY device_id")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(epochs, vec![("existing".into(), "epoch-existing".into())]);
            db.execute("DROP TRIGGER fail_second_epoch", []).unwrap();
        }
        {
            let store = Store::open(&database).unwrap();
            let epochs: Vec<(String, String)> = store
                .0
                .prepare("SELECT device_id,host_epoch FROM device_host_epochs ORDER BY device_id")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert_eq!(
                epochs,
                vec![
                    ("existing".into(), "epoch-existing".into()),
                    ("first".into(), "epoch-first".into()),
                    ("second".into(), "epoch-second".into()),
                ]
            );
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn migration_does_not_ignore_non_device_id_constraint_failures() {
        let temp = std::env::temp_dir().join(format!(
            "rcrhub-epoch-migration-constraint-{}",
            rcremote::relay::random_secret()
        ));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        {
            let db = Connection::open(&database).unwrap();
            db.execute_batch(
                "CREATE TABLE devices (id TEXT PRIMARY KEY,account INTEGER NOT NULL,login TEXT NOT NULL,
                    name TEXT NOT NULL,expires_at INTEGER NOT NULL,token_hash BLOB NOT NULL UNIQUE,host_epoch TEXT);
                 CREATE TABLE device_host_epochs (device_id TEXT PRIMARY KEY,
                    host_epoch TEXT NOT NULL CHECK (host_epoch != 'epoch-bad'));
                 INSERT INTO devices VALUES('first',42,'account','PC1',9999999999,X'01','epoch-first');
                 INSERT INTO devices VALUES('second',42,'account','PC2',9999999999,X'02','epoch-bad');",
            ).unwrap();
        }
        let error = Store::open(&database).err().unwrap();
        assert!(error.to_string().contains("CHECK constraint failed"));
        {
            let db = Connection::open(&database).unwrap();
            let epoch: String = db
                .query_row(
                    "SELECT host_epoch FROM devices WHERE id='second'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(epoch, "epoch-bad");
            let copied: u32 = db
                .query_row("SELECT count(*) FROM device_host_epochs", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(copied, 0);
        }
        std::fs::remove_dir_all(temp).unwrap();
    }

    #[test]
    fn failed_side_table_update_rolls_back_token_and_epoch_together() {
        let mut store = Store::open(Path::new(":memory:")).unwrap();
        let old = rcremote::relay::random_secret();
        let current = rcremote::relay::random_secret();
        let next = rcremote::relay::random_secret();
        store.enroll("device", 42, "account", &old).unwrap();
        assert!(matches!(
            store
                .rotate_token(&token_hash(&old), &token_hash(&current), |_| true)
                .unwrap(),
            TokenRotation::Rotated(_)
        ));
        let epoch = store
            .user(&token_hash(&current))
            .unwrap()
            .unwrap()
            .host_epoch
            .unwrap();
        store
            .0
            .execute_batch(
                "CREATE TRIGGER fail_epoch_update BEFORE UPDATE ON device_host_epochs
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
            .unwrap();
        assert!(store
            .rotate_token(&token_hash(&current), &token_hash(&next), |_| true)
            .is_err());
        assert_eq!(
            store
                .user(&token_hash(&current))
                .unwrap()
                .unwrap()
                .host_epoch
                .as_deref(),
            Some(epoch.as_str())
        );
        assert!(store.user(&token_hash(&next)).unwrap().is_none());
    }

    #[test]
    fn concurrent_rotation_compares_and_swaps_once_and_survives_reopen() {
        use std::sync::{Arc, Barrier};
        let temp = std::env::temp_dir().join(format!(
            "rcrhub-rotation-{}",
            rcremote::relay::random_secret()
        ));
        std::fs::create_dir(&temp).unwrap();
        let database = temp.join("hub.sqlite");
        let old = rcremote::relay::random_secret();
        let candidates = [
            rcremote::relay::random_secret(),
            rcremote::relay::random_secret(),
        ];
        let mut first = Store::open(&database).unwrap();
        first.enroll("device", 42, "account", &old).unwrap();
        let second = Store::open(&database).unwrap();
        let barrier = Arc::new(Barrier::new(2));
        let handles: Vec<_> = [first, second]
            .into_iter()
            .zip(candidates.iter().cloned())
            .map(|(mut store, candidate)| {
                let barrier = Arc::clone(&barrier);
                let old = old.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    matches!(
                        store
                            .rotate_token(&token_hash(&old), &token_hash(&candidate), |_| true)
                            .unwrap(),
                        TokenRotation::Rotated(_)
                    )
                })
            })
            .collect();
        assert_eq!(
            handles
                .into_iter()
                .map(|handle| handle.join().unwrap())
                .filter(|rotated| *rotated)
                .count(),
            1
        );
        let store = Store::open(&database).unwrap();
        assert!(store.user(&token_hash(&old)).unwrap().is_none());
        assert_eq!(
            candidates
                .iter()
                .filter(|candidate| store.user(&token_hash(candidate)).unwrap().is_some())
                .count(),
            1
        );
        drop(store);
        std::fs::remove_dir_all(temp).unwrap();
    }
}
