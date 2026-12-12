use super::{token_hash, Store};
use rcremote::relay::random_secret;
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RemovalState {
    Queued,
    Cleaning,
    Failed,
}

pub(crate) struct RemovalJob {
    pub id: String,
    pub credential: [u8; 32],
    pub state: RemovalState,
    pub detail: Option<String>,
}

pub(crate) fn relay_revocation(node: &str, key: &str) -> [u8; 32] {
    token_hash(&format!("RCRemote relay revocation\0{node}\0{key}"))
}

impl Store {
    pub(crate) fn read_relay_revocations(path: &Path) -> rusqlite::Result<HashSet<[u8; 32]>> {
        if !path.exists() {
            return Ok(HashSet::new());
        }
        // Configuration checks also work before the Hub initializes this schema.
        let db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let exists: bool = db.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='relay_revocations' AND type='table')",
            [],
            |row| row.get(0),
        )?;
        if exists {
            Self(db).relay_revocations()
        } else {
            Ok(HashSet::new())
        }
    }

    pub(crate) fn relay_revocations(&self) -> rusqlite::Result<HashSet<[u8; 32]>> {
        let mut query = self
            .0
            .prepare("SELECT fingerprint FROM relay_revocations")?;
        let rows = query.query_map([], |row| row.get(0))?;
        rows.collect()
    }

    pub(crate) fn relay_removal_jobs(&self) -> rusqlite::Result<HashMap<String, RemovalJob>> {
        let mut query = self
            .0
            .prepare("SELECT node,job,state,detail,credential FROM relay_removals")?;
        let rows = query.query_map([], |row| {
            let state = match row.get_ref(2)?.as_str()? {
                "queued" => RemovalState::Queued,
                "cleaning" => RemovalState::Cleaning,
                "failed" => RemovalState::Failed,
                _ => return Err(rusqlite::Error::InvalidQuery),
            };
            Ok((
                row.get(0)?,
                RemovalJob {
                    id: row.get(1)?,
                    state,
                    detail: row.get(3)?,
                    credential: row.get(4)?,
                },
            ))
        })?;
        rows.collect()
    }

    pub(super) fn relay_removal_blocks_update(
        db: &Connection,
        node: &str,
        credential: &[u8; 32],
    ) -> rusqlite::Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM relay_removals WHERE node=?1 AND state IN ('queued','cleaning'))
                OR EXISTS(SELECT 1 FROM relay_revocations WHERE fingerprint=?2)",
            params![node, credential],
            |row| row.get(0),
        )
    }

    pub(crate) fn queue_relay_removal(
        &mut self,
        node: &str,
        credential: [u8; 32],
        actor: &str,
    ) -> rusqlite::Result<RemovalJob> {
        // A local CLI can queue updates using a separate database connection.
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = random_secret();
        let changed = tx.execute(
            "INSERT INTO relay_removals(node,job,credential,state) VALUES(?,?,?,'queued')
             ON CONFLICT(node) DO UPDATE SET job=excluded.job,credential=excluded.credential,state=excluded.state,detail=NULL
             WHERE relay_removals.state='failed'",
            params![node, id, &credential],
        )?;
        if changed != 1 {
            return Err(rusqlite::Error::InvalidQuery);
        }
        Self::cancel_pending_relay_update(&tx, node)?;
        Self::record(&tx, "relay_removal_queued", actor, node, node)?;
        tx.commit()?;
        Ok(RemovalJob {
            id,
            credential,
            state: RemovalState::Queued,
            detail: None,
        })
    }

    pub(crate) fn mark_relay_cleaning(&self, node: &str) -> rusqlite::Result<()> {
        self.0.execute(
            "UPDATE relay_removals SET state='cleaning' WHERE node=?",
            [node],
        )?;
        Ok(())
    }

    pub(crate) fn mark_relay_removal_failed(
        &self,
        node: &str,
        detail: &str,
    ) -> rusqlite::Result<()> {
        self.0.execute(
            "UPDATE relay_removals SET state='failed',detail=? WHERE node=?",
            params![detail, node],
        )?;
        Ok(())
    }

    pub(crate) fn complete_relay_removal(
        &mut self,
        node: &str,
        credential: &[u8; 32],
        receipt: &[u8; 32],
    ) -> rusqlite::Result<()> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO relay_revocations VALUES(?)", [credential])?;
        tx.execute("INSERT INTO relay_removal_receipts VALUES(?)", [receipt])?;
        for delete in [
            "DELETE FROM relay_updates WHERE node=?",
            "DELETE FROM relay_update_nodes WHERE node=?",
            "DELETE FROM relay_overrides WHERE node=?",
            "DELETE FROM relay_removals WHERE node=?",
            "DELETE FROM audit WHERE node=?",
        ] {
            tx.execute(delete, [node])?;
        }
        tx.commit()
    }

    pub(crate) fn has_relay_removal_receipt(
        &self,
        fingerprint: &[u8; 32],
    ) -> rusqlite::Result<bool> {
        self.0.query_row(
            "SELECT EXISTS(SELECT 1 FROM relay_removal_receipts WHERE fingerprint=?)",
            [fingerprint],
            |row| row.get(0),
        )
    }
}
