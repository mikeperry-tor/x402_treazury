//! Scoped source-owner reads; operational sync never expands payment history.
use super::*;

pub(crate) struct TreasurySyncState {
    pub snapshot_revision: i64,
    pub sync: Option<SyncObservation>,
}
pub(super) fn sync_observation(db: &Connection) -> Result<Option<SyncObservation>> {
    let saved: Option<String> = db
        .query_row(
            "SELECT observation FROM treasury_sync WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    Ok(saved
        .as_deref()
        .map(crate::strict_json::from_str)
        .transpose()?)
}

impl Store {
    pub(crate) fn funding_sync_observation(&self) -> Result<SyncObservation> {
        Ok(sync_observation(&self.db)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?)
    }

    pub(crate) fn treasury_sync_state(&self) -> Result<TreasurySyncState> {
        let snapshot_revision = self.db.query_row(
            "SELECT revision FROM snapshots ORDER BY revision DESC LIMIT 1",
            [],
            |r| r.get(0),
        )?;
        let sync = sync_observation(&self.db)?;
        Ok(TreasurySyncState {
            snapshot_revision,
            sync,
        })
    }
}
