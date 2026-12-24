//! The saves the enabled mods ship, copied into the game's own save folder when the player asks for
//! it and never otherwise (owner's decision in task #1875).
//!
//! Every file is written whole beside its place first, so that a full disk or an unreadable mod
//! changes nothing. No save is ever missing in between either, since a cloud saves sync takes a file
//! that is gone for one the player deleted, and deletes it in the cloud.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

use super::plan::has_same_contents;
use super::{Installed, copy_whole, holds, move_new, variants};
use crate::game::GameMods;
use crate::manifest::FILES;
use crate::path::{ModId, ModPath};
use crate::tree::{check_inside, read_record};
use crate::{Error, Result};

/// What both stores' cloud saves leave out of a sync, so that a copy cut short never goes up.
const PARTIAL_SUFFIX: &str = ".decanter-partial";

/// A mod's file that goes in the save folder.
pub(super) struct Shipped {
    /// In the game.
    pub(super) path: ModPath,
    from: ModId,
    source: PathBuf,
}

/// What [`StagedSaves::place`] did.
#[derive(Debug)]
#[non_exhaustive]
pub struct CopiedSaves {
    pub copied: usize,
    /// Where the saves that were replaced are now, `None` when none was.
    pub kept: Option<PathBuf>,
    /// Files not copied, since a folder, a link or a file has the place of theirs or of a folder of
    /// theirs, and taking it away would read as a deleted save.
    pub blocked: Vec<ModPath>,
}

struct Staged {
    partial: PathBuf,
    to: PathBuf,
    is_replacing: bool,
}

/// The mods' saves written beside their places, none of them in it yet; dropped, they go.
#[must_use = "nothing is copied until the saves are placed"]
pub struct StagedSaves {
    game: GameMods,
    account: String,
    real: PathBuf,
    files: Vec<Staged>,
    blocked: Vec<ModPath>,
}

impl Drop for StagedSaves {
    fn drop(&mut self) {
        for file in &self.files {
            if let Err(err) = fs::remove_file(&file.partial)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::warn!(path = %file.partial.display(), %err, "could not remove a partial save");
            }
        }
    }
}

enum Destination {
    New(PathBuf),
    Replaces(PathBuf),
    Blocked,
}

/// The files of `account`'s enabled mods inside `folder`, by their folded path; of several mods with
/// one, the last in the load order.
pub(super) fn shipped(game: &GameMods, account: &str, folder: &ModPath) -> Result<BTreeMap<String, Shipped>> {
    let mut found = BTreeMap::new();
    if !game.is_active(account)? {
        return Ok(found);
    }
    let folder = folder.folded();
    for manifest in game.enabled_manifests(account)? {
        let files = game.mod_dir(&manifest.id).join(FILES);
        for file in &manifest.files {
            let path = manifest.game_path(file)?;
            let folded = path.folded();
            if holds(&folder, &folded) {
                let source = file.path.under(&files);
                let from = manifest.id.clone();
                found.insert(folded, Shipped { path, from, source });
            }
        }
    }
    Ok(found)
}

/// Where a Windows game would look for `names` below `real`, following no link on the way.
fn destination<'name>(real: &Path, names: impl Iterator<Item = &'name str>) -> Result<Destination> {
    let mut at = real.to_path_buf();
    let mut names = names.peekable();
    if names.peek().is_none() {
        return Ok(Destination::Blocked);
    }
    while let Some(name) = names.next() {
        let known = variants(&at, name)?.into_iter().next();
        let is_there = known.is_some();
        at.push(known.as_deref().unwrap_or(name));
        if !is_there {
            at.extend(names);
            return Ok(Destination::New(at));
        }
        let metadata = at.symlink_metadata().map_err(Error::io(&at))?;
        match names.peek() {
            Some(_) if metadata.is_dir() => {}
            None if metadata.is_file() => return Ok(Destination::Replaces(at)),
            Some(_) | None => return Ok(Destination::Blocked),
        }
    }
    Ok(Destination::Blocked)
}

/// With the time of the copy and not the mod's, since the cloud saves tell by it what changed.
fn write_partial(source: &Path, partial: &Path) -> Result<()> {
    let mut from = File::open(source).map_err(Error::io(source))?;
    let mut to = File::options()
        .write(true)
        .create_new(true)
        .open(partial)
        .map_err(Error::io(partial))?;
    io::copy(&mut from, &mut to).map_err(Error::io(partial))?;
    to.sync_all().map_err(Error::io(partial))
}

