use super::Store;
use crate::directory::RelayPatch;
use rusqlite::{params, OptionalExtension};

impl Store {
    pub(crate) fn relay_override(&self, node: &str) -> rusqlite::Result<Option<RelayPatch>> {
        self.0
            .query_row(
                "SELECT settings FROM relay_overrides WHERE node=?",
                [node],
                |row| {
                    let settings: String = row.get(0)?;
                    serde_json::from_str(&settings).map_err(|error| {
                        rusqlite::Error::FromSqlConversionFailure(
                            0,
                            rusqlite::types::Type::Text,
                            Box::new(error),
                        )
                    })
                },
            )
            .optional()
    }

    pub(crate) fn save_relay_override(
        &mut self,
        node: &str,
        patch: &RelayPatch,
        actor: &str,
    ) -> rusqlite::Result<()> {
        let settings = serde_json::to_string(patch)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let tx = self.0.transaction()?;
        // Apply a sparse patch so unmodified settings still come from the Hub config file.
        tx.execute(
            "INSERT INTO relay_overrides(node, settings) VALUES(?,?)
             ON CONFLICT(node) DO UPDATE SET settings=json_patch(relay_overrides.settings, excluded.settings)",
            params![node, settings],
        )?;
        Self::record(&tx, "relay_config_updated", actor, node, node)?;
        tx.commit()
    }
}
