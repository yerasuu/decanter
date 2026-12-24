//! Taking a game's mods, play trees and the saves set aside to another library folder with its install.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use decanter_core::platform;

use super::{KEPT, is_link, is_same_folder, link_target, spot, unlink};
use crate::game::{GameMods, PLAY};
use crate::path::ModPath;
use crate::tree;
use crate::{Error, Result};

impl GameMods {
    /// The folders that have to follow the install to where `to` is the same game's, each with where it
    /// goes: the mods folder, and one per set of saves set aside, since `to` may have others.
    ///
    /// # Errors
    ///
    /// When the folder of the saves set aside can't be read.
    #[inline]
    pub fn folders_beside_install(&self, to: &Self) -> Result<Vec<(PathBuf, PathBuf)>> {
        let mut folders = Vec::new();
        if self.dir.is_dir() {
            folders.push((self.dir.clone(), to.dir.clone()));
        }
        let (kept, target) = (self.kept_dir()?, to.kept_dir()?);
        for entry in entries(&kept)? {
            let entry = entry.map_err(Error::io(&kept))?;
            if entry.file_type().map_err(Error::io(&entry.path()))?.is_dir() {
                folders.push((entry.path(), target.join(entry.file_name())));
            }
        }
        Ok(folders)
    }

    /// Readies the play trees to be moved, perhaps to another disk. Only Windows needs it: a hard link
    /// copied there is a file of its own, which would pass for one the game wrote, and a junction holds
    /// the old absolute path. The next [`Self::prepare`] places the files again and
    /// [`Self::link_saves_again`] the save folder. Must not run while the game runs.
    ///
    /// # Errors
    ///
    /// When a play tree's record does not hold up or a link can't be removed.
    #[inline]
    pub fn unlink_play_trees(&self) -> Result<()> {
        if cfg!(windows) { self.unlink_all() } else { Ok(()) }
    }

    fn unlink_all(&self) -> Result<()> {
        for (play, record_path) in self.play_trees()? {
            let record = tree::read_record(&record_path)?;
            // First, so that nothing below is looked for through it.
            if let Some(path) = &record.saves {
                let link = path.under(&play);
                if is_link(&link)? {
                    unlink(&link).map_err(Error::io(&link))?;
                }
            }
            for (path, placed) in &record.links {
                let link = path.under(&play);
                if tree::is_placed(&link, placed)? {
                    fs::remove_file(&link).map_err(Error::io(&link))?;
                }
            }
        }
        Ok(())
    }

    /// Makes the save folder of each play tree that had it linked lead to this install's, once the
    /// folders are in place. A folder of the game's own at the link's place stays, for the next
    /// [`Self::prepare`] to settle.
    ///
    /// # Errors
    ///
    /// When a play tree's record does not hold up or a link can't be replaced.
    #[inline]
    pub fn link_saves_again(&self) -> Result<()> {
        for (play, record_path) in self.play_trees()? {
            if let Some(path) = tree::read_record(&record_path)?.saves {
                self.link_again(&play, path)?;
            }
        }
        Ok(())
    }

    fn link_again(&self, play: &Path, path: ModPath) -> Result<()> {
        let spot = spot(self, play, path);
        if is_link(&spot.play)? {
            if is_same_folder(&spot.play, &spot.real) {
                return Ok(());
            }
            unlink(&spot.play).map_err(Error::io(&spot.play))?;
        } else if spot.play.symlink_metadata().is_ok() {
            return Ok(());
        }
        for folder in [Some(spot.real.as_path()), spot.play.parent()].into_iter().flatten() {
            fs::create_dir_all(folder).map_err(Error::io(folder))?;
        }
        platform::link_dir(&link_target(self, &spot), &spot.play).map_err(Error::io(&spot.play))?;
        tracing::info!(from = %spot.play.display(), to = %spot.real.display(), "save folder linked again after a move");
        Ok(())
    }

    /// Every account's play tree and its record.
    fn play_trees(&self) -> Result<Vec<(PathBuf, PathBuf)>> {
        let dir = self.dir.join(PLAY);
        let mut trees = Vec::new();
        for entry in entries(&dir)? {
            let record = entry.map_err(Error::io(&dir))?.path();
            if record.extension() == Some(OsStr::new("toml")) {
                trees.push((record.with_extension(""), record));
            }
        }
        Ok(trees)
    }

