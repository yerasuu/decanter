//! Moving a game that already lives in another tool's Wine prefix —
//! Lutris, Bottles, Heroic, Steam's Proton, or one made by hand — into
//! decanter: the prefix moves into this profile's `compatdata`, with
//! whatever was installed in it, its registry and its saves, and the game
//! becomes an external game like any other.
//!
//! Moved or copied, the user's choice: a move is a rename on the same disk
//! and costs nothing, but leaves the other tool's entry pointing at a
//! prefix that is gone; a copy keeps that tool working, at the cost of the
//! space — these prefixes are often tens of GB — and of two copies of the
//! saves that drift apart from then on.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use crate::i18n::Text;

pub use super::transfer::{Mode, Progress};

/// Drops what a failed copy for `id` left behind, once nothing will retry it.
pub fn abandon(profile_id: &str, id: &str) {
    // In whichever folder the form was adding it to.
    for root in crate::core::library_for_profile(profile_id)
        .map(|library| library.roots())
        .unwrap_or_default()
    {
        super::transfer::discard_staging(&root.join("compatdata").join(profile_id).join(id));
    }
}

/// Drops every failed copy in `profile_id`'s library — for when no form is
/// open on any of them.
pub fn abandon_all(profile_id: &str) {
    for root in crate::core::library_for_profile(profile_id)
        .map(|library| library.roots())
        .unwrap_or_default()
    {
        super::transfer::discard_all_staging(&root.join("compatdata").join(profile_id));
    }
}

/// The Wine prefix proper under `picked` — the directory holding `drive_c`.
/// Steam's Proton (and tools copying it) keeps that in a `pfx` subdirectory;
/// picking `drive_c` itself is taken to mean its parent.
pub fn wine_root(picked: &Path) -> Option<PathBuf> {
    if picked.file_name().is_some_and(|name| name == "drive_c") {
        return picked.parent().map(Path::to_path_buf);
    }
    [picked.to_path_buf(), picked.join("pfx")]
        .into_iter()
        .find(|root| root.join("drive_c").is_dir())
}

/// Brings the prefix `picked` names into `profile_id`'s library under `id`,
/// then writes `draft` as that game — its executable remapped if it was
/// inside the prefix. Blocking: a copy, or a move to another disk, copies
/// every byte.
pub fn import(
    profile_id: &str,
    id: &str,
    picked: &Path,
    mode: Mode,
    progress: &Progress,
    draft: super::Draft,
) -> Result<(), Text> {
    let root = crate::achv_try!(wine_root(picked).ok_or_else(|| Text::new("external.errors.not_a_prefix")));
    if !decanter_runtime::Prefix::new(&root).processes().is_empty() {
        return Err(Text::new("external.errors.prefix_busy"));
    }
    let library = crate::achv_try!(super::library_in(profile_id, draft.library_root.as_deref()));
    let destination = crate::achv_try!(
        library
            .compatdata(profile_id, id)
            .ok_or_else(|| Text::new("external.errors.new_prefix"))
    );
    // An installer may already have made one for this draft; the imported
    // prefix replaces it only if it's still empty.
    if destination.exists() && std::fs::read_dir(&destination).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(Text::new("external.errors.has_prefix"));
    }
    if let Some(parent) = destination.parent() {
        crate::achv_try!(std::fs::create_dir_all(parent).map_err(|err| {
            Text::new("messages.errors.create_dir")
                .arg("path", parent.display())
                .arg("error", err)
        }));
    }
    tracing::info!(profile_id, id, from = %root.display(), to = %destination.display(), copy = mode == Mode::Copy, "importing prefix");
    crate::achv_try!(
        super::transfer::bring(&root, &destination, mode, progress.stop_flag(), |done| progress
            .record(done))
        .inspect_err(|err| tracing::error!(from = %root.display(), %err, "could not import prefix"))
    );
    let executable = match draft.executable.strip_prefix(&root) {
        Ok(relative) => destination.join(relative),
        // Outside the prefix: it stays where it is.
        Err(_) => draft.executable,
    };
    let draft = super::Draft { executable, ..draft };
    if let Err(err) = super::save(profile_id, id, draft) {
        // Nothing points at the new prefix without its manifest: a moved
        // one goes back where the other tool expects it, a copy goes.
        let undo = match mode {
            Mode::Move => super::transfer::bring(&destination, &root, Mode::Move, &AtomicBool::new(false), |_| {}),
            Mode::Copy => std::fs::remove_dir_all(&destination).map_err(|err| super::transfer::Error::Clean {
                path: destination.clone(),
                err,
            }),
        };
        if let Err(undo) = undo {
            tracing::error!(prefix = %destination.display(), %undo, "could not undo a failed import");
        }
        return Err(err);
    }
    // After the save, so that undoing a failed one finds the old folder whole to go back into.
    let is_steam_layout = root != picked && root.parent() == Some(picked);
    if is_steam_layout {
        adopt_proton_files(picked, &destination, mode);
    }
    tracing::info!(profile_id, id, "prefix imported");
    Ok(())
}