/// Leaves `from` where it is until its replacement is renamed over it.
fn keep_copy(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(Error::io(parent))?;
    }
    fs::hard_link(from, to)
        .or_else(|err| {
            tracing::debug!(from = %from.display(), %err, "save copied, it can't be linked");
            copy_whole(from, to)
        })
        .map_err(Error::io(to))
}

impl GameMods {
    /// Writes the saves `account`'s enabled mods ship beside their places in the game's own save
    /// folder, bringing the play tree up to date first; [`StagedSaves::place`] puts them there. One
    /// the folder has the same is left out. Must not run while the game runs.
    ///
    /// # Errors
    ///
    /// [`Error::SavesNotLinked`] while the play tree has a save folder of its own, as
    /// [`Self::prepare`], and when a file can't be read or written. No save changed either way.
    #[inline]
    pub fn stage_saves(&self, account: &str, installed: Installed<'_>) -> Result<StagedSaves> {
        self.prepare(account, installed)?;
        let folder = read_record(&self.record_path(account)?)?
            .saves
            .ok_or(Error::SavesNotLinked)?;
        let mut staged = StagedSaves {
            game: self.clone(),
            account: account.to_owned(),
            real: folder.under(&self.install),
            files: Vec::new(),
            blocked: Vec::new(),
        };
        let shipped = shipped(self, account, &folder)?;
        for (folded, file) in &shipped {
            let is_below_another = folded
                .match_indices('/')
                .any(|(end, _)| folded.get(..end).is_some_and(|parent| shipped.contains_key(parent)));
            if is_below_another {
                staged.blocked.push(file.path.clone());
            } else {
                staged.add(file, folder.depth())?;
            }
        }
        Ok(staged)
    }
}

impl StagedSaves {
    #[must_use]
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    fn add(&mut self, file: &Shipped, depth: usize) -> Result<()> {
        let root = self.game.mod_dir(&file.from).join(FILES);
        check_inside(&file.source, &root.canonicalize().map_err(Error::io(&root))?)?;
        let (to, is_replacing) = match destination(&self.real, file.path.components().skip(depth))? {
            Destination::Blocked => {
                self.blocked.push(file.path.clone());
                return Ok(());
            }
            Destination::Replaces(to) if has_same_contents(&file.source, &to)? => return Ok(()),
            Destination::Replaces(to) => (to, true),
            Destination::New(to) => (to, false),
        };
        let parent = to.parent().ok_or_else(|| Error::Escapes(to.clone()))?;
        fs::create_dir_all(parent).map_err(Error::io(parent))?;
        let partial = parent.join(format!(".save-{}{PARTIAL_SUFFIX}", uuid::Uuid::new_v4()));
        // Listed before it is written, so that one cut short is removed too.
        self.files.push(Staged {
            partial: partial.clone(),
            to,
            is_replacing,
        });
        write_partial(&file.source, &partial)
    }

    /// Puts every staged save in its place. One it replaces is first kept in the folder returned,
    /// which nothing deletes.
    ///
    /// # Errors
    ///
    /// When a save can't be kept or put in place: the ones before it stay copied, and
    /// [`Error::SavesInterrupted`] says where those they replaced are.
    #[inline]
    pub fn place(mut self) -> Result<CopiedSaves> {
        let mut kept = None;
        for file in &self.files {
            if let Err(err) = self.place_one(file, &mut kept) {
                return Err(match kept {
                    Some(kept) => Error::SavesInterrupted {
                        kept,
                        source: Box::new(err),
                    },
                    None => err,
                });
            }
        }
        let copied = self.files.len();
        let blocked = core::mem::take(&mut self.blocked);
        tracing::info!(account = self.account, copied, blocked = blocked.len(), kept = ?kept, "mods' saves copied into the save folder");
        Ok(CopiedSaves { copied, kept, blocked })
    }

