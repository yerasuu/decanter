//! What each side of a game's cloud saves was when a sync last left them alike, so that the next one
//! tells which side changed by comparing with it and never by a clock: this device's and the
//! storefront's need not agree.

use rusqlite::{OptionalExtension as _, params};

use super::{Db, Error, Result};
use crate::Storefront;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedSaves {
    /// The save folder that was synced. What another folder lacks says nothing about a deletion.
    pub folder: String,
    /// Only the saves both sides had alike when the sync ended; for Epic Games, whose cloud keeps
    /// whole snapshots, every save of the folder.
    pub files: Vec<SyncedSave>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncedSave {
    /// Below the save folder, `/`-separated.
    pub path: String,
    /// The local file's own time, in Unix seconds.
    pub local_modified: i64,
    /// For Epic Games, the name of the snapshot the sync ended at.
    pub cloud_hash: String,
    /// When the cloud listed that upload, as an RFC 3339 instant; `None` for one this device made in
    /// that same sync, whose time it was not told.
    pub cloud_modified: Option<String>,
}

impl Db {
    /// `None` when no sync of the game was recorded, which is not the same as one that left no save.
    pub fn synced_saves(
        &self,
        account_id: &str,
        storefront: Storefront,
        product_id: &str,
    ) -> Result<Option<SyncedSaves>> {
        let game = params![account_id, storefront as i32, product_id];
        // One transaction, since another decanter process may record a sync between the two reads.
        let tx = self.conn.unchecked_transaction()?;
        let folder = tx
            .query_row(
                "SELECT folder FROM save_syncs WHERE account_id = ?1 AND storefront = ?2 AND product_id = ?3",
                game,
                |row| row.get(0),
            )
            .optional()?;
        let Some(folder) = folder else {
            return Ok(None);
        };
        let files = tx
            .prepare(
                "SELECT path, local_modified, cloud_hash, cloud_modified FROM synced_saves
                 WHERE account_id = ?1 AND storefront = ?2 AND product_id = ?3",
            )?
            .query_map(game, |row| {
                Ok(SyncedSave {
                    path: row.get(0)?,
                    local_modified: row.get(1)?,
                    cloud_hash: row.get(2)?,
                    cloud_modified: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)?;
        tracing::debug!(
            account_id,
            ?storefront,
            product_id,
            count = files.len(),
            "read synced cloud saves"
        );
        Ok(Some(SyncedSaves { folder, files }))
    }

    /// `saves` replaces everything recorded of the game's earlier syncs.
    pub fn record_synced_saves(
        &self,
        account_id: &str,
        storefront: Storefront,
        product_id: &str,
        saves: &SyncedSaves,
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO save_syncs (account_id, storefront, product_id, folder) VALUES (?1, ?2, ?3, ?4)",
            params![account_id, storefront as i32, product_id, saves.folder],
        )?;
        tx.execute(
            "DELETE FROM synced_saves WHERE account_id = ?1 AND storefront = ?2 AND product_id = ?3",
            params![account_id, storefront as i32, product_id],
        )?;
        for file in &saves.files {
            tx.execute(
                "INSERT INTO synced_saves (account_id, storefront, product_id, path, local_modified, cloud_hash,
                     cloud_modified)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    account_id,
                    storefront as i32,
                    product_id,
                    file.path,
                    file.local_modified,
                    file.cloud_hash,
                    file.cloud_modified
                ],
            )?;
        }
        tx.commit()?;
        tracing::debug!(
            account_id,
            ?storefront,
            product_id,
            count = saves.files.len(),
            "recorded synced cloud saves"
        );
        Ok(())
    }
}
