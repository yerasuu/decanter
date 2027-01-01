//! Linux: XDG folders, `/proc`, `statvfs`, Unix links and modes, and the
//! reference capability table.

use std::ffi::OsStr;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::{env, process};

use nix::sys::statvfs::statvfs;

use crate::GameSystem;
use crate::capabilities::{Feature, Reason, Support};

/// Device and inode: the same folder reached through two paths compares equal.
pub type FolderIdentity = (u64, u64);

/// Where `libraries.toml` goes: `$XDG_CONFIG_HOME/decanter`.
#[must_use]
#[inline]
pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|dir| dir.join("decanter"))
}

/// Where everything lived before it moved into the library:
/// `$XDG_DATA_HOME/decanter`.
#[must_use]
#[inline]
pub fn legacy_data_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join("decanter"))
}

/// The old default library's place, which the first-run screen suggests.
#[must_use]
#[inline]
pub fn default_library_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|dir| dir.join("decanter").join("steamapps"))
}

/// The session's runtime folder, gone at logout with the lock in it.
#[must_use]
#[inline]
pub fn lock_dir() -> Option<PathBuf> {
    env::var_os("XDG_RUNTIME_DIR")
        .map(|runtime| shared_by_instances(runtime.into(), env::var_os("FLATPAK_ID").as_deref()))
}

/// Each Flatpak instance gets a runtime folder of its own, so a lock in it would stop nobody: only
/// `app/<id>` inside it is the same folder for all of them.
fn shared_by_instances(runtime: PathBuf, flatpak_id: Option<&OsStr>) -> PathBuf {
    match flatpak_id {
        Some(id) => runtime.join("app").join(id),
        None => runtime,
    }
}

/// `(free bytes, total bytes)` of the filesystem holding `path`.
///
/// # Errors
/// `statvfs`'s, when `path` doesn't exist or can't be reached.
#[inline]
pub fn disk_space(path: &Path) -> io::Result<(u64, u64)> {
    let stat = statvfs(path)?;
    let block = stat.fragment_size();
    Ok((
        stat.blocks_available().saturating_mul(block),
        stat.blocks().saturating_mul(block),
    ))
}

/// # Errors
/// Reading `folder`'s metadata.
#[inline]
pub fn folder_identity(folder: &Path) -> io::Result<FolderIdentity> {
    let metadata = fs::metadata(folder)?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Whether a decanter, or a game one started (it runs in a
/// `decanter.game.*` scope), is running for this same data folder — the
/// one this process would migrate. Anyone that can't be checked counts.
#[must_use]
#[inline]
pub fn others_running() -> bool {
    let own = process::id().to_string();
    let data_home = dirs::data_dir();
    let Ok(entries) = fs::read_dir("/proc") else {
        return false;
    };
    entries.flatten().any(|entry| {
        let name = entry.file_name();
        let is_pid = name.as_bytes().iter().all(u8::is_ascii_digit);
        if !is_pid || name.as_bytes() == own.as_bytes() {
            return false;
        }
        let dir = entry.path();
        let ours = fs::read_to_string(dir.join("comm")).is_ok_and(|comm| comm.trim_end() == "decanter")
            || fs::read_to_string(dir.join("cgroup")).is_ok_and(|cgroup| cgroup.contains("decanter.game."));
        ours && same_data_home(&dir, data_home.as_deref())
    })
}

/// Whether `process` resolves the same `$XDG_DATA_HOME` as this one; an
/// environment that can't be read counts as the same.
fn same_data_home(process: &Path, data_home: Option<&Path>) -> bool {
    let Ok(environ) = fs::read(process.join("environ")) else {
        return true;
    };
    let var = |name: &[u8]| {
        environ
            .split(|byte| *byte == 0)
            .find_map(|entry| entry.strip_prefix(name)?.strip_prefix(b"="))
            .map(|value| PathBuf::from(OsStr::from_bytes(value)))
    };
    let theirs = var(b"XDG_DATA_HOME")
        .filter(|dir| dir.is_absolute())
        .or_else(|| var(b"HOME").map(|home| home.join(".local").join("share")));
    theirs.is_none_or(|theirs| Some(theirs.as_path()) == data_home)
}

/// The first of `LC_ALL`, `LC_MESSAGES` and `LANG` that is set, in
/// POSIX's order of precedence, as it's written there (`pt_BR.UTF-8`).
#[must_use]
#[inline]
pub fn system_locale() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| env::var(name).ok())
        .find(|value| !value.is_empty())
}

