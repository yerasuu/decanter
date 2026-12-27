//! A Windows installer run with Raven inside the prefix of a program that does not exist yet. A
//! record at `<raven>/installs/<profile>/<id>` holds the installer's path until the player picks the
//! installed program, or deletes the prefix; it also proves decanter made that prefix, so nothing
//! else is ever deleted. Everything inside a prefix is written by the programs run in it, so it is
//! read without following symlinks and within bounds.

use std::path::{Path, PathBuf};

use decanter_core::{InstalledGame, Library};

use crate::external::probe::{self, Found, Kind};
use crate::external::unmanaged::NOT_THE_GAME;
use crate::i18n::Text;

/// An installation whose program was not picked yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub id: String,
    pub installer: PathBuf,
    /// The programs found in its prefix.
    pub found: Vec<PathBuf>,
}

/// Folders under `drive_c` that hold nothing the player installed: Windows' own, and the link to
/// the program decanter started.
const NOT_INSTALLED: [&str; 2] = ["windows", "launch"];

/// Bounds on a walk of what an installer and the program itself wrote.
const DEPTH: usize = 12;
const ENTRIES: usize = 50_000;
const OFFERED: usize = 100;

fn record(raven: &Path, profile_id: &str, id: &str) -> Option<PathBuf> {
    uuid::Uuid::parse_str(id).ok()?;
    Some(raven.join("installs").join(profile_id).join(id))
}

fn prefix(raven: &Path, id: &str) -> PathBuf {
    raven.join("prefixes").join(id)
}

/// Records an installation of `installer` and makes its empty prefix. Blocking.
///
/// # Errors
/// When the file is no Windows program ending in `.exe`, or nothing can be written; the text is
/// ready to show.
pub fn begin(raven: &Path, profile_id: &str, installer: &Path) -> Result<Pending, Text> {
    let is_exe = installer
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("exe"));
    if !is_exe {
        return Err(Text::new("raven.install.errors.not_exe"));
    }
    let installer = windows_program(installer)?.executable;
    let Some(installer_text) = installer.to_str() else {
        return Err(Text::new("raven.install.errors.not_exe"));
    };
    let id = uuid::Uuid::new_v4().to_string();
    let Some(record) = record(raven, profile_id, &id) else {
        return Err(Text::new("raven.errors.no_library"));
    };
    let made = record
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::create_dir_all(raven.join("prefixes")))
        // Recorded first: a record without a prefix is harmless, a prefix without one is never
        // deleted.
        .and_then(|()| std::fs::write(&record, installer_text))
        .and_then(|()| std::fs::create_dir(prefix(raven, &id)));
    made.map_err(|err| {
        tracing::error!(profile_id, id, %err, "could not prepare a Raven installation");
        Text::new("raven.install.errors.start").arg("error", err)
    })?;
    tracing::info!(profile_id, id, installer = %installer.display(), "Raven installation prepared");
    Ok(Pending {
        id,
        installer,
        found: Vec::new(),
    })
}

/// Every installation of `profile_id` still to be adopted or deleted, with the programs in each.
/// Blocking: walks their prefixes.
pub fn pending(raven: &Path, profile_id: &str) -> Vec<Pending> {
    let folder = raven.join("installs").join(profile_id);
    let entries = match std::fs::read_dir(&folder) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            tracing::warn!(path = %folder.display(), %err, "cannot read the Raven installations");
            return Vec::new();
        }
    };
    let mut pending: Vec<Pending> = entries
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            if !is_pending(raven, profile_id, &id) {
                return None;
            }
            let installer = std::fs::read_to_string(entry.path()).ok()?;
            Some(Pending {
                found: programs_in(&prefix(raven, &id)),
                installer: PathBuf::from(installer),
                id,
            })
        })
        .collect();
    pending.sort_by(|left, right| {
        left.installer
            .cmp(&right.installer)
            .then_with(|| left.id.cmp(&right.id))
    });
    pending
}

/// Whether `id` is an installation of `profile_id` still to be adopted or deleted.
pub fn is_pending(raven: &Path, profile_id: &str, id: &str) -> bool {
    record(raven, profile_id, id).is_some_and(|record| record.is_file())
}

