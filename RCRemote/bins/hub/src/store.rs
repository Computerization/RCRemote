use rusqlite::{params, Connection};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub(crate) mod accounts;
mod policy_override;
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
    pub account: u64,
    pub login: String,
    pub name: String,
    pub expires_at: u64,
}

pub struct Store(Connection);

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
        Self::initialize_accounts(&mut db)?;
        Ok(Self(db))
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
        use rusqlite::OptionalExtension;
        self.0
            .prepare_cached(
                "SELECT d.id, d.account, a.login, d.name, d.expires_at
                 FROM devices d JOIN accounts a USING (account)
                 WHERE d.token_hash=? AND d.expires_at>? AND (a.suspended=0 OR ?)",
            )?
            .query_row(params![hash, unix_time(), allow_suspended], Self::identity)
            .optional()
    }

    pub fn devices(&self) -> rusqlite::Result<Vec<Identity>> {
        let mut statement = self.0.prepare(
            "SELECT id,account,login,name,expires_at FROM devices WHERE expires_at>? ORDER BY account,name,id",
        )?;
        let records = statement.query_map([unix_time()], Self::identity)?;
        records.collect()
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
        let admitted = tx.execute(
            "INSERT INTO accounts(account,login) VALUES (?,?)
             ON CONFLICT(account) DO UPDATE SET login=excluded.login WHERE accounts.suspended=0",
            params![account, login],
        )? != 0;
        if !admitted {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO devices VALUES(?,?,?,?,?,?)",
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

    pub(crate) fn revoke_as(
        &mut self,
        id: &str,
        action: &str,
        actor: &str,
    ) -> rusqlite::Result<bool> {
        let tx = self.0.transaction()?;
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
    ) -> rusqlite::Result<()> {
        Self::record(&self.0, action, "admin", target, node)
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
}
