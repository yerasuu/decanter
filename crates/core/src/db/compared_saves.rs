//! Cloud saves another client uploaded that a download has already proved equal to the local file:
//! their hash never tells, since it is of that client's own compression. One row per cloud name,
//! with both sides' fingerprints, so that a change in either no longer matches it.

use rusqlite::params;

use super::{Db, Error, Result};
use crate::Storefront;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComparedSave {
    /// The cloud's own name for the file, its location included.
    pub name: String,
    pub cloud_hash: String,
    /// When the cloud listed that upload, as an RFC 3339 instant.
    pub cloud_modified: String,
    pub local_hash: String,
    /// The file's own time recorded with the upload, as an RFC 3339 instant.
    pub file_modified: Option<String>,
}

impl Db {
    pub fn compared_saves(
        &self,
        account_id: &str,
        storefront: Storefront,
        product_id: &str,
    ) -> Result<Vec<ComparedSave>> {
        let mut stmt = self.conn.prepare(
            "SELECT name, cloud_hash, cloud_modified, local_hash, file_modified FROM compared_saves
             WHERE account_id = ?1 AND storefront = ?2 AND product_id = ?3",
        )?;
        let saves = stmt
            .query_map(params![account_id, storefront as i32, product_id], |row| {
                Ok(ComparedSave {
                    name: row.get(0)?,
                    cloud_hash: row.get(1)?,
                    cloud_modified: row.get(2)?,
                    local_hash: row.get(3)?,
                    file_modified: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(Error::from)?;
        tracing::debug!(
            account_id,
            ?storefront,
            product_id,
            count = saves.len(),
            "read compared cloud saves"
        );
        Ok(saves)
    }

    /// Each of `saves` replaces what was known of its name.
    pub fn record_compared_saves(
        &self,
        account_id: &str,
        storefront: Storefront,
        product_id: &str,
        saves: &[ComparedSave],
    ) -> Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        for save in saves {
            tx.execute(
                "INSERT OR REPLACE INTO compared_saves (account_id, storefront, product_id, name, cloud_hash,
                     cloud_modified, local_hash, file_modified)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    account_id,
                    storefront as i32,
                    product_id,
                    save.name,
                    save.cloud_hash,
                    save.cloud_modified,
                    save.local_hash,
                    save.file_modified
                ],
            )?;
        }
        tx.commit()?;
        tracing::debug!(
            account_id,
            ?storefront,
            product_id,
            count = saves.len(),
            "recorded compared cloud saves"
        );
        Ok(())
    }
}
