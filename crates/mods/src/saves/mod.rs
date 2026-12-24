//! The one folder of a play tree that is a link: the game's save folder, when it is in the install,
//! so that a save the game creates, replaces or deletes with mods on is one in the install too
//! (owner's decision in task #1844, which replaces decision #1234 for this folder only).
//!
//! A play tree made before that holds saves of its own. Those only it has move into the install; a
//! file both have with different contents leaves everything as it was, link included, until the
//! player picks ([`GameMods::choose_saves`]). Every step moves or deletes one file at a time and
//! folders only once empty, so a pass cut short leaves each save in one place or the other.

mod copy;
mod plan;
mod relocate;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use decanter_core::platform;

use crate::game::GameMods;
use crate::merge::{Owner, Wanted, install_target};
use crate::path::{ModPath, id_component};
use crate::tree::{self, Record};
use crate::{Error, Result};
pub use copy::{CopiedSaves, StagedSaves};
use plan::{Differing, Plan, plan};

/// Beside the mods folder and not in it, so that removing the game's mods never takes saves along.
const KEPT: &str = "kept-saves";
/// The link before it takes the save folder's name in the play tree.
const PENDING: &str = ".decanter-saves-link";

/// What decanter knows of an installed game that shapes its play tree.
#[derive(Clone, Copy)]
pub struct Installed<'game> {
    pub build_id: &'game str,
    /// Where the game keeps its saves, `None` while that is not known.
    pub saves: Option<&'game Path>,
    /// The program the game starts from.
    pub program: Option<&'game Path>,
    /// Asked right before saves only the play tree has move into the install, whose other users have
    /// to know first, and never when none has to; refused, they stay in the play tree.
    pub before_moving: &'game dyn Fn() -> io::Result<()>,
}

/// Where a game started from its play tree keeps its saves.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SaveFolder {
    /// Not known, or outside the install, where a play tree changes nothing.
    Elsewhere,
    /// In this folder of the install, which the play tree links to.
    Linked(PathBuf),
    /// In the play tree, as everything else the game writes.
    InPlay(Unlinked),
}

/// Why the play tree has a save folder of its own.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Unlinked {
    /// The saves are loose in the game's folder, and linking all of it would leave no play tree.
    WholeInstall,
    /// The game's program is in the same folder, and linking it would leave out the mods there.
    HoldsProgram,
    /// Files the install and the play tree both have with different contents, relative to the save
    /// folder, which wait for [`GameMods::choose_saves`].
    Differs(Vec<String>),
    Failed(String),
}

/// Which of two different saves the game goes on with; the other is kept aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeepSaves {
    /// The play tree's, which the game has been using with mods on.
    Played,
    /// The install's, which it uses without mods.
    Install,
}

/// What the player has to know of the save folder.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct SaveState {
    /// As [`Unlinked::Differs`].
    pub differs: Vec<String>,
    /// Files of enabled mods inside the save folder, left out since they would be written into the
    /// install, until [`GameMods::stage_saves`] copies them on purpose.
    pub left_out: Vec<ModPath>,
}

struct Spot {
    /// Relative to the install and to the play tree, spelled the same in both.
    path: ModPath,
    real: PathBuf,
    play: PathBuf,
}

enum Located {
    Unknown,
    Elsewhere,
    Refused(Unlinked),
    At(Spot),
}

/// Whether `path` is `folder` or something inside it, both folded.
fn holds(folder: &str, path: &str) -> bool {
    path.strip_prefix(folder)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// `path`'s names below `install`, `None` when it is outside.
fn names_below(install: &Path, path: &Path) -> Option<Vec<String>> {
    let names = |relative: &Path| {
        relative
            .components()
            .map(|component| match component {
                Component::Normal(name) => name.to_str().map(str::to_owned),
                Component::Prefix(_) | Component::RootDir | Component::CurDir | Component::ParentDir => None,
            })
            .collect::<Option<Vec<_>>>()
    };
    if let Some(found) = path.strip_prefix(install).ok().and_then(names) {
        return Some(found);
    }
    // The same folder reached through a link (`/home` and `/var/home`), or written with `..`.
    let (install, path) = (install.canonicalize().ok()?, path.canonicalize().ok()?);
    path.strip_prefix(install).ok().and_then(names)
}

/// The names in `dir` a Windows game takes for `name`, `name` itself first; none when `dir` is not
/// there.
fn variants(dir: &Path, name: &str) -> Result<Vec<String>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => {
            return Ok(Vec::new());
        }
        Err(err) => return Err(Error::io(dir)(err)),
    };
    let folded = name.to_lowercase();
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.map_err(Error::io(dir))?;
        if let Some(other) = entry.file_name().to_str()
            && other.to_lowercase() == folded
        {
            found.push(other.to_owned());
        }
    }
    found.sort_by_key(|other| (other != name, other.clone()));
    Ok(found)
}

fn spot(game: &GameMods, play: &Path, path: ModPath) -> Spot {
    Spot {
        real: path.under(&game.install),
        play: path.under(play),
        path,
    }
}

