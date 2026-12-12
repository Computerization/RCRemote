use super::{unix_time, Store};
use crate::relay_updates::catalog::Catalog;
use rcremote::relay::random_secret;
use rcremote::relay_update::{
    stable_version, RelayUpdateCommand, RelayUpdateRequest, RelayUpdateState, DOWNLOADING_DETAIL,
};
use rusqlite::{params, Connection, OptionalExtension, Row, TransactionBehavior};
use serde::Serialize;

const SELECT_UPDATE: &str = "SELECT relay_updates.node, relay_updates.asset, id, version, sha256,
    size, state, detail, queued_at, updated_at, installed_version
    FROM relay_updates JOIN relay_update_nodes USING (node)";

#[derive(Serialize)]
pub struct RelayUpdate {
    node: String,
    asset: String,
    #[serde(flatten)]
    command: RelayUpdateCommand,
    state: String,
    detail: Option<String>,
    queued_at: u64,
    updated_at: u64,
    installed_version: String,
}

impl RelayUpdate {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            node: row.get(0)?,
            asset: row.get(1)?,
            command: RelayUpdateCommand {
                id: row.get(2)?,
                version: row.get(3)?,
                sha256: row.get(4)?,
                size: row.get(5)?,
            },
            state: row.get(6)?,
            detail: row.get(7)?,
            queued_at: row.get(8)?,
            updated_at: row.get(9)?,
            installed_version: row.get(10)?,
        })
    }

    fn pending(&self) -> bool {
        matches!(self.state.as_str(), "queued" | "waiting_for_idle")
    }

    fn for_display(mut self) -> Self {
        // Keep the persisted state readable and cancellable by older Hubs.
        if self.state == "waiting_for_idle" && self.detail.as_deref() == Some(DOWNLOADING_DETAIL) {
            self.state = "downloading".into();
            self.detail = None;
        }
        self
    }

    fn reported_state(
        &self,
        request: &RelayUpdateRequest,
        installed: [u32; 3],
    ) -> Option<(&'static str, Option<String>)> {
        if matches!(self.state.as_str(), "completed" | "cancelled") {
            return None;
        }
        if stable_version(&self.command.version).is_some_and(|target| installed >= target) {
            return Some(("completed", None));
        }
        if !self.pending() {
            return None;
        }
        if self.asset != request.platform.asset() {
            return Some(("failed", Some("节点平台已变更，请重新排队".into())));
        }
        let report = request
            .report
            .as_ref()
            .filter(|report| report.id == self.command.id)?;
        let state = match report.state {
            RelayUpdateState::WaitingForIdle => "waiting_for_idle",
            RelayUpdateState::Failed => "failed",
        };
        let detail = report
            .detail
            .as_ref()
            .map(|text| text.chars().take(512).collect());
        Some((state, detail))
    }
}

#[derive(Debug)]
pub enum QueueError {
    NotPolled,
    NotNewer,
    Removing,
    Database(rusqlite::Error),
}

impl From<rusqlite::Error> for QueueError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPolled => formatter.write_str("等待节点首次发送更新轮询"),
            Self::NotNewer => formatter.write_str("目标版本须高于节点上报的已安装版本"),
            Self::Removing => formatter.write_str("该中继节点正在移除"),
            Self::Database(error) => error.fmt(formatter),
        }
    }
}

impl Store {
    pub fn relay_updates(&self) -> rusqlite::Result<Vec<RelayUpdate>> {
        let mut statement = self
            .0
            .prepare(&format!("{SELECT_UPDATE} ORDER BY relay_updates.node"))?;
        let updates = statement.query_map([], |row| {
            RelayUpdate::from_row(row).map(RelayUpdate::for_display)
        })?;
        updates.collect()
    }

    pub fn check_relay_update_target(
        &self,
        node: &str,
        credential: &[u8; 32],
        target: [u32; 3],
    ) -> Result<(), QueueError> {
        update_asset(&self.0, node, credential, target).map(|_| ())
    }