/// The programs a player could mean among what an installer left in `prefix`: no link is followed
/// or offered, and the walk stops at [`DEPTH`], [`ENTRIES`] and [`OFFERED`]. Blocking.
pub fn programs_in(prefix: &Path) -> Vec<PathBuf> {
    let drive = prefix.join("drive_c");
    let is_folder = |path: &Path| std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir());
    if !is_folder(prefix) || !is_folder(&drive) {
        return Vec::new();
    }
    let mut programs = Vec::new();
    let mut folders = vec![(drive, 0)];
    let mut seen = 0;
    'walk: while let Some((folder, depth)) = folders.pop() {
        let entries = match std::fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::warn!(path = %folder.display(), %err, "cannot read a folder of a Raven prefix");
                continue;
            }
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > ENTRIES || programs.len() >= OFFERED {
                tracing::warn!(prefix = %prefix.display(), seen, "a Raven prefix holds more than is searched");
                break 'walk;
            }
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            // The name is shown and written into a manifest.
            if name.chars().any(char::is_control) {
                continue;
            }
            let name = name.to_lowercase();
            // `DirEntry::file_type` is the link's own, so neither kind below is ever a link.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                let is_windows = depth == 0 && NOT_INSTALLED.contains(&name.as_str());
                let is_temporary = name == "temp" && folder.ends_with("AppData/Local");
                if depth < DEPTH && !is_windows && !is_temporary {
                    folders.push((entry.path(), depth + 1));
                }
            } else if kind.is_file()
                && name.ends_with(".exe")
                && !NOT_THE_GAME.iter().any(|helper| name.starts_with(helper))
            {
                programs.push(entry.path());
            }
        }
    }
    programs.sort();
    programs
}

/// Makes `executable` of installation `id` a program of the section, running in that prefix.
/// Blocking.
///
/// # Errors
/// When `executable` is not one of the installation's programs or the manifest can't be written;
/// the text is ready to show.
pub fn adopt(raven: &Path, profile_id: &str, id: &str, executable: &Path) -> Result<InstalledGame, Text> {
    let Some(record) = record(raven, profile_id, id).filter(|record| record.is_file()) else {
        return Err(Text::new("raven.errors.not_found"));
    };
    if !programs_in(&prefix(raven, id))
        .iter()
        .any(|program| program == executable)
    {
        return Err(Text::new("raven.install.errors.gone"));
    }
    let Some(executable_text) = executable.to_str() else {
        return Err(Text::new("raven.install.errors.gone"));
    };
    let found = windows_program(executable)?;
    let program = super::manifest(profile_id, id, found.title, executable_text.to_owned());
    Library::new(raven.to_owned()).write_manifest(&program).map_err(|err| {
        tracing::error!(profile_id, id, %err, "could not add an installed program to the Raven section");
        Text::new("raven.errors.save").arg("error", err)
    })?;
    if let Err(err) = std::fs::remove_file(&record) {
        tracing::warn!(profile_id, id, %err, "could not remove the record of an adopted Raven installation");
    }
    tracing::info!(profile_id, id, name = %program.name, "installed program added to the Raven section");
    Ok(program)
}

/// Deletes installation `id` with everything in its prefix. Blocking.
///
/// # Errors
/// When there is no such installation or its folders can't be removed; the text is ready to show.
pub fn discard(raven: &Path, profile_id: &str, id: &str) -> Result<(), Text> {
    let Some(record) = record(raven, profile_id, id).filter(|record| record.is_file()) else {
        return Err(Text::new("raven.errors.not_found"));
    };
    super::delete_prefix(profile_id, id, &prefix(raven, id))?;
    std::fs::remove_file(&record).map_err(|err| Text::new("raven.errors.remove").arg("error", err))?;
    tracing::info!(profile_id, id, "Raven installation deleted");
    Ok(())
}

/// Forgets installation `id` if nothing was ever written in its prefix, so there is nothing to ask
/// the player about. Blocking.
pub fn discard_if_empty(raven: &Path, profile_id: &str, id: &str) -> bool {
    let Some(record) = record(raven, profile_id, id).filter(|record| record.is_file()) else {
        return false;
    };
    let prefix = prefix(raven, id);
    let has_kept = super::beside(&prefix)
        .iter()
        .any(|folder| folder.symlink_metadata().is_ok());
    // `remove_dir` only takes an empty folder.
    let is_gone = !has_kept
        && match std::fs::remove_dir(&prefix) {
            Ok(()) => true,
            Err(err) => err.kind() == std::io::ErrorKind::NotFound,
        };
    if is_gone && let Err(err) = std::fs::remove_file(&record) {
        tracing::warn!(profile_id, id, %err, "could not remove the record of a Raven installation");
    }
    is_gone
}