/// A Steam-style prefix keeps Proton's bookkeeping (`version`,
/// `tracked_files`, `config_info`) beside `pfx`, where Proton reads it to
/// tell an existing prefix from a new one. umu's layout keeps it beside
/// `drive_c`, so it comes in alongside. After a move the old folder goes
/// only once empty: what could not be carried, or is no file of Proton's
/// (a folder, a link), stays in it.
fn adopt_proton_files(old_root: &Path, destination: &Path, mode: Mode) {
    let entries = match std::fs::read_dir(old_root) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::warn!(dir = %old_root.display(), %err, "could not read the old prefix's folder, proton's files stay in it");
            return;
        }
    };
    for entry in entries.flatten() {
        let target = destination.join(entry.file_name());
        let is_file = entry.file_type().is_ok_and(|kind| kind.is_file());
        if !is_file || target.exists() {
            continue;
        }
        let carried = match mode {
            Mode::Move => std::fs::rename(entry.path(), &target).or_else(|err| {
                tracing::debug!(file = %entry.path().display(), %err, "could not rename a proton file, copying it");
                copy_whole(&entry.path(), &target).and_then(|()| std::fs::remove_file(entry.path()))
            }),
            Mode::Copy => copy_whole(&entry.path(), &target),
        };
        if let Err(err) = carried {
            tracing::warn!(file = %entry.path().display(), %err, "could not carry a proton file over");
        }
    }
    if mode == Mode::Copy {
        return;
    }
    if let Err(err) = std::fs::remove_dir(old_root) {
        tracing::warn!(dir = %old_root.display(), %err, "the old prefix's folder is kept with what was not carried over");
    }
}

/// A copy that fails leaves nothing at `target`, since Proton would read half a file as its own.
fn copy_whole(source: &Path, target: &Path) -> std::io::Result<()> {
    let copied = std::fs::copy(source, target).map(drop);
    if copied.is_err()
        && let Err(err) = std::fs::remove_file(target)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(file = %target.display(), %err, "could not remove a half-copied proton file");
    }
    copied
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Steam-style folder whose `pfx` has already gone, and where it went.
    fn moved_prefix(name: &str) -> std::io::Result<(PathBuf, PathBuf, PathBuf)> {
        let base = std::env::temp_dir().join(format!("decanter-import-{name}-{}", std::process::id()));
        let (old_root, destination) = (base.join("old"), base.join("new"));
        std::fs::create_dir_all(&old_root)?;
        std::fs::create_dir_all(&destination)?;
        std::fs::write(old_root.join("version"), "proton-10")?;
        std::fs::write(old_root.join("config_info"), "config")?;
        Ok((base, old_root, destination))
    }

    #[test]
    fn a_moved_prefix_takes_protons_files_and_leaves_no_empty_folder() -> std::io::Result<()> {
        let (base, old_root, destination) = moved_prefix("files")?;
        adopt_proton_files(&old_root, &destination, Mode::Move);
        let version = std::fs::read_to_string(destination.join("version"))?;
        let is_old_gone = !old_root.exists();
        std::fs::remove_dir_all(&base)?;
        assert_eq!(version, "proton-10");
        assert!(is_old_gone);
        Ok(())
    }

    #[test]
    fn what_is_not_carried_is_not_deleted() -> std::io::Result<()> {
        let (base, old_root, destination) = moved_prefix("kept")?;
        std::fs::create_dir_all(old_root.join("backup"))?;
        std::fs::write(old_root.join("backup").join("save"), "save")?;
        std::fs::write(destination.join("config_info"), "already there")?;
        adopt_proton_files(&old_root, &destination, Mode::Move);
        let save = std::fs::read_to_string(old_root.join("backup").join("save"));
        let old_config = std::fs::read_to_string(old_root.join("config_info"));
        let new_config = std::fs::read_to_string(destination.join("config_info"))?;
        std::fs::remove_dir_all(&base)?;
        assert_eq!(save?, "save");
        assert_eq!(old_config?, "config");
        assert_eq!(new_config, "already there");
        Ok(())
    }
}
