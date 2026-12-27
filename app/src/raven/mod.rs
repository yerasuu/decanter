//! The Windows programs added to the Raven section (decision #1069): filed like external games,
//! one manifest per program read and written by the same [`Library`] code, but in Raven's own
//! folder (`<raven>/manifests/<profile>/`) so they never show as games of the library, each with a
//! Raven prefix of its own at `<raven>/prefixes/<id>`. The program's file is never copied, changed
//! or moved; one installed by [`installer`] lives in that prefix.

pub mod installer;

use std::path::{Component, Path, PathBuf};

use decanter_core::{FolderGrant, GameArt, InstalledGame, Library, Storefront};

use crate::external::probe::{self, Kind};
use crate::i18n::Text;

/// Raven's folder of the active library, read as a library of its own.
fn store() -> Option<Library> {
    decanter_runtime::runner::raven_dir().map(Library::new)
}

/// Every program of `profile_id`, by name.
pub fn list(profile_id: &str) -> Vec<InstalledGame> {
    let Some(store) = store() else {
        return Vec::new();
    };
    let mut programs: Vec<InstalledGame> = store.scan(profile_id).into_values().collect();
    for program in &mut programs {
        follow(program);
    }
    programs.sort_by_cached_key(|program| program.name.to_lowercase());
    programs
}

/// Whether `game_id` of `account_id` is one of the section's programs rather than a game of the
/// library: where its manifest is filed is what decides how it starts.
pub fn is_program(account_id: &str, game_id: &str) -> bool {
    store()
        .and_then(|store| store.manifest_path(account_id, Storefront::Unspecified, game_id))
        .is_some_and(|path| path.is_file())
}

/// The program's Raven prefix; `None` for an id that is no uuid, which then never names a folder.
pub fn prefix(game_id: &str) -> Option<PathBuf> {
    uuid::Uuid::parse_str(game_id).ok()?;
    decanter_runtime::runner::raven_dir().map(|dir| dir.join("prefixes").join(game_id))
}

/// Points a program installed in its own prefix at where the library is now.
fn follow(program: &mut InstalledGame) {
    let moved = prefix(&program.game_id)
        .zip(program.launch_executable.as_deref())
        .and_then(|(prefix, executable)| rebased(Path::new(executable), &prefix))
        .filter(|executable| executable.is_file());
    if let Some(executable) = moved {
        program.launch_executable = Some(executable.to_string_lossy().into_owned());
    }
}

/// Where `executable`, filed as a file of the prefix named like `prefix` in a library that was
/// somewhere else, is in `prefix`; `None` for any other file.
fn rebased(executable: &Path, prefix: &Path) -> Option<PathBuf> {
    if executable.starts_with(prefix) {
        return None;
    }
    let id = prefix.file_name()?;
    let mut parts = executable.components();
    while let Some(part) = parts.next() {
        if part.as_os_str() != "prefixes" {
            continue;
        }
        let mut rest = parts.clone();
        if rest.next().is_some_and(|part| part.as_os_str() == id) {
            let inside = rest.as_path();
            let is_plain = inside.components().all(|part| matches!(part, Component::Normal(_)));
            return (is_plain && inside.starts_with("drive_c")).then(|| prefix.join(inside));
        }
    }
    None
}

/// Whether the program was installed in its own prefix, so removing it deletes the program too.
pub fn is_installed(program: &InstalledGame) -> bool {
    prefix(&program.game_id)
        .zip(program.launch_executable.as_deref())
        .is_some_and(|(prefix, executable)| Path::new(executable).starts_with(prefix))
}

/// Whether `id` is an installation still running or waiting for its program to be picked.
pub fn is_install(profile_id: &str, id: &str) -> bool {
    decanter_runtime::runner::raven_dir().is_some_and(|raven| installer::is_pending(&raven, profile_id, id))
}

/// A program of the section as its manifest files it.
pub fn manifest(profile_id: &str, id: &str, name: String, executable: String) -> InstalledGame {
    InstalledGame {
        account_id: profile_id.to_owned(),
        storefront: Storefront::Unspecified,
        game_id: id.to_owned(),
        name,
        // The manifest format needs a single path component here; nothing is installed.
        install_dir: id.to_owned(),
        build_id: String::new(),
        size_on_disk: None,
        size_fingerprint: None,
        launch_executable: Some(executable),
        last_played: None,
        proton: None,
        branch: None,
        language: None,
        dlcs: Default::default(),
        folder_grant: None,
        cloud_save_path: None,
        cloud_save_last_sync: None,
        umu_id: None,
        umu_store: None,
        prefix_of: None,
        art: GameArt::default(),
    }
}

