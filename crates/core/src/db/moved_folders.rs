//! The paths this database keeps into a library folder, corrected when the user says where the
//! folder went after moving it outside decanter.

use std::path::{MAIN_SEPARATOR, Path};

use rusqlite::params;

use super::{Db, Result};

/// Every column holding a library folder or something inside one.
const FOLDER_COLUMNS: [(&str, &str); 9] = [
    ("profiles", "library_path"),
    ("profile_libraries", "path"),
    ("library_caches", "folder"),
    ("library_caches", "cache_path"),
    ("hidden_folders", "folder"),
    ("hidden", "origin"),
    ("shown_in_hidden_folders", "folder"),
    ("dismissed_folders", "path"),
    ("dump_sizes", "dir"),
];

impl Db {
    /// Rewrites every path at or under `from` to the same one under `to`, for all profiles, since a
    /// folder two of them share moved for both. Returns how many rows changed.
    ///
    /// # Errors
    ///
    /// Fails when the database can't be written; nothing is changed then.
    #[inline]
    pub fn follow_moved_folder(&self, from: &Path, to: &Path) -> Result<usize> {
        let (old, new) = (from.to_string_lossy(), to.to_string_lossy());
        let inside = format!("{old}{MAIN_SEPARATOR}");
        let tx = self.conn.unchecked_transaction()?;
        let mut changed = 0_usize;
        for (table, column) in FOLDER_COLUMNS {
            // Replacing, since a profile may already list the new place as one more folder.
            changed = changed.saturating_add(tx.execute(
                &format!(
                    "UPDATE OR REPLACE {table} SET {column} = ?2 || substr({column}, length(?1) + 1)
                     WHERE {column} = ?1 OR substr({column}, 1, length(?3)) = ?3"
                ),
                params![old, new, inside],
            )?);
        }
        changed = changed.saturating_add(tx.execute(
            "UPDATE settings SET value = ?2 WHERE value = ?1 AND key LIKE 'default\\_install\\_folder:%' ESCAPE '\\'",
            params![old, new],
        )?);
        // A profile's main folder is never listed among its extra ones too.
        tx.execute(
            "DELETE FROM profile_libraries WHERE path = ?1
             AND profile_id IN (SELECT id FROM profiles WHERE library_path = ?1)",
            params![new],
        )?;
        tx.commit()?;
        tracing::info!(from = %from.display(), to = %to.display(), changed, "followed a moved library folder");
        Ok(changed)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::catalog::Storefront;

    #[test]
    fn a_moved_folder_is_followed_everywhere_it_is_named() -> std::result::Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-moved-folder-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let db = Db::open(base.join("decanter.db"))?;
        let at = |root: &str, rest: &[&str]| rest.iter().fold(PathBuf::from(root), |path, part| path.join(part));
        // LIKE wildcards and quotes in a folder's name are only text.
        let (old, new, near) = ("/a%_'b/lib", "/ñ/new lib", "/a%_'b/library");
        for (profile, own) in [
            ("moved", Some(old)),
            ("shared", Some(old)),
            ("near", Some(near)),
            ("own", None),
        ] {
            db.upsert_profile(profile, profile, 0)?;
            db.set_profile_library_path(profile, own)?;
        }
        db.add_profile_library("moved", new, 0)?;
        db.add_profile_library("own", old, 0)?;
        db.set_profile_default_folder("own", Some(old))?;
        db.set_profile_default_folder("near", Some(near))?;
        db.set_library_cache(Path::new(old), Some(&at(old, &["cache"])))?;
        db.set_folder_hidden("own", Path::new(old), true)?;
        db.show_in_hidden_folder("own", Storefront::Gog, "1", Path::new(old))?;
        db.dismiss_folder("own", &at(old, &["common", "Game"]))?;
        db.set_dump_size(&at(old, &["psport", "games", "x"]), 7, "f")?;

        let changed = db.follow_moved_folder(Path::new(old), Path::new(new))?;
        let again = db.follow_moved_folder(Path::new(old), Path::new(new))?;

        let mut own = Vec::new();
        for profile in ["moved", "shared", "near", "own"] {
            own.push(db.profile_library_path(profile)?);
        }
        let found = (
            db.profile_extra_libraries("moved")?,
            db.profile_extra_libraries("own")?,
            db.profile_default_folder("own")?,
            db.profile_default_folder("near")?,
            db.library_cache(Path::new(new))?.map(PathBuf::from),
            db.hidden_folders("own")?.into_iter().collect::<Vec<_>>(),
            db.dismissed_folders("own")?
                .into_iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>(),
            db.dump_size(&at(new, &["psport", "games", "x"]))?.map(|(size, _)| size),
        );
        let excepted: String = db
            .conn
            .query_row("SELECT folder FROM shown_in_hidden_folders", [], |row| row.get(0))?;
        drop(db);
        std::fs::remove_dir_all(&base)?;

        assert_eq!((changed, again), (10, 0));
        assert_eq!(own, [Some(new.into()), Some(new.into()), Some(near.into()), None]);
        assert_eq!(
            found,
            (
                Vec::new(),
                vec![new.to_owned()],
                Some(new.to_owned()),
                Some(near.to_owned()),
                Some(at(new, &["cache"])),
                vec![PathBuf::from(new)],
                vec![at(new, &["common", "Game"])],
                Some(7),
            )
        );
        assert_eq!(excepted, new);
        Ok(())
    }
}