fn windows_program(path: &Path) -> Result<Found, Text> {
    match probe::probe(path) {
        Ok(found) if found.kind == Kind::Windows => Ok(found),
        Ok(_) => Err(Text::new("raven.errors.not_windows")),
        Err(refusal) => {
            tracing::info!(path = %path.display(), %refusal, "file refused for Raven");
            Err(crate::external::dropped::localized(&refusal))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;

    const PROFILE: &str = "profile";

    fn pe() -> Vec<u8> {
        let mut bytes = vec![0_u8; 0x200];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[0x3c..0x40].copy_from_slice(&0x80_u32.to_le_bytes());
        bytes[0x80..0x84].copy_from_slice(b"PE\0\0");
        bytes[0x84..0x86].copy_from_slice(&0x8664_u16.to_le_bytes());
        bytes[0x94..0x96].copy_from_slice(&0xf0_u16.to_le_bytes());
        bytes[0x96..0x98].copy_from_slice(&0x0022_u16.to_le_bytes());
        bytes[0x98..0x9a].copy_from_slice(&0x020b_u16.to_le_bytes());
        bytes
    }

    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> std::io::Result<Self> {
            let path = std::env::temp_dir().join(format!("decanter-raven-{name}-{}", std::process::id()));
            if path.exists() {
                fs::remove_dir_all(&path)?;
            }
            fs::create_dir_all(&path)?;
            Ok(Self(fs::canonicalize(path)?))
        }

        fn file(&self, path: &str) -> std::io::Result<PathBuf> {
            let path = self.0.join(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, pe())?;
            Ok(path)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0) {
                tracing::warn!(%err, "cannot remove a test folder");
            }
        }
    }

    fn message(text: Text) -> std::io::Error {
        std::io::Error::other(text.to_string())
    }

    type Outcome = Result<(), Box<dyn core::error::Error>>;

    #[test]
    fn an_installer_gets_a_record_and_an_empty_prefix() -> Outcome {
        let scratch = Scratch::new("begin")?;
        let setup = scratch.file("downloads/Setup.EXE")?;
        let raven = scratch.0.join("raven");
        let begun = begin(&raven, PROFILE, &setup).map_err(message)?;
        assert!(raven.join("prefixes").join(&begun.id).is_dir());
        assert!(is_pending(&raven, PROFILE, &begun.id));
        assert_eq!(pending(&raven, PROFILE), vec![begun]);
        Ok(())
    }

    #[test]
    fn what_is_no_exe_installer_is_refused_and_nothing_is_made() -> Outcome {
        let scratch = Scratch::new("refused")?;
        let raven = scratch.0.join("raven");
        let package = scratch.file("downloads/setup.msi")?;
        let text = scratch.0.join("downloads/notes.exe");
        fs::write(&text, "not a program")?;
        assert!(begin(&raven, PROFILE, &package).is_err());
        assert!(begin(&raven, PROFILE, &text).is_err());
        assert!(!raven.exists());
        Ok(())
    }

    #[test]
    fn only_programs_of_the_installation_are_offered() -> Outcome {
        let scratch = Scratch::new("scan")?;
        let outside = scratch.file("outside/Secret.exe")?;
        let game = scratch.file("prefix/drive_c/Program Files/Game/Game.EXE")?;
        let portable = scratch.file("prefix/drive_c/Games/tool.exe")?;
        for skipped in [
            "prefix/drive_c/windows/notepad.exe",
            "prefix/drive_c/launch/Setup.exe",
            "prefix/drive_c/Users/deck/AppData/Local/Temp/stub.exe",
            "prefix/drive_c/Program Files/Game/unins000.exe",
            "prefix/drive_c/Program Files/Game/vcredist_x64.exe",
            "prefix/drive_c/Program Files/Game/readme.txt",
            "prefix/drive_c/Program Files/Game/bad\nname.exe",
        ] {
            scratch.file(skipped)?;
        }
        let drive = scratch.0.join("prefix/drive_c");
        symlink(&outside, drive.join("Games/link.exe"))?;
        symlink(scratch.0.join("outside"), drive.join("Games/linked"))?;
        symlink(&drive, drive.join("Games/loop"))?;
        assert_eq!(programs_in(&scratch.0.join("prefix")), vec![portable, game]);
        Ok(())
    }

    #[test]
    fn a_drive_that_is_a_link_is_not_read() -> Outcome {
        let scratch = Scratch::new("linked-drive")?;
        scratch.file("outside/Secret.exe")?;
        fs::create_dir_all(scratch.0.join("prefix"))?;
        symlink(scratch.0.join("outside"), scratch.0.join("prefix/drive_c"))?;
        assert_eq!(programs_in(&scratch.0.join("prefix")), Vec::<PathBuf>::new());
        Ok(())
    }

    #[test]
    fn the_picked_program_keeps_the_prefix_and_ends_the_installation() -> Outcome {
        let scratch = Scratch::new("adopt")?;
        let setup = scratch.file("downloads/Setup.exe")?;
        let raven = scratch.0.join("raven");
        let begun = begin(&raven, PROFILE, &setup).map_err(message)?;
        let prefix = raven.join("prefixes").join(&begun.id);
        let outside = scratch.file("outside/Secret.exe")?;
        assert!(adopt(&raven, PROFILE, &begun.id, &outside).is_err());
        let game = scratch.file(&format!("raven/prefixes/{}/drive_c/Game/Game.exe", begun.id))?;
        let program = adopt(&raven, PROFILE, &begun.id, &game).map_err(message)?;
        assert_eq!(program.game_id, begun.id);
        assert_eq!(program.launch_executable.as_deref(), game.to_str());
        assert!(!is_pending(&raven, PROFILE, &begun.id));
        assert!(discard(&raven, PROFILE, &begun.id).is_err());
        assert!(prefix.is_dir());
        Ok(())
    }

    #[test]
    fn discarding_deletes_the_prefix_and_never_what_it_links_to() -> Outcome {
        let scratch = Scratch::new("discard")?;
        let setup = scratch.file("downloads/Setup.exe")?;
        let raven = scratch.0.join("raven");
        let begun = begin(&raven, PROFILE, &setup).map_err(message)?;
        let prefix = raven.join("prefixes").join(&begun.id);
        let kept = scratch.file("outside/kept.exe")?;
        symlink(scratch.0.join("outside"), prefix.join("link"))?;
        let snapshots = raven.join("prefixes").join(format!("{}.snapshots", begun.id));
        fs::create_dir_all(&snapshots)?;
        discard(&raven, PROFILE, &begun.id).map_err(message)?;
        assert!(!prefix.exists() && !snapshots.exists() && kept.is_file());
        assert!(pending(&raven, PROFILE).is_empty());
        Ok(())
    }

    #[test]
    fn a_folder_without_a_record_is_never_deleted() -> Outcome {
        let scratch = Scratch::new("foreign")?;
        let raven = scratch.0.join("raven");
        let id = uuid::Uuid::new_v4().to_string();
        let file = scratch.file(&format!("raven/prefixes/{id}/drive_c/save.dat"))?;
        assert!(discard(&raven, PROFILE, &id).is_err());
        assert!(discard(&raven, PROFILE, "..").is_err());
        assert!(!discard_if_empty(&raven, PROFILE, &id));
        assert!(file.is_file());
        Ok(())
    }

    #[test]
    fn only_an_empty_prefix_goes_without_asking() -> Outcome {
        let scratch = Scratch::new("empty")?;
        let setup = scratch.file("downloads/Setup.exe")?;
        let raven = scratch.0.join("raven");
        let empty = begin(&raven, PROFILE, &setup).map_err(message)?;
        let used = begin(&raven, PROFILE, &setup).map_err(message)?;
        scratch.file(&format!("raven/prefixes/{}/registry.dat", used.id))?;
        assert!(discard_if_empty(&raven, PROFILE, &empty.id));
        assert!(!discard_if_empty(&raven, PROFILE, &used.id));
        assert_eq!(
            pending(&raven, PROFILE).iter().map(|p| &p.id).collect::<Vec<_>>(),
            vec![&used.id]
        );
        Ok(())
    }
}