/// Native installs first, Flatpak last since it's the least common on a Deck.
#[inline]
pub fn steam_root_candidates() -> impl Iterator<Item = PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    let xdg_data_home = env::var_os("XDG_DATA_HOME").map(PathBuf::from);
    [
        xdg_data_home.map(|dir| dir.join("Steam")),
        home.clone().map(|dir| dir.join(".local/share/Steam")),
        home.clone().map(|dir| dir.join(".steam/steam")),
        home.map(|dir| dir.join(".var/app/com.valvesoftware.Steam/.local/share/Steam")),
    ]
    .into_iter()
    .flatten()
}

/// # Errors
/// Creating the link.
#[inline]
pub fn symlink_dir(target: &Path, link: &Path) -> io::Result<()> {
    symlink(target, link)
}

/// A folder that stays the same as `target`, for a view built of other
/// folders; a symbolic link here.
///
/// # Errors
/// Creating the link.
#[inline]
pub fn link_dir(target: &Path, link: &Path) -> io::Result<()> {
    symlink(target, link)
}

/// # Errors
/// Creating the link.
#[inline]
pub fn symlink_file(target: &Path, link: &Path) -> io::Result<()> {
    symlink(target, link)
}

/// Proton runs Windows builds: the only ones decanter installs here.
#[must_use]
#[inline]
pub const fn game_system() -> GameSystem {
    GameSystem::Windows
}

/// What a downloaded program's file needs before it can run, if anything.
#[must_use]
#[inline]
pub fn executable_permissions() -> Option<Permissions> {
    Some(Permissions::from_mode(0o755))
}

/// The `rwx` bits of a file, as decanter's release manifests list them.
#[must_use]
#[inline]
pub fn file_mode(metadata: &fs::Metadata) -> Option<u32> {
    Some(metadata.permissions().mode() & 0o777)
}

/// The permissions for a manifest's `rwx` bits, where files have modes.
#[must_use]
#[inline]
pub fn mode_permissions(mode: u32) -> Option<Permissions> {
    Some(Permissions::from_mode(mode))
}

/// The reference system: everything is built for it first. What a given
/// machine lacks is taken away later, in [`crate::capabilities`]. Raven is
/// always being tested: it is an early-stage runtime that runs few programs yet.
#[must_use]
#[inline]
pub const fn support(feature: Feature) -> Support {
    match feature {
        Feature::PsDownloads | Feature::Raven if !cfg!(target_arch = "x86_64") => {
            Support::Unavailable(Reason::NotOnThisSystem)
        }
        Feature::Raven => Support::Testing,
        Feature::Play
        | Feature::Proton
        | Feature::Prefixes
        | Feature::ExternalInstaller
        | Feature::GalaxyHook
        | Feature::Tray
        | Feature::CloseToTray
        | Feature::PadClose
        | Feature::DesktopEntries
        | Feature::Scopes
        | Feature::SelfUpdate
        | Feature::SteamExport
        | Feature::PsSection
        | Feature::PsBuilds
        | Feature::PsDownloads
        | Feature::PsPlay
        | Feature::PsMenuBinding
        | Feature::PsKeyStick
        | Feature::PsFrameGen
        | Feature::PsOnline
        | Feature::PsSecretsHandoff
        | Feature::MangoHud
        | Feature::GameMode => Support::Available,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_flatpak_locks_where_its_other_instances_look() {
        let runtime = PathBuf::from("/run/user/1000");
        assert_eq!(
            shared_by_instances(runtime.clone(), Some(OsStr::new("com.yerasuu.decanter"))),
            runtime.join("app/com.yerasuu.decanter")
        );
        assert_eq!(shared_by_instances(runtime.clone(), None), runtime);
    }
}