    fn place_one(&self, file: &Staged, kept: &mut Option<PathBuf>) -> Result<()> {
        if !file.is_replacing {
            return move_new(&file.partial, &file.to);
        }
        let folder = match kept {
            Some(folder) => folder,
            None => kept.insert(self.game.new_kept_folder(&self.account)?),
        };
        let relative = file
            .to
            .strip_prefix(&self.real)
            .map_err(|_outside| Error::Escapes(file.to.clone()))?;
        keep_copy(&file.to, &folder.join(relative))?;
        fs::rename(&file.partial, &file.to).map_err(Error::io(&file.to))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::time::{Duration, SystemTime};

    use super::super::tests::{Lab, Tested, put, read};
    use super::*;

    fn stage(lab: &Lab) -> Result<StagedSaves> {
        lab.mods.stage_saves("1", Lab::with(Some(&lab.saves)))
    }

    fn has_partial(dir: &Path) -> core::result::Result<bool, io::Error> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let is_partial = entry.file_name().to_string_lossy().ends_with(PARTIAL_SUFFIX);
            if is_partial || (entry.file_type()?.is_dir() && has_partial(&entry.path())?) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[test]
    fn a_mods_saves_are_copied_only_when_asked_and_the_replaced_ones_kept() -> Tested {
        let lab = Lab::new("copied")?;
        lab.add_mod("1", &[("saves/BEFORE.sav", "early"), ("Saves/Extra/a.sav", "a")])?;
        lab.add_mod("1", &[("Saves/before.sav", "late"), ("saves/extra/b.sav", "b")])?;
        put(&lab.saves.join("mine.sav"), "mine")?;
        lab.play("1", Some(&lab.saves))?;
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));

        drop(stage(&lab)?);
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
        assert!(!has_partial(&lab.saves)?);

