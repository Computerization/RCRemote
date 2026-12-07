use super::Store;
use crate::directory::PolicyPatch;
use rusqlite::OptionalExtension;

impl Store {
    pub(crate) fn policy_override(&self) -> rusqlite::Result<Option<PolicyPatch>> {
        self.0
            .query_row(
                "SELECT settings FROM relay_policy_override WHERE id=1",
                [],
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

    pub(crate) fn save_policy_override(&mut self, patch: &PolicyPatch) -> rusqlite::Result<()> {
        let settings = serde_json::to_string(patch)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        let tx = self.0.transaction()?;
        tx.execute(
            "INSERT INTO relay_policy_override (id, settings) VALUES (1, ?)
             ON CONFLICT(id) DO UPDATE SET settings=json_patch(relay_policy_override.settings, excluded.settings)",
            [settings],
        )?;
        Self::record(&tx, "relay_policy_updated", "admin", "relay_policy", "")?;
        tx.commit()
    }
}