fn locate(game: &GameMods, play: &Path, installed: Installed<'_>) -> Result<Located> {
    let Some(folder) = installed.saves else {
        return Ok(Located::Unknown);
    };
    let Some(names) = names_below(&game.install, folder) else {
        return Ok(Located::Elsewhere);
    };
    if names.is_empty() {
        return Ok(Located::Refused(Unlinked::WholeInstall));
    }
    // Spelled as the install has it, else as the game made it in the play tree, since a second folder
    // differing only in case would hide one from the game.
    let (mut real, mut played) = (game.install.clone(), play.to_path_buf());
    let mut spelled = Vec::with_capacity(names.len());
    for name in names {
        let in_install = variants(&real, &name)?;
        if in_install.len() > 1 {
            let reason = format!("the install has {} differing only in case", in_install.join(" and "));
            return Ok(Located::Refused(Unlinked::Failed(reason)));
        }
        let known = match in_install.into_iter().next() {
            Some(known) => Some(known),
            None => variants(&played, &name)?.into_iter().next(),
        };
        let name = known.unwrap_or(name);
        real.push(&name);
        played.push(&name);
        spelled.push(name);
    }
    let path = match ModPath::from_components(spelled.iter().map(String::as_str)) {
        Ok(path) => path,
        Err(err) => return Ok(Located::Refused(Unlinked::Failed(err.to_string()))),
    };
    let holds_program = installed
        .program
        .and_then(|program| names_below(&game.install, program))
        .is_some_and(|names| holds(&path.folded(), &names.join("/").to_lowercase()));
    if holds_program {
        return Ok(Located::Refused(Unlinked::HoldsProgram));
    }
    Ok(Located::At(spot(game, play, path)))
}

fn is_link(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(metadata.file_type().is_symlink()),
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => Ok(false),
        Err(err) => Err(Error::io(path)(err)),
    }
}

/// Removes the link alone, never what it points at.
fn unlink(link: &Path) -> io::Result<()> {
    // Windows deletes a link to a folder as a folder.
    if cfg!(windows) {
        fs::remove_dir(link)
    } else {
        fs::remove_file(link)
    }
}

fn is_same_folder(link: &Path, folder: &Path) -> bool {
    link.canonicalize()
        .ok()
        .zip(folder.canonicalize().ok())
        .is_some_and(|(link, folder)| link == folder)
}

/// Links the play tree's save folder to the install's when it can, first moving in the saves only the
/// play tree has. Must run before the install is walked, which then finds those too, and with
/// `record.saves` set afterwards nothing may be placed or removed under that path: it is the install.
///
/// # Errors
///
/// When the save folder can't be looked at, or a link that has to go can't be removed. Failing to
/// link is no error, since the game still finds its saves in the play tree.
pub(crate) fn settle(
    game: &GameMods,
    play: &Path,
    record_path: &Path,
    installed: Installed<'_>,
    record: &mut Record,
) -> Result<SaveFolder> {
    let recorded = match record.saves.take() {
        Some(path) if is_link(&path.under(play))? => Some(path),
        Some(_) | None => None,
    };
    let located = match (locate(game, play, installed)?, &recorded) {
        // Still where they were when it was known, and the saves are in the install by now.
        (Located::Unknown, Some(path)) => Located::At(spot(game, play, path.clone())),
        (located, _) => located,
    };
    if let Some(path) = &recorded
        && !matches!(&located, Located::At(spot) if spot.path == *path)
    {
        let link = path.under(play);
        unlink(&link).map_err(Error::io(&link))?;
        tracing::info!(path = %link.display(), "save folder no longer linked, the game's saves are not there");
    }
    let spot = match located {
        Located::Unknown | Located::Elsewhere => return Ok(SaveFolder::Elsewhere),
        Located::Refused(reason) => return Ok(SaveFolder::InPlay(reason)),
        Located::At(spot) => spot,
    };
    if is_link(&spot.play)? {
        let is_known = recorded.is_some() || record.links.contains_key(&spot.path);
        if is_known {
            // Gone with a reinstall; the game would not get through a link to nothing.
            fs::create_dir_all(&spot.real).map_err(Error::io(&spot.real))?;
        }
        if is_same_folder(&spot.play, &spot.real) {
            return Ok(linked(spot, record));
        }
        if !is_known {
            let reason = format!("{} is a link decanter did not make", spot.play.display());
            return Ok(SaveFolder::InPlay(Unlinked::Failed(reason)));
        }
        unlink(&spot.play).map_err(Error::io(&spot.play))?;
    }
    let plan = match plan(game, play, &spot, record) {
        Ok(plan) => plan,
        Err(err) => return Ok(failed(&spot, &err)),
    };
    if !plan.differing.is_empty() {
        let differs = names(&plan.differing);
        tracing::warn!(folder = %spot.play.display(), files = differs.len(), "save folder not linked, the install and the play tree have different saves");
        return Ok(SaveFolder::InPlay(Unlinked::Differs(differs)));
    }
    if let Err(err) = adopt(game, &spot, plan, installed, record_path, record) {
        record.saves = None;
        return Ok(failed(&spot, &err));
    }
    Ok(linked(spot, record))
}

fn failed(spot: &Spot, err: &Error) -> SaveFolder {
    tracing::warn!(folder = %spot.play.display(), %err, "save folder not linked, the game's saves stay in the play tree");
    SaveFolder::InPlay(Unlinked::Failed(err.to_string()))
}