    /// `<root>/decanter/kept-saves/<store>/<game id>`.
    pub(super) fn kept_dir(&self) -> Result<PathBuf> {
        // <root>/decanter/mods/<store>/<game id>, whose last two name the game here too.
        let (Some(game), Some(store)) = (self.dir.file_name(), self.dir.parent().and_then(Path::file_name)) else {
            return Err(Error::NotAnInstall(self.dir.display().to_string()));
        };
        let Some(decanter) = self.dir.ancestors().nth(3) else {
            return Err(Error::NotAnInstall(self.dir.display().to_string()));
        };
        Ok(decanter.join(KEPT).join(store).join(game))
    }
}

/// None for a folder that is not there.
fn entries(dir: &Path) -> Result<impl Iterator<Item = io::Result<fs::DirEntry>>> {
    let read = match fs::read_dir(dir) {
        Ok(read) => Some(read),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(Error::io(dir)(err)),
    };
    Ok(read.into_iter().flatten())
}

#[cfg(all(test, unix))]
mod tests {
    use super::super::tests::{Lab, Tested, is_symlink, put, read};
    use super::super::{SaveFolder, Unlinked};
    use super::*;
    use crate::game::Store;

    #[test]
    fn a_play_tree_unlinked_for_a_move_leads_to_the_new_install() -> Tested {
        let lab = Lab::new("relinked")?;
        lab.add_mod("9", &[("b.txt", "b")])?;
        let root = lab.play("1", Some(&lab.saves))?.root;
        put(&root.join("Saves/new.sav"), "new")?;
        put(&root.join("game.cfg"), "config")?;
        // An account whose saves are not in the install yet.
        put(&lab.old_tree("9")?.join("only.sav"), "only")?;

        // As on Windows.
        lab.mods.unlink_all()?;
        assert!(root.join("Saves").symlink_metadata().is_err());
        assert!(root.join("data.pak").symlink_metadata().is_err());
        assert_eq!(read(&root.join("game.cfg")).as_deref(), Some("config"));
        assert_eq!(read(&lab.saves.join("new.sav")).as_deref(), Some("new"));

        let install = lab.base.join("other/common/Game");
        let moved = GameMods::new(&install, Store::Gog, "2")?;
        fs::create_dir_all(moved.dir().parent().ok_or("parent")?)?;
        fs::create_dir_all(install.parent().ok_or("parent")?)?;
        fs::rename(&lab.install, &install)?;
        for (from, to) in lab.mods.folders_beside_install(&moved)? {
            fs::rename(from, to)?;
        }
        let played = moved.play_dir("1")?.join("Saves");
        // A junction still holding the old path.
        put(&lab.saves.join("stale.sav"), "stale")?;
        std::os::unix::fs::symlink(&lab.saves, &played)?;
        moved.link_saves_again()?;

        assert!(is_symlink(&played));
        assert_eq!(read(&played.join("new.sav")).as_deref(), Some("new"));
        assert_eq!(read(&lab.saves.join("stale.sav")).as_deref(), Some("stale"));
        // Known no more, as an Epic game's before its catalog is read, and still linked.
        let prepared = moved.prepare("1", Lab::with(None))?.ok_or("no play tree")?;
        assert_eq!(prepared.saves, SaveFolder::Linked(install.join("Saves")));
        assert_eq!(read(&prepared.root.join("data.pak")).as_deref(), Some("modded"));
        assert_eq!(read(&prepared.root.join("game.cfg")).as_deref(), Some("config"));
        let own = moved.play_dir("9")?.join("Saves");
        assert!(own.symlink_metadata()?.is_dir());
        assert_eq!(read(&own.join("only.sav")).as_deref(), Some("only"));
        Ok(())
    }

    #[test]
    fn a_save_folder_of_the_games_own_is_not_replaced_by_the_link() -> Tested {
        let lab = Lab::new("own-folder")?;
        let played = lab.play("1", Some(&lab.saves))?.root.join("Saves");
        unlink(&played)?;
        put(&played.join("before.sav"), "played")?;
        lab.mods.link_saves_again()?;
        assert_eq!(read(&played.join("before.sav")).as_deref(), Some("played"));
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
        assert_eq!(
            lab.play("1", Some(&lab.saves))?.saves,
            SaveFolder::InPlay(Unlinked::Differs(vec!["before.sav".to_owned()]))
        );
        Ok(())
    }
}