    pub fn queue_relay_update(
        &mut self,
        node: &str,
        credential: &[u8; 32],
        catalog: &Catalog,
    ) -> Result<RelayUpdate, QueueError> {
        // The HTTP service and local CLI may both use this database.
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let asset = update_asset(&tx, node, credential, catalog.version_parts)?;
        let metadata = catalog
            .assets
            .get(asset.as_str())
            .ok_or(rusqlite::Error::InvalidQuery)?;
        if let Some(update) = read_update(&tx, node)? {
            if update.pending()
                && update.asset == asset
                && update.command.version == catalog.version
                && update.command.sha256 == metadata.sha256
                && update.command.size == metadata.size
            {
                return Ok(update.for_display());
            }
        }
        let now = unix_time();
        tx.execute(
            "INSERT INTO relay_updates(node,asset,id,version,sha256,size,state,detail,queued_at,updated_at)
             VALUES(?,?,?,?,?,?,'queued',NULL,?,?)
             ON CONFLICT(node) DO UPDATE SET asset=excluded.asset, id=excluded.id,
                version=excluded.version, sha256=excluded.sha256, size=excluded.size,
                state=excluded.state, detail=excluded.detail, queued_at=excluded.queued_at,
                updated_at=excluded.updated_at",
            params![node, asset, random_secret(), catalog.version, metadata.sha256, metadata.size, now, now],
        )?;
        let update = read_update(&tx, node)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
        tx.commit()?;
        Ok(update)
    }

    pub fn cancel_relay_update(&mut self, node: &str, credential: &[u8; 32]) -> Result<bool, QueueError> {
        let tx = self.0.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if Self::relay_removal_blocks_update(&tx, node, credential)? {
            return Err(QueueError::Removing);
        }
        let cancelled = Self::cancel_pending_relay_update(&tx, node)?;
        tx.commit()?;
        Ok(cancelled)
    }

    pub(super) fn cancel_pending_relay_update(db: &Connection, node: &str) -> rusqlite::Result<bool> {
        let changed = db.execute(
            "UPDATE relay_updates SET state='cancelled', detail=NULL, updated_at=?
             WHERE node=? AND state IN ('queued','waiting_for_idle')",
            params![unix_time(), node],
        )?;
        Ok(changed != 0)
    }

    pub fn poll_relay_update(
        &mut self,
        node: &str,
        credential: &[u8; 32],
        request: RelayUpdateRequest,
        installed: [u32; 3],
    ) -> rusqlite::Result<Option<RelayUpdateCommand>> {
        let tx = self
            .0
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if Self::relay_removal_blocks_update(&tx, node, credential)? {
            return Ok(None);
        }
        tx.execute(
            "INSERT INTO relay_update_nodes(node, asset, installed_version) VALUES(?,?,?)
             ON CONFLICT(node) DO UPDATE SET asset=excluded.asset, installed_version=excluded.installed_version
             WHERE asset<>excluded.asset OR installed_version<>excluded.installed_version",
            params![node, request.platform.asset(), request.version],
        )?;
        let Some(mut update) = read_update(&tx, node)? else {
            tx.commit()?;
            return Ok(None);
        };
        if let Some((state, detail)) = update.reported_state(&request, installed) {
            if state != update.state || detail != update.detail {
                tx.execute(
                    "UPDATE relay_updates SET state=?, detail=?, updated_at=? WHERE node=? AND id=?",
                    params![state, detail, unix_time(), node, update.command.id],
                )?;
                update.state = state.into();
            }
        }
        tx.commit()?;
        Ok(update.pending().then_some(update.command))
    }
}

fn update_asset(db: &Connection, node: &str, credential: &[u8; 32], target: [u32; 3]) -> Result<String, QueueError> {
    if Store::relay_removal_blocks_update(db, node, credential)? {
        return Err(QueueError::Removing);
    }
    let (asset, installed): (String, String) = db
        .query_row(
            "SELECT asset, installed_version FROM relay_update_nodes WHERE node=?",
            [node],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(QueueError::NotPolled)?;
    let installed = stable_version(&installed).ok_or(rusqlite::Error::InvalidQuery)?;
    if target <= installed {
        return Err(QueueError::NotNewer);
    }
    Ok(asset)
}

fn read_update(db: &Connection, node: &str) -> rusqlite::Result<Option<RelayUpdate>> {
    db.query_row(
        &format!("{SELECT_UPDATE} WHERE relay_updates.node=?"),
        [node],
        RelayUpdate::from_row,
    )
    .optional()
}