fn linked(spot: Spot, record: &mut Record) -> SaveFolder {
    forget_inside(&spot.path, record);
    record.saves = Some(spot.path);
    SaveFolder::Linked(spot.real)
}

/// What decanter had placed in the folder is looked for through the link from now on, where a save of
/// the same size and time would be taken for it and deleted.
fn forget_inside(folder: &ModPath, record: &mut Record) {
    let folder = folder.folded();
    record.links.retain(|path, _| !holds(&folder, &path.folded()));
}

fn names(differing: &[Differing]) -> Vec<String> {
    let mut names: Vec<String> = differing
        .iter()
        .map(|file| file.relative.display().to_string())
        .collect();
    names.sort();
    names
}

/// The link is made first, under another name, so that a system that refuses it has moved nothing.
fn adopt(
    game: &GameMods,
    spot: &Spot,
    plan: Plan,
    installed: Installed<'_>,
    record_path: &Path,
    record: &mut Record,
) -> Result<()> {
    let parent = spot.play.parent().ok_or_else(|| Error::Escapes(spot.play.clone()))?;
    fs::create_dir_all(parent).map_err(Error::io(parent))?;
    fs::create_dir_all(&spot.real).map_err(Error::io(&spot.real))?;
    let pending = parent.join(PENDING);
    if is_link(&pending)? {
        unlink(&pending).map_err(Error::io(&pending))?;
    }
    platform::link_dir(&link_target(game, spot), &pending).map_err(Error::io(&pending))?;
    let allowed = if plan.moves.is_empty() {
        Ok(())
    } else {
        (installed.before_moving)().map_err(Error::io(&spot.real))
    };
    let adopted = allowed.and_then(|()| move_in(spot, plan, &pending, record_path, record));
    if adopted.is_err()
        && let Err(err) = unlink(&pending)
        && err.kind() != io::ErrorKind::NotFound
    {
        tracing::warn!(path = %pending.display(), %err, "could not remove an unused link");
    }
    adopted
}

fn move_in(spot: &Spot, plan: Plan, pending: &Path, record_path: &Path, record: &mut Record) -> Result<()> {
    let moved = plan.moves.len();
    for (from, to) in plan.moves {
        move_new(&from, &to)?;
    }
    for path in plan.redundant {
        fs::remove_file(&path).map_err(Error::io(&path))?;
    }
    // Not remove_dir_all, so that a file the plan did not see stops this instead of going with it.
    for folder in plan.folders.iter().rev() {
        fs::remove_dir(folder).map_err(Error::io(folder))?;
    }
    // Recorded before the link is there: one the record does not know would have the next pass place
    // the install's own files through it.
    forget_inside(&spot.path, record);
    record.saves = Some(spot.path.clone());
    tree::write_record(record_path, record)?;
    fs::rename(pending, &spot.play).map_err(Error::io(&spot.play))?;
    tracing::info!(from = %spot.play.display(), to = %spot.real.display(), moved, "save folder linked to the install's");
    Ok(())
}

/// Relative like the play tree's other links, so that it holds when the library moves; a Windows
/// junction only takes an absolute path, and is made again after a move.
fn link_target(game: &GameMods, spot: &Spot) -> PathBuf {
    if cfg!(windows) {
        spot.real.clone()
    } else {
        PathBuf::from(install_target(game, &spot.path))
    }
}

/// Moves a save without ever replacing one: a game of another account may be writing to the install.
fn move_new(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(Error::io(parent))?;
    }
    // On Windows the play tree's files are hard links themselves, and a save that came from a mod's
    // must not go on being the mod's file.
    if cfg!(unix) {
        match fs::hard_link(from, to) {
            Ok(()) => return fs::remove_file(from).map_err(Error::io(from)),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Err(Error::io(to)(err)),
            Err(err) => tracing::debug!(from = %from.display(), %err, "save copied, it can't be linked"),
        }
    }
    let partial = to.with_file_name(format!(".decanter-save-{}.tmp", std::process::id()));
    let copied = copy_whole(from, &partial).and_then(|()| {
        if to.symlink_metadata().is_ok() {
            return Err(io::Error::from(io::ErrorKind::AlreadyExists));
        }
        fs::rename(&partial, to)
    });
    if let Err(err) = copied {
        if let Err(cleanup) = fs::remove_file(&partial)
            && cleanup.kind() != io::ErrorKind::NotFound
        {
            tracing::warn!(path = %partial.display(), %cleanup, "could not remove a partial save");
        }
        return Err(Error::io(to)(err));
    }
    fs::remove_file(from).map_err(Error::io(from))
}

/// With its time, which the cloud saves sync tells changes by.
fn copy_whole(from: &Path, to: &Path) -> io::Result<()> {
    fs::copy(from, to)?;
    let copy = File::options().write(true).open(to)?;
    copy.set_modified(from.metadata()?.modified()?)?;
    copy.sync_all()
}

/// Takes what the save folder holds out of `wanted`, returning the mods' files among it.
pub(crate) fn set_apart(folder: &ModPath, wanted: &mut BTreeMap<String, Wanted>) -> Vec<ModPath> {
    let folder = folder.folded();
    let mut left_out = Vec::new();
    wanted.retain(|folded, entry| {
        if !holds(&folder, folded) {
            return true;
        }
        if entry.providers.iter().any(|owner| matches!(owner, Owner::Mod(_))) {
            left_out.push(entry.path.clone());
        }
        false
    });
    left_out
}