        let copied = stage(&lab)?.place()?;
        let kept = copied.kept.ok_or("nothing kept")?;
        assert_eq!((copied.copied, copied.blocked.len()), (3, 0));
        // The later mod wins, under the name the game's folder has.
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("late"));
        assert_eq!(read(&kept.join("before.sav")).as_deref(), Some("before"));
        assert_eq!(read(&lab.saves.join("Extra/a.sav")).as_deref(), Some("a"));
        assert_eq!(read(&lab.saves.join("Extra/b.sav")).as_deref(), Some("b"));
        assert_eq!(read(&lab.saves.join("mine.sav")).as_deref(), Some("mine"));
        assert_eq!(fs::read_dir(&lab.saves)?.count(), 3);
        assert!(!has_partial(&lab.saves)?);

        // The same again has nothing to do, and what the game writes since is never the mod's file.
        assert!(stage(&lab)?.is_empty());
        fs::write(lab.saves.join("before.sav"), "played")?;
        let kept_again = stage(&lab)?.place()?.kept.ok_or("nothing kept")?;
        assert_ne!(kept, kept_again);
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("late"));
        assert_eq!(read(&kept_again.join("before.sav")).as_deref(), Some("played"));
        lab.mods.remove_all()?;
        assert_eq!(read(&kept.join("before.sav")).as_deref(), Some("before"));
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("late"));
        Ok(())
    }

    #[test]
    fn a_copied_save_is_new_and_writable_whatever_the_mods_file_was() -> Tested {
        let lab = Lab::new("copied-time")?;
        lab.add_mod("1", &[("Saves/before.sav", "mod")])?;
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let folder = lab
            .mods
            .dir()
            .join(lab.mods.enabled("1")?.get(1).ok_or("mod")?.as_str());
        let source = folder.join("files/Saves/before.sav");
        File::options().write(true).open(&source)?.set_modified(old)?;
        fs::set_permissions(&source, fs::Permissions::from_mode(0o444))?;
        File::options()
            .write(true)
            .open(lab.saves.join("before.sav"))?
            .set_modified(old)?;

        let kept = stage(&lab)?.place()?.kept.ok_or("nothing kept")?;

        let save = lab.saves.join("before.sav");
        assert!(save.metadata()?.modified()? > old);
        assert_eq!(kept.join("before.sav").metadata()?.modified()?, old);
        fs::write(&save, "played")?;
        assert_eq!(read(&source).as_deref(), Some("mod"));
        Ok(())
    }

    #[test]
    fn a_mods_saves_never_leave_the_save_folder_nor_take_a_folder_or_link_away() -> Tested {
        let lab = Lab::new("copied-hostile")?;
        let outside = lab.base.join("outside");
        put(&outside.join("a.sav"), "outside")?;
        symlink(&outside, lab.saves.join("linked"))?;
        symlink(outside.join("a.sav"), lab.saves.join("link.sav"))?;
        symlink(outside.join("new.sav"), lab.saves.join("dangling.sav"))?;
        put(&lab.saves.join("folder/in.sav"), "in")?;
        put(&lab.saves.join("file"), "file")?;
        lab.add_mod(
            "1",
            &[
                ("Saves/linked/a.sav", "mod"),
                ("Saves/LINKED/deep/a.sav", "mod"),
                ("Saves/link.sav", "mod"),
                ("Saves/dangling.sav", "mod"),
                ("Saves/folder", "mod"),
                ("Saves/file/in.sav", "mod"),
                ("Saves/both", "mod"),
                ("Saved/not-a-save", "mod"),
            ],
        )?;
        lab.add_mod("1", &[("Saves/both/in.sav", "mod")])?;

        let copied = stage(&lab)?.place()?;

        let blocked: Vec<_> = copied.blocked.iter().map(ModPath::folded).collect();
        assert_eq!(
            blocked,
            [
                "saves/both/in.sav",
                "saves/dangling.sav",
                "saves/file/in.sav",
                "saves/folder",
                "saves/link.sav",
                "saves/linked/a.sav",
                "saves/linked/deep/a.sav",
            ]
        );
        assert_eq!((copied.copied, copied.kept), (1, None));
        assert_eq!(read(&lab.saves.join("both")).as_deref(), Some("mod"));
        assert_eq!(read(&outside.join("a.sav")).as_deref(), Some("outside"));
        assert_eq!(fs::read_dir(&outside)?.count(), 1);
        assert_eq!(read(&lab.saves.join("folder/in.sav")).as_deref(), Some("in"));
        assert_eq!(read(&lab.saves.join("file")).as_deref(), Some("file"));
        assert!(!lab.saves.join("not-a-save").exists());
        assert!(!lab.install.join("Saved").exists());
        Ok(())
    }

    #[test]
    fn a_mod_folder_tampered_with_copies_nothing() -> Tested {
        let lab = Lab::new("copied-tampered")?;
        let secret = lab.base.join("secret");
        put(&secret, "secret")?;
        lab.add_mod("1", &[("Saves/a.sav", "a"), ("Saves/before.sav", "mod")])?;
        lab.play("1", Some(&lab.saves))?;
        let folder = lab
            .mods
            .dir()
            .join(lab.mods.enabled("1")?.get(1).ok_or("mod")?.as_str());
        let source = folder.join("files/Saves/before.sav");
        fs::remove_file(&source)?;
        symlink(&secret, &source)?;
        assert!(matches!(stage(&lab), Err(Error::NotAFile(_))));
        let toml = fs::read_to_string(folder.join("mod.toml"))?;
        fs::write(
            folder.join("mod.toml"),
            toml.replace("Saves/before.sav", "Saves/../../../secret"),
        )?;
        assert!(stage(&lab).is_err());

        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
        assert_eq!(fs::read_dir(&lab.saves)?.count(), 1);
        Ok(())
    }

    #[test]
    fn a_save_that_cannot_be_kept_is_not_replaced() -> Tested {
        let lab = Lab::new("copied-refused")?;
        lab.add_mod("1", &[("Saves/before.sav", "mod")])?;
        let staged = stage(&lab)?;
        put(&lab.base.join("decanter").join(super::super::KEPT), "in the way")?;
        assert!(staged.place().is_err());
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
        assert!(!has_partial(&lab.saves)?);
        Ok(())
    }

    #[test]
    fn a_save_the_game_made_meanwhile_stops_the_copy_and_says_where_the_replaced_are() -> Tested {
        let lab = Lab::new("copied-interrupted")?;
        lab.add_mod("1", &[("Saves/before.sav", "mod"), ("Saves/new.sav", "mod")])?;
        let staged = stage(&lab)?;
        put(&lab.saves.join("new.sav"), "played")?;
        let Err(Error::SavesInterrupted { kept, .. }) = staged.place() else {
            return Err("not interrupted".into());
        };
        assert_eq!(read(&lab.saves.join("new.sav")).as_deref(), Some("played"));
        assert_eq!(read(&kept.join("before.sav")).as_deref(), Some("before"));
        assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("mod"));
        assert!(!has_partial(&lab.saves)?);
        Ok(())
    }

    #[test]
    fn nothing_is_copied_with_the_mods_off_or_the_save_folder_not_linked() -> Tested {
        let lab = Lab::new("copied-off")?;
        lab.add_mod("1", &[("Saves/new.sav", "mod")])?;
        assert!(matches!(
            lab.mods.stage_saves("1", Lab::with(None)),
            Err(Error::SavesNotLinked)
        ));
        let played = lab.old_tree("1")?;
        fs::remove_file(played.join("before.sav"))?;
        put(&played.join("before.sav"), "played")?;
        assert!(matches!(stage(&lab), Err(Error::SavesNotLinked)));
        fs::remove_file(played.join("before.sav"))?;
        lab.mods.set_active("1", false)?;
        assert!(stage(&lab)?.is_empty());
        assert!(!lab.saves.join("new.sav").exists());
        Ok(())
    }
}
