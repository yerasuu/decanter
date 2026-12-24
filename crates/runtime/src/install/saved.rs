//! The store manifests an install keeps, to plan its next update and to verify and uninstall it
//! without asking the store.
//!
//! Filed by account, since two accounts can have one game in one library folder, each in its own
//! folder and at its own version: `<folder>/<account>/<product><extension>`. Older versions filed them
//! by product alone (`<folder>/<product><extension>`), which is still read for an install that has
//! not saved one of its own since.

use std::io;
use std::path::{Path, PathBuf};

use decanter_core::{Library, Storefront};

use super::files::component;

/// Where one store keeps them.
pub struct SavedManifests {
    pub storefront: Storefront,
    /// The store's folder of saved manifests in a library root.
    pub folder: fn(&Path) -> PathBuf,
    /// With its dot.
    pub extension: &'static str,
}

impl SavedManifests {
    /// Where `account_id`'s install of `product_id` in `root` saves its manifest.
    ///
    /// # Errors
    ///
    /// An id that can't be a folder name.
    #[inline]
    pub fn path(&self, root: &Path, account_id: &str, product_id: &str) -> io::Result<PathBuf> {
        Ok((self.folder)(root)
            .join(component(account_id, "account id")?)
            .join(self.file_name(product_id)?))
    }

    /// The manifest to read for that install: its own, else the one filed by product alone. Its own
    /// path when there is neither.
    ///
    /// # Errors
    ///
    /// An id that can't be a folder name.
    #[inline]
    pub fn existing(&self, root: &Path, account_id: &str, product_id: &str) -> io::Result<PathBuf> {
        let own = self.path(root, account_id, product_id)?;
        if own.is_file() {
            return Ok(own);
        }
        let shared = self.shared_path(root, product_id)?;
        Ok(if shared.is_file() { shared } else { own })
    }

    /// Deletes the manifest of an install whose record is gone, and the one filed by product alone
    /// once no other account's install in `root` has only that one. Blocking file I/O.
    ///
    /// # Errors
    ///
    /// An id that can't be a folder name, or a file that can't be deleted.
    #[inline]
    pub fn forget(&self, root: &Path, account_id: &str, product_id: &str) -> io::Result<()> {
        remove(&self.path(root, account_id, product_id)?)?;
        let shared = self.shared_path(root, product_id)?;
        if shared.is_file() && !self.is_shared_needed(root, account_id, product_id) {
            remove(&shared)?;
        }
        Ok(())
    }

    fn is_shared_needed(&self, root: &Path, account_id: &str, product_id: &str) -> bool {
        Library::new(root).scan_all().iter().any(|game| {
            game.storefront == self.storefront
                && game.account_id != account_id
                && (game.game_id == product_id || game.dlcs.contains_key(product_id))
                && !self
                    .path(root, &game.account_id, product_id)
                    .is_ok_and(|own| own.is_file())
        })
    }

    fn shared_path(&self, root: &Path, product_id: &str) -> io::Result<PathBuf> {
        Ok((self.folder)(root).join(self.file_name(product_id)?))
    }

    fn file_name(&self, product_id: &str) -> io::Result<PathBuf> {
        let mut file = component(product_id, "product id")?.into_os_string();
        file.push(self.extension);
        Ok(PathBuf::from(file))
    }
}

fn remove(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use decanter_core::{GameArt, InstalledGame};

    use super::*;

    const SAVED: SavedManifests = SavedManifests {
        storefront: Storefront::AmazonGames,
        folder: |root| root.join("saved"),
        extension: ".raw",
    };

    fn record(root: &Path, account_id: &str) -> io::Result<()> {
        Library::new(root).write_manifest(&InstalledGame {
            account_id: account_id.to_owned(),
            storefront: Storefront::AmazonGames,
            game_id: "game".to_owned(),
            name: "Game".to_owned(),
            install_dir: format!("Game {account_id}"),
            build_id: "1".to_owned(),
            size_on_disk: None,
            size_fingerprint: None,
            launch_executable: None,
            last_played: None,
            proton: None,
            dlcs: std::collections::BTreeMap::new(),
            folder_grant: None,
            branch: None,
            language: None,
            cloud_save_path: None,
            cloud_save_last_sync: None,
            art: GameArt::default(),
            umu_id: None,
            umu_store: None,
            prefix_of: None,
        })
    }

    fn save(path: &Path, content: &str) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, content)
    }

    fn scratch(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("decanter-saved-{name}-{}", std::process::id()))
    }

    #[test]
    fn two_accounts_keep_a_manifest_each() -> io::Result<()> {
        let root = scratch("accounts");
        for account in ["one", "two"] {
            record(&root, account)?;
            save(&SAVED.path(&root, account, "game")?, account)?;
        }
        SAVED.forget(&root, "one", "game")?;
        let left = std::fs::read_to_string(SAVED.existing(&root, "two", "game")?);
        let is_gone = !SAVED.existing(&root, "one", "game")?.exists();
        std::fs::remove_dir_all(&root)?;
        assert_eq!(left?, "two");
        assert!(is_gone);
        Ok(())
    }

    #[test]
    fn one_filed_by_product_is_kept_while_an_install_reads_it() -> io::Result<()> {
        let root = scratch("older");
        let older = root.join("saved").join("game.raw");
        save(&older, "older")?;
        record(&root, "one")?;
        record(&root, "two")?;
        let read = SAVED.existing(&root, "one", "game")?;

        Library::new(&root).remove_manifest("one", Storefront::AmazonGames, "game")?;
        SAVED.forget(&root, "one", "game")?;
        let is_kept = older.is_file();

        Library::new(&root).remove_manifest("two", Storefront::AmazonGames, "game")?;
        SAVED.forget(&root, "two", "game")?;
        let is_gone = !older.exists();
        std::fs::remove_dir_all(&root)?;
        assert_eq!(read, older);
        assert!(is_kept);
        assert!(is_gone);
        Ok(())
    }
}