impl GameMods {
    /// The install's folder `account`'s play tree links for the save folder `saves`, as the install
    /// spells it; `None` while the play tree has its own.
    ///
    /// # Errors
    ///
    /// When `account` can't name a folder or the play tree's record does not hold up.
    #[inline]
    pub fn linked_saves(&self, account: &str, saves: &Path) -> Result<Option<PathBuf>> {
        let Some(path) = tree::read_record(&self.record_path(account)?)?.saves else {
            return Ok(None);
        };
        let is_it =
            names_below(&self.install, saves).is_some_and(|names| names.join("/").to_lowercase() == path.folded());
        let is_linked = is_it && is_link(&path.under(&self.play_dir(account)?))?;
        Ok(is_linked.then(|| path.under(&self.install)))
    }

    /// What `account` has to be told or asked about its saves; nothing is written.
    ///
    /// # Errors
    ///
    /// When the save folders, the set file or an enabled mod's `mod.toml` can't be read.
    #[inline]
    pub fn save_state(&self, account: &str, installed: Installed<'_>) -> Result<SaveState> {
        let mut state = SaveState::default();
        if self.copies_into_install() {
            return Ok(state);
        }
        let play = self.play_dir(account)?;
        let Located::At(spot) = locate(self, &play, installed)? else {
            return Ok(state);
        };
        if !is_link(&spot.play)? {
            let record = tree::read_record(&self.record_path(account)?)?;
            state.differs = names(&plan(self, &play, &spot, &record)?.differing);
        }
        if state.differs.is_empty() {
            state.left_out = copy::shipped(self, account, &spot.path)?
                .into_values()
                .map(|file| file.path)
                .collect();
        }
        Ok(state)
    }

    /// Goes on with one side of the saves [`Unlinked::Differs`] names and links the save folder. The
    /// other side's files are moved to the folder returned, `None` when nothing differed. Must not run
    /// while the game runs.
    ///
    /// # Errors
    ///
    /// As [`Self::prepare`], and when a save can't be moved; none is replaced or deleted either way.
    #[inline]
    pub fn choose_saves(&self, account: &str, installed: Installed<'_>, keep: KeepSaves) -> Result<Option<PathBuf>> {
        let play = self.play_dir(account)?;
        if self.copies_into_install() || !play.is_dir() {
            return Ok(None);
        }
        let mut kept = None;
        if let Located::At(spot) = locate(self, &play, installed)?
            && !is_link(&spot.play)?
        {
            let record = tree::read_record(&self.record_path(account)?)?;
            let differing = plan(self, &play, &spot, &record)?.differing;
            if !differing.is_empty() {
                let folder = self.new_kept_folder(account)?;
                for file in &differing {
                    set_aside(file, &spot.real, keep, &folder)?;
                }
                tracing::info!(account, ?keep, files = differing.len(), kept = %folder.display(), "saves chosen, the others set aside");
                kept = Some(folder);
            }
        }
        self.prepare(account, installed)?;
        Ok(kept)
    }

    fn new_kept_folder(&self, account: &str) -> Result<PathBuf> {
        let parent = self.kept_dir()?;
        fs::create_dir_all(&parent).map_err(Error::io(&parent))?;
        let account = id_component(account)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        let mut attempt = now;
        loop {
            let folder = parent.join(format!("{account}-{attempt}"));
            match fs::create_dir(&folder) {
                Ok(()) => return Ok(folder),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => attempt = attempt.saturating_add(1),
                Err(err) => return Err(Error::io(&folder)(err)),
            }
        }
    }
}