/// Adds the Windows program at `path` to `profile_id`'s section, or finds the one it already is.
/// Blocking: reads the file and writes the manifest.
///
/// # Errors
/// When the file is no Windows program or the manifest can't be written; the text is ready to show.
pub fn add(profile_id: &str, path: &Path) -> Result<InstalledGame, Text> {
    let found = match probe::probe(path) {
        Ok(found) if found.kind == Kind::Windows => found,
        Ok(_) => return Err(Text::new("raven.errors.not_windows")),
        Err(refusal) => {
            tracing::info!(path = %path.display(), %refusal, "file refused for Raven");
            return Err(crate::external::dropped::localized(&refusal));
        }
    };
    let executable = found.executable.to_string_lossy().into_owned();
    if let Some(existing) = list(profile_id)
        .into_iter()
        .find(|program| program.launch_executable.as_deref() == Some(executable.as_str()))
    {
        tracing::info!(profile_id, id = %existing.game_id, "program is already in the Raven section");
        return Ok(existing);
    }
    let Some(store) = store() else {
        return Err(Text::new("raven.errors.no_library"));
    };
    let id = uuid::Uuid::new_v4().to_string();
    let program = manifest(profile_id, &id, found.title, executable);
    store.write_manifest(&program).map_err(|err| {
        tracing::error!(profile_id, id, %err, "could not add a program to the Raven section");
        Text::new("raven.errors.save").arg("error", err)
    })?;
    tracing::info!(profile_id, id, name = %program.name, "program added to the Raven section");
    Ok(program)
}

/// Forgets the program and deletes its Raven prefix with the `.apps`, `.layers` and `.snapshots`
/// folders Raven keeps beside it. Blocking.
///
/// # Errors
/// When the manifest or the prefix can't be removed; the text is ready to show.
pub fn remove(profile_id: &str, id: &str) -> Result<(), Text> {
    let Some(store) = store() else {
        return Err(Text::new("raven.errors.no_library"));
    };
    store
        .remove_manifest(profile_id, Storefront::Unspecified, id)
        .map_err(|err| Text::new("raven.errors.remove").arg("error", err))?;
    if let Some(prefix) = prefix(id) {
        delete_prefix(profile_id, id, &prefix)?;
    }
    tracing::info!(profile_id, id, "program removed from the Raven section");
    Ok(())
}

/// The `.apps`, `.layers` and `.snapshots` folders Raven keeps beside a prefix.
fn beside(prefix: &Path) -> [PathBuf; 3] {
    [".apps", ".layers", ".snapshots"].map(|suffix| {
        let mut name = prefix.as_os_str().to_owned();
        name.push(suffix);
        PathBuf::from(name)
    })
}

/// The prefix with what Raven keeps beside it, never following a link out of them.
fn delete_prefix(profile_id: &str, id: &str, prefix: &Path) -> Result<(), Text> {
    for folder in beside(prefix) {
        remove_folder(profile_id, id, &folder)?;
    }
    remove_folder(profile_id, id, prefix)
}

/// A folder already gone is removed; a symlink is unlinked, never followed.
fn remove_folder(profile_id: &str, id: &str, folder: &Path) -> Result<(), Text> {
    match std::fs::remove_dir_all(folder) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => {
            tracing::error!(profile_id, id, path = %folder.display(), %err, "could not remove a Raven prefix folder");
            Err(Text::new("raven.errors.remove").arg("error", err))
        }
    }
}

/// Records how much of its executable's folder the program may reach, from its next start. Kept in
/// its manifest, outside the prefix, since the program can write anything inside that. Blocking.
///
/// # Errors
/// When the program's manifest is gone or can't be written; the text is ready to show.
pub fn set_folder_grant(profile_id: &str, id: &str, grant: Option<FolderGrant>) -> Result<(), Text> {
    let Some(store) = store() else {
        return Err(Text::new("raven.errors.no_library"));
    };
    let Some(mut program) = store.read_manifest(profile_id, Storefront::Unspecified, id) else {
        tracing::warn!(
            profile_id,
            id,
            "no manifest for the Raven program whose folder grant changed"
        );
        return Err(Text::new("raven.errors.not_found"));
    };
    program.folder_grant = grant;
    store.write_manifest(&program).map_err(|err| {
        tracing::error!(profile_id, id, %err, "could not save a Raven program's folder grant");
        Text::new("raven.errors.folder_grant").arg("error", err)
    })?;
    tracing::info!(profile_id, id, ?grant, "Raven program's folder grant changed");
    Ok(())
}

/// Stamps the program's manifest with when its session ended. Best-effort, as for a game.
pub fn record_last_played(program: &InstalledGame, now: i64) {
    let Some(store) = store() else {
        return;
    };
    let mut current = store
        .read_manifest(&program.account_id, Storefront::Unspecified, &program.game_id)
        .unwrap_or_else(|| program.clone());
    current.last_played = Some(now);
    if let Err(err) = store.write_manifest(&current) {
        tracing::warn!(id = %program.game_id, %err, "could not record when a Raven program last ran");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_program_installed_in_its_prefix_follows_a_moved_library() {
        let prefix = Path::new("/new/raven/prefixes/id");
        let moved = Path::new("/old/raven/prefixes/id/drive_c/Game/Game.exe");
        assert_eq!(rebased(moved, prefix), Some(prefix.join("drive_c/Game/Game.exe")));
        assert_eq!(rebased(Path::new("/home/deck/Game.exe"), prefix), None);
        assert_eq!(rebased(&prefix.join("drive_c/Game.exe"), prefix), None);
        assert_eq!(rebased(Path::new("/old/prefixes/id/drive_c/../../x.exe"), prefix), None);
    }
}