fn set_aside(file: &Differing, real: &Path, keep: KeepSaves, kept: &Path) -> Result<()> {
    let (from, relative) = match (keep, &file.real) {
        (KeepSaves::Played, Some(other)) => (other, other.strip_prefix(real).unwrap_or(&file.relative)),
        (KeepSaves::Install, _) | (_, None) => (&file.played, file.relative.as_path()),
    };
    let to = kept.join(relative);
    let metadata = match from.symlink_metadata() {
        Ok(metadata) => metadata,
        // Several files stood behind one that already went.
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) => return Ok(()),
        Err(err) => return Err(Error::io(from)(err)),
    };
    if metadata.is_file() {
        return move_new(from, &to);
    }
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).map_err(Error::io(parent))?;
    }
    fs::rename(from, &to).map_err(Error::io(from))
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;
    use std::error::Error as StdError;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::time::Duration;

    use super::*;
    use crate::game::Store;
    use crate::tree::Prepared;

    pub(super) type Tested = core::result::Result<(), Box<dyn StdError>>;

    /// A library with a game, its saves in `Saves` and a mod turned on for account `1`; deleted when
    /// dropped, so also by a test that fails.
    pub(super) struct Lab {
        pub(super) base: PathBuf,
        pub(super) install: PathBuf,
        pub(super) saves: PathBuf,
        pub(super) mods: GameMods,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.base) {
                tracing::warn!(%err, "a test's library was left behind");
            }
        }
    }

    impl Lab {
        pub(super) fn new(name: &str) -> core::result::Result<Self, Box<dyn StdError>> {
            let base = std::env::temp_dir().join(format!("decanter-saves-{name}-{}", std::process::id()));
            let install = base.join("common/Game");
            let lab = Self {
                saves: install.join("Saves"),
                mods: GameMods::new(&install, Store::Gog, "2")?,
                install,
                base,
            };
            put(&lab.install.join("bin/game.exe"), "game")?;
            put(&lab.install.join("data.pak"), "data")?;
            put(&lab.saves.join("before.sav"), "before")?;
            lab.add_mod("1", &[("data.pak", "modded")])?;
            Ok(lab)
        }

        pub(super) fn add_mod(&self, account: &str, files: &[(&str, &str)]) -> Tested {
            let source = self.base.join(format!("added-{}", uuid::Uuid::new_v4()));
            for (path, text) in files {
                put(&source.join(path), text)?;
            }
            self.mods.import_folder(&source, account, true)?;
            Ok(())
        }

        pub(super) fn with(saves: Option<&Path>) -> Installed<'_> {
            Installed {
                build_id: "A",
                saves,
                program: None,
                before_moving: &|| Ok(()),
            }
        }

        pub(super) fn play(
            &self,
            account: &str,
            saves: Option<&Path>,
        ) -> core::result::Result<Prepared, Box<dyn StdError>> {
            Ok(self.mods.prepare(account, Self::with(saves))?.ok_or("no play tree")?)
        }

        /// A play tree as made before its save folder was a link, or while that was not known.
        pub(super) fn old_tree(&self, account: &str) -> core::result::Result<PathBuf, Box<dyn StdError>> {
            let prepared = self.play(account, None)?;
            assert_eq!(prepared.saves, SaveFolder::Elsewhere);
            Ok(prepared.root.join("Saves"))
        }
    }

    pub(super) fn put(path: &Path, text: &str) -> Tested {
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        fs::write(path, text)?;
        Ok(())
    }

    pub(super) fn read(path: &Path) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    pub(super) fn is_symlink(path: &Path) -> bool {
        path.symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink())
    }

    #[test]
    fn what_the_modded_game_does_to_its_saves_happens_in_the_install() -> Tested {
        let lab = Lab::new("written")?;
        put(&lab.saves.join("doomed.sav"), "old")?;
        let prepared = lab.play("1", Some(&lab.saves))?;
        let played = prepared.root.join("Saves");

        put(&played.join("new.sav"), "new")?;
        put(&played.join("slot/deep.sav"), "deep")?;
        put(&played.join("before.tmp"), "replaced")?;
        fs::rename(played.join("before.tmp"), played.join("before.sav"))?;
        fs::remove_file(played.join("doomed.sav"))?;
        put(&prepared.root.join("game.cfg"), "config")?;

        assert_eq!(prepared.saves, SaveFolder::Linked(lab.saves.clone()));
        assert!(!fs::read_link(&played)?.is_absolute());
        for _ in 0..2_u8 {
            assert_eq!(read(&lab.saves.join("new.sav")).as_deref(), Some("new"));
            assert_eq!(read(&lab.saves.join("slot/deep.sav")).as_deref(), Some("deep"));
            assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("replaced"));
            assert!(!lab.saves.join("doomed.sav").exists());
            // Everything else the game writes stays the account's, and the mods stay on.
            assert!(!lab.install.join("game.cfg").exists());
            assert_eq!(read(&prepared.root.join("data.pak")).as_deref(), Some("modded"));
            assert_eq!(read(&lab.install.join("data.pak")).as_deref(), Some("data"));
            let written = lab.mods.written_by_game("1")?;
            assert_eq!(written.iter().map(ModPath::as_str).collect::<Vec<_>>(), ["game.cfg"]);
            lab.play("1", Some(&lab.saves))?;
        }
        Ok(())
    }

    #[test]
    fn saves_only_the_play_tree_has_move_into_the_install() -> Tested {
        let lab = Lab::new("adopted")?;
        put(&lab.saves.join("Same.sav"), "same")?;
        put(&lab.saves.join("Profile/a.sav"), "a")?;
        let played = lab.old_tree("1")?;
        fs::remove_file(played.join("Same.sav"))?;
        put(&played.join("same.SAV"), "same")?;
        put(&played.join("only.sav"), "only")?;
        put(&played.join("profile/b.sav"), "b")?;
        // The game, asking for the folder by another case.
        let root = played.parent().ok_or("root")?;
        put(&root.join("SAVES/other.sav"), "other")?;
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        File::options()
            .write(true)
            .open(played.join("only.sav"))?
            .set_modified(old)?;

        let prepared = lab.play("1", Some(&lab.saves))?;

        assert_eq!(prepared.saves, SaveFolder::Linked(lab.saves.clone()));
        assert!(is_symlink(&played));
        assert!(!root.join("SAVES").exists());
        assert!(!root.join(PENDING).exists());
        assert_eq!(read(&lab.saves.join("only.sav")).as_deref(), Some("only"));
        assert_eq!(lab.saves.join("only.sav").metadata()?.modified()?, old);
        assert_eq!(read(&lab.saves.join("Profile/b.sav")).as_deref(), Some("b"));
        assert_eq!(read(&lab.saves.join("other.sav")).as_deref(), Some("other"));
        assert_eq!(read(&lab.saves.join("Same.sav")).as_deref(), Some("same"));
        assert!(!lab.saves.join("same.SAV").exists());
        assert!(!lab.saves.join("profile").exists());
        Ok(())
    }

    #[test]
    fn saves_move_into_the_install_only_once_that_is_allowed() -> Tested {
        let lab = Lab::new("allowed")?;
        let played = lab.old_tree("1")?;
        put(&played.join("only.sav"), "only")?;
        let asked = Cell::new(0_u8);
        let play = |is_allowed: bool| {
            let before_moving = || {
                asked.set(asked.get().saturating_add(1));
                assert!(!lab.saves.join("only.sav").exists());
                is_allowed.then_some(()).ok_or_else(|| io::Error::other("in use"))
            };
            lab.mods.prepare(
                "1",
                Installed {
                    before_moving: &before_moving,
                    ..Lab::with(Some(&lab.saves))
                },
            )
        };

        let refused = play(false)?.ok_or("no play tree")?;
        assert!(
            matches!(&refused.saves, SaveFolder::InPlay(Unlinked::Failed(reason)) if reason.contains("in use")),
            "{:?}",
            refused.saves
        );
        assert_eq!(read(&played.join("only.sav")).as_deref(), Some("only"));
        assert_eq!(read(&played.join("before.sav")).as_deref(), Some("before"));
        assert!(!refused.root.join(PENDING).exists());
        for _ in 0..2_u8 {
            let linked = play(true)?.ok_or("no play tree")?;
            assert_eq!(linked.saves, SaveFolder::Linked(lab.saves.clone()));
            assert_eq!(read(&lab.saves.join("only.sav")).as_deref(), Some("only"));
            assert_eq!(asked.get(), 2);
        }
        Ok(())
    }

    #[test]
    fn saves_that_differ_are_both_kept_until_one_is_chosen() -> Tested {
        for keep in [KeepSaves::Played, KeepSaves::Install] {
            let lab = Lab::new(&format!("differs-{keep:?}"))?;
            put(&lab.saves.join("blocked"), "a file")?;
            let played = lab.old_tree("1")?;
            fs::remove_file(played.join("before.sav"))?;
            put(&played.join("before.sav"), "played")?;
            fs::remove_file(played.join("blocked"))?;
            put(&played.join("blocked/in.sav"), "in")?;
            put(&played.join("only.sav"), "only")?;

            for _ in 0..2_u8 {
                let prepared = lab.play("1", Some(&lab.saves))?;
                let differs = vec!["before.sav".to_owned(), "blocked/in.sav".to_owned()];
                assert_eq!(prepared.saves, SaveFolder::InPlay(Unlinked::Differs(differs.clone())));
                assert_eq!(lab.mods.save_state("1", Lab::with(Some(&lab.saves)))?.differs, differs);
                assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
                assert_eq!(read(&played.join("before.sav")).as_deref(), Some("played"));
                assert!(!lab.saves.join("only.sav").exists());
                assert_eq!(read(&played.join("only.sav")).as_deref(), Some("only"));
            }

            let kept = lab
                .mods
                .choose_saves("1", Lab::with(Some(&lab.saves)), keep)?
                .ok_or("nothing kept")?;
            assert!(is_symlink(&played));
            assert_eq!(read(&lab.saves.join("only.sav")).as_deref(), Some("only"));
            let (chosen, other) = match keep {
                KeepSaves::Played => ("played", "before"),
                KeepSaves::Install => ("before", "played"),
            };
            assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some(chosen));
            assert_eq!(read(&kept.join("before.sav")).as_deref(), Some(other));
            match keep {
                KeepSaves::Played => {
                    assert_eq!(read(&lab.saves.join("blocked/in.sav")).as_deref(), Some("in"));
                    assert_eq!(read(&kept.join("blocked")).as_deref(), Some("a file"));
                }
                KeepSaves::Install => {
                    assert_eq!(read(&lab.saves.join("blocked")).as_deref(), Some("a file"));
                    assert_eq!(read(&kept.join("blocked/in.sav")).as_deref(), Some("in"));
                }
            }
            assert!(
                lab.mods
                    .save_state("1", Lab::with(Some(&lab.saves)))?
                    .differs
                    .is_empty()
            );
            // The saves set aside outlive the mods.
            lab.mods.remove_all()?;
            assert_eq!(read(&kept.join("before.sav")).as_deref(), Some(other));
        }
        Ok(())
    }

    #[test]
    fn a_mods_files_never_reach_the_installs_save_folder() -> Tested {
        let lab = Lab::new("mod-saves")?;
        lab.add_mod("1", &[("saves/before.sav", "mod"), ("Saves/extra/mod.sav", "mod")])?;
        let played = lab.old_tree("1")?;
        assert_eq!(read(&played.join("before.sav")).as_deref(), Some("mod"));

        for _ in 0..2_u8 {
            let prepared = lab.play("1", Some(&lab.saves))?;
            let left_out: Vec<_> = prepared.left_out_of_saves.iter().map(ModPath::folded).collect();
            assert_eq!(left_out, ["saves/before.sav", "saves/extra/mod.sav"]);
            assert_eq!(prepared.saves, SaveFolder::Linked(lab.saves.clone()));
            assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
            assert!(!is_symlink(&lab.saves.join("before.sav")));
            assert!(!lab.saves.join("extra").exists());
        }
        let state = lab.mods.save_state("1", Lab::with(Some(&lab.saves)))?;
        assert_eq!(state.left_out.len(), 2);
        lab.mods.set_active("1", false)?;
        let state = lab.mods.save_state("1", Lab::with(Some(&lab.saves)))?;
        assert!(state.left_out.is_empty());
        Ok(())
    }

    #[test]
    fn the_install_itself_or_its_programs_folder_is_never_linked() -> Tested {
        let lab = Lab::new("root")?;
        let outside = lab.base.join("Documents/Saves");
        put(&outside.join("a.sav"), "a")?;
        let program = lab.install.join("bin/game.exe");
        for (saves, expected) in [
            (lab.install.clone(), SaveFolder::InPlay(Unlinked::WholeInstall)),
            (lab.install.join("Saves/.."), SaveFolder::InPlay(Unlinked::WholeInstall)),
            (lab.install.join("Bin"), SaveFolder::InPlay(Unlinked::HoldsProgram)),
            (outside, SaveFolder::Elsewhere),
            (lab.install.join("../.."), SaveFolder::Elsewhere),
        ] {
            // Linked first, since a folder corrected afterwards has to undo it.
            assert!(is_symlink(&lab.play("1", Some(&lab.saves))?.root.join("Saves")));
            let installed = Installed {
                program: Some(&program),
                ..Lab::with(Some(&saves))
            };
            let prepared = lab.mods.prepare("1", installed)?.ok_or("no play tree")?;
            assert_eq!(prepared.saves, expected, "{}", saves.display());
            for folder in ["", "bin", "Saves"] {
                assert!(prepared.root.join(folder).symlink_metadata()?.is_dir(), "{folder:?}");
            }
            assert!(is_symlink(&prepared.root.join("Saves/before.sav")));
            assert_eq!(read(&lab.saves.join("before.sav")).as_deref(), Some("before"));
        }
        Ok(())
    }

    #[test]
    fn rebuilding_or_removing_a_play_tree_leaves_the_saves() -> Tested {
        let lab = Lab::new("removed")?;
        let expect_saves = |when: &str| {
            for name in ["before.sav", "new.sav"] {
                assert!(lab.saves.join(name).is_file(), "{name} gone {when}");
            }
        };
        let played = lab.play("1", Some(&lab.saves))?.root.join("Saves");
        put(&played.join("new.sav"), "new")?;
        assert_eq!(lab.mods.play_size("1")?, 0);

        for id in lab.mods.enabled("1")? {
            lab.mods.set_enabled("1", &id, false)?;
        }
        lab.play("1", Some(&lab.saves))?;
        expect_saves("with every mod off");
        lab.play("1", None)?;
        assert!(is_symlink(&played), "unlinked while the folder is not known");
        expect_saves("while the folder is not known");
        lab.play("1", Some(&lab.install.join("data")))?;
        expect_saves("after another folder was set");

        lab.play("1", Some(&lab.saves))?;
        assert!(is_symlink(&played));
        lab.mods.remove_play("1")?;
        assert!(!played.exists());
        expect_saves("after removing the play tree");

        lab.add_mod("1", &[("a.txt", "a")])?;
        lab.play("1", Some(&lab.saves))?;
        assert!(is_symlink(&played));
        lab.mods.remove_all()?;
        assert!(!lab.mods.dir().exists());
        expect_saves("after removing the mods");
        Ok(())
    }

    #[test]
    fn nothing_placed_before_is_looked_for_in_the_install() -> Tested {
        let lab = Lab::new("forgotten")?;
        lab.old_tree("1")?;
        let record_path = lab.mods.record_path("1")?;
        let has_saves = |record: &Record| record.links.keys().any(|path| holds("saves", &path.folded()));
        let mut record = tree::read_record(&record_path)?;
        assert!(has_saves(&record));
        let play = lab.mods.play_dir("1")?;
        settle(&lab.mods, &play, &record_path, Lab::with(Some(&lab.saves)), &mut record)?;
        for record in [record, tree::read_record(&record_path)?] {
            assert!(!has_saves(&record));
            assert_eq!(record.saves.as_ref().map(ModPath::as_str), Some("Saves"));
        }
        Ok(())
    }

    #[test]
    fn accounts_with_one_install_share_its_saves_and_lose_none_becoming_so() -> Tested {
        let lab = Lab::new("accounts")?;
        lab.add_mod("9", &[("b.txt", "b")])?;
        let (first, second) = (lab.old_tree("1")?, lab.old_tree("9")?);
        put(&first.join("slot.sav"), "first")?;
        put(&second.join("slot.sav"), "second")?;

        assert_eq!(
            lab.play("1", Some(&lab.saves))?.saves,
            SaveFolder::Linked(lab.saves.clone())
        );
        assert_eq!(
            lab.play("9", Some(&lab.saves))?.saves,
            SaveFolder::InPlay(Unlinked::Differs(vec!["slot.sav".to_owned()]))
        );
        assert_eq!(read(&first.join("slot.sav")).as_deref(), Some("first"));
        assert_eq!(read(&second.join("slot.sav")).as_deref(), Some("second"));

        let kept = lab
            .mods
            .choose_saves("9", Lab::with(Some(&lab.saves)), KeepSaves::Install)?
            .ok_or("nothing kept")?;
        assert_eq!(read(&kept.join("slot.sav")).as_deref(), Some("second"));
        put(&second.join("shared.sav"), "shared")?;
        assert_eq!(read(&first.join("shared.sav")).as_deref(), Some("shared"));
        assert_eq!(read(&second.join("slot.sav")).as_deref(), Some("first"));
        Ok(())
    }

    #[test]
    fn where_no_link_can_be_made_the_saves_stay_as_they_were() -> Tested {
        let lab = Lab::new("refused")?;
        let saves = lab.install.join("user/Saves");
        put(&saves.join("before.sav"), "before")?;
        let played = lab.play("1", None)?.root.join("user/Saves");
        put(&played.join("only.sav"), "only")?;
        let parent = played.parent().ok_or("parent")?;
        fs::set_permissions(parent, fs::Permissions::from_mode(0o555))?;
        let refused = lab.play("1", Some(&saves));
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;

        assert!(matches!(refused?.saves, SaveFolder::InPlay(Unlinked::Failed(_))));
        assert_eq!(read(&played.join("only.sav")).as_deref(), Some("only"));
        assert_eq!(read(&played.join("before.sav")).as_deref(), Some("before"));
        assert!(!saves.join("only.sav").exists());
        assert_eq!(lab.play("1", Some(&saves))?.saves, SaveFolder::Linked(saves.clone()));
        assert_eq!(read(&saves.join("only.sav")).as_deref(), Some("only"));
        Ok(())
    }

    #[test]
    fn a_link_in_the_play_tree_is_never_followed_to_move_saves() -> Tested {
        let lab = Lab::new("links")?;
        let elsewhere = lab.base.join("elsewhere");
        put(&elsewhere.join("mine.sav"), "mine")?;
        let played = lab.old_tree("1")?;
        symlink(&elsewhere, played.join("folder"))?;
        assert_eq!(
            lab.play("1", Some(&lab.saves))?.saves,
            SaveFolder::InPlay(Unlinked::Differs(vec!["folder".to_owned()]))
        );
        lab.mods
            .choose_saves("1", Lab::with(Some(&lab.saves)), KeepSaves::Played)?;
        assert!(is_symlink(&played));
        assert!(!lab.saves.join("folder").exists());

        // The whole folder a link of somebody else's.
        lab.mods.remove_play("1")?;
        let root = lab.play("1", None)?.root;
        fs::remove_dir_all(root.join("Saves"))?;
        symlink(&elsewhere, root.join("Saves"))?;
        let prepared = lab.play("1", Some(&lab.saves))?;
        assert!(matches!(prepared.saves, SaveFolder::InPlay(Unlinked::Failed(_))));
        assert_eq!(fs::read_link(root.join("Saves"))?, elsewhere);
        assert_eq!(read(&elsewhere.join("mine.sav")).as_deref(), Some("mine"));
        Ok(())
    }

    #[test]
    fn a_pass_cut_short_is_finished_by_the_next() -> Tested {
        let lab = Lab::new("cut")?;
        let played = lab.old_tree("1")?;
        // Stopped between recording the link and putting it in place, a save moved already.
        put(&lab.saves.join("moved.sav"), "moved")?;
        put(&played.join("left.sav"), "left")?;
        let root = played.parent().ok_or("root")?;
        symlink("nowhere", root.join(PENDING))?;
        let record_path = lab.mods.record_path("1")?;
        let mut record = tree::read_record(&record_path)?;
        record.saves = Some(ModPath::parse("Saves")?);
        tree::write_record(&record_path, &record)?;

        let prepared = lab.play("1", Some(&lab.saves))?;
        assert_eq!(prepared.saves, SaveFolder::Linked(lab.saves.clone()));
        assert!(!is_symlink(&root.join(PENDING)));
        for name in ["moved.sav", "left.sav", "before.sav"] {
            assert!(lab.saves.join(name).is_file(), "{name}");
        }

        // Gone with a reinstall: the game needs the folder behind the link.
        fs::remove_dir_all(&lab.saves)?;
        lab.play("1", Some(&lab.saves))?;
        assert!(lab.saves.is_dir());
        Ok(())
    }

    #[test]
    fn a_folder_the_game_has_not_made_yet_takes_the_play_trees_spelling() -> Tested {
        let lab = Lab::new("spelling")?;
        let root = lab.play("1", None)?.root;
        put(&root.join("userdata/slot.sav"), "slot")?;
        let named = lab.install.join("UserData");
        let real = lab.install.join("userdata");
        assert_eq!(lab.play("1", Some(&named))?.saves, SaveFolder::Linked(real.clone()));
        assert_eq!(read(&real.join("slot.sav")).as_deref(), Some("slot"));
        assert!(!named.exists());
        assert_eq!(lab.mods.linked_saves("1", &named)?, Some(real));
        assert_eq!(lab.mods.linked_saves("1", &lab.saves)?, None);
        Ok(())
    }
}
