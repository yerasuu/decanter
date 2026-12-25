//! What decanter reads before it has a database to ask: which library is
//! active, and so where that database is.
//!
//! Everything decanter stores lives in the library root (`<root>/decanter/`,
//! beside `common/` and `compatdata/`). Outside it there is only
//! `libraries.toml` in the platform's config folder (`~/.config/decanter/`,
//! `%APPDATA%\decanter\`, `~/Library/Application Support/decanter/`), the
//! pointer to the roots, and the runtime lock that keeps a migration or a
//! library move from running under another decanter. Before the one-time
//! migration (see [`crate::migrate`]) the database still lives in the old
//! data directory, which [`Location::Legacy`]
//! keeps working until then.

#![expect(
    clippy::implicit_return,
    reason = "directly contradicts needless_return from clippy::all, also enabled"
)]

use std::cmp::Reverse;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{OnceLock, RwLock};
use std::time::SystemTime;

use crate::db::Db;
use crate::library::Library;
use crate::platform;

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct Libraries {
    #[serde(default)]
    known: Vec<PathBuf>,
    active: Option<PathBuf>,
    profile: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A library root, whether or not its disk is there right now: a root
    /// that's missing is never created, it reads as unavailable instead.
    Library(PathBuf),
    /// Not migrated yet: the database and caches are still in this folder.
    Legacy(PathBuf),
    /// No library yet: the first-run screen makes one.
    Unconfigured,
    /// `libraries.toml` is there and doesn't say which library is active, so there may well be one.
    Unknown(ConfigError),
}

/// Why `libraries.toml`, which is there, can't be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// What it holds is no list of libraries: [`rebuild`] replaces it once the user agrees.
    #[error("{} is damaged ({reason}); open decanter's window to rebuild it", path.display())]
    Damaged { path: PathBuf, reason: String },
    /// Out of reach (permissions, a failing disk), and maybe whole: never replaced.
    #[error("cannot read {}: {reason}", path.display())]
    Unreadable { path: PathBuf, reason: String },
}

impl From<ConfigError> for io::Error {
    fn from(err: ConfigError) -> Self {
        Self::other(err)
    }
}

/// `--library`, which wins over everything else.
static OVERRIDE: OnceLock<PathBuf> = OnceLock::new();
/// Resolved on first use and again after anything rewrites the pointer.
static LOCATION: RwLock<Option<Location>> = RwLock::new(None);
/// The shared lock this process holds for its whole life once taken.
static HELD: OnceLock<File> = OnceLock::new();

#[must_use]
pub fn config_path() -> Option<PathBuf> {
    platform::config_dir().map(|dir| dir.join("libraries.toml"))
}

/// Where everything lived before it moved into the library.
#[must_use]
pub fn legacy_dir() -> Option<PathBuf> {
    platform::legacy_data_dir()
}

#[must_use]
pub fn legacy_db_path() -> Option<PathBuf> {
    legacy_dir().map(|dir| dir.join("links.db"))
}

/// decanter's own folder inside a library root.
#[must_use]
pub fn library_data_dir(root: &Path) -> PathBuf {
    root.join("decanter")
}

#[must_use]
pub fn db_path(root: &Path) -> PathBuf {
    library_data_dir(root).join("decanter.db")
}

/// Points this process at `root` regardless of `libraries.toml`, for
/// `--library`.
pub fn set_override(root: PathBuf) {
    let _ = OVERRIDE.set(root);
    forget();
}

#[must_use]
pub fn location() -> Location {
    let cached = LOCATION
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    if let Some(location) = cached {
        return location;
    }
    let location = resolve();
    tracing::debug!(?location, "resolved the active library");
    *LOCATION.write().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(location.clone());
    location
}

/// Reads `libraries.toml` again on the next question, after a [`Location::Unknown`] whose cause may
/// be gone.
pub fn recheck() {
    forget();
}

fn forget() {
    *LOCATION.write().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

fn resolve() -> Location {
    if let Some(root) = OVERRIDE.get() {
        return Location::Library(root.clone());
    }
    if let Some(root) = std::env::var_os("DECANTER_LIBRARY").filter(|value| !value.is_empty()) {
        let root = PathBuf::from(root);
        if root.is_absolute() {
            return Location::Library(root);
        }
        tracing::warn!(root = %root.display(), "ignoring DECANTER_LIBRARY, it isn't an absolute path");
    }
    match read_config() {
        Ok(Some(libraries)) => return libraries.active.map_or(Location::Unconfigured, Location::Library),
        Ok(None) => {}
        Err(err) => {
            // Not the old database either: after the migration it's a stale
            // copy, and what got written to it would be lost.
            tracing::error!(%err, "cannot use libraries.toml");
            return Location::Unknown(err);
        }
    }
    match (legacy_dir(), legacy_db_path()) {
        (Some(dir), Some(db)) if db.is_file() => Location::Legacy(dir),
        _ => Location::Unconfigured,
    }
}

/// The active library's root while its disk is there. Before the migration
/// that's the old default library.
#[must_use]
pub fn active_root() -> Option<PathBuf> {
    match location() {
        Location::Library(root) => root.is_dir().then_some(root),
        Location::Legacy(dir) => Some(dir.join("steamapps")),
        Location::Unconfigured | Location::Unknown(_) => None,
    }
}

/// The active library's root when it's configured but its disk isn't there.
#[must_use]
pub fn unavailable_root() -> Option<PathBuf> {
    match location() {
        Location::Library(root) => (!root.is_dir()).then_some(root),
        Location::Legacy(_) | Location::Unconfigured | Location::Unknown(_) => None,
    }
}

/// Where decanter's own files for the active library go: the database,
/// the art cache, `umu-run`.
#[must_use]
pub fn data_dir() -> Option<PathBuf> {
    match location() {
        Location::Library(root) => root.is_dir().then(|| library_data_dir(&root)),
        Location::Legacy(dir) => Some(dir),
        Location::Unconfigured | Location::Unknown(_) => None,
    }
}

/// The active database, with its folder made if the root is there.
#[must_use]
pub fn active_db_path() -> Option<PathBuf> {
    match location() {
        Location::Library(root) if root.is_dir() => {
            let dir = library_data_dir(&root);
            if let Err(err) = fs::create_dir_all(&dir) {
                tracing::warn!(dir = %dir.display(), %err, "cannot create the library's data folder");
            }
            Some(db_path(&root))
        }
        Location::Legacy(dir) => Some(dir.join("links.db")),
        Location::Library(_) | Location::Unconfigured | Location::Unknown(_) => None,
    }
}

/// Every library root `libraries.toml` lists.
#[must_use]
pub fn known_roots() -> Vec<PathBuf> {
    read_config()
        .ok()
        .flatten()
        .map(|libraries| libraries.known)
        .unwrap_or_default()
}

/// Makes `root` the active library, adding it to the known ones.
///
/// # Errors
/// Fails when `libraries.toml` can't be read or written.
pub fn activate(root: &Path) -> io::Result<()> {
    let mut libraries = read_config()?.unwrap_or_default();
    if !libraries.known.iter().any(|known| known == root) {
        libraries.known.push(root.to_path_buf());
    }
    libraries.active = Some(root.to_path_buf());
    write_config(&libraries)?;
    tracing::info!(root = %root.display(), "activated library");
    Ok(())
}

/// `picked`, or the `steamapps` folder under it, when it is a library whose own database reads:
/// the only thing an active library can be found by, since everything else in it may be missing.
#[must_use]
pub fn library_in(picked: &Path) -> Option<PathBuf> {
    find_in(picked, holds_database)
}

/// Like [`library_in`], but also takes the folder of a profile whose database is in another
/// library, which has decanter's manifests or PS games and no database.
#[must_use]
pub fn library_folder_in(picked: &Path) -> Option<PathBuf> {
    find_in(picked, |root| {
        holds_database(root) || holds_manifest(root) || root.join("psport").join("games").is_dir()
    })
}

/// A path that isn't absolute UTF-8 can't be stored in `libraries.toml` or a database.
fn find_in(picked: &Path, is_library: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    if !picked.is_absolute() || picked.to_str().is_none() {
        return None;
    }
    [picked.to_path_buf(), Library::root_under(picked)]
        .into_iter()
        .find(|root| is_library(root))
}

fn holds_database(root: &Path) -> bool {
    let path = db_path(root);
    // Checked first, since opening a pipe under that name would wait for whoever writes to it.
    path.is_file() && Db::open_read_only(&path).is_ok_and(|db| db.list_profiles().is_ok())
}

/// Steam's own library folders keep their `appmanifest_*.acf` loose at the root, decanter's in a
/// folder per account.
fn holds_manifest(root: &Path) -> bool {
    let Ok(accounts) = fs::read_dir(root.join("manifests")) else {
        return false;
    };
    accounts
        .flatten()
        .filter_map(|account| fs::read_dir(account.path()).ok())
        .flat_map(Iterator::flatten)
        .any(|manifest| {
            let name = manifest.file_name();
            let name = name.to_string_lossy();
            name.starts_with("appmanifest_") && name.ends_with(".acf")
        })
}

/// Follows the active library, moved outside decanter from `from` to `to` (as [`library_in`] gave
/// it), and makes it the active one there. When `to` was already a known library, `from` stays
/// listed: it may be another library whose disk is away.
///
/// # Errors
/// Fails when `libraries.toml` doesn't have `from` as the active library, as when `--library` or
/// `DECANTER_LIBRARY` named it, or can't be read or written.
pub fn relocate(from: &Path, to: &Path) -> io::Result<()> {
    let mut libraries = read_config()?
        .filter(|libraries| libraries.active.as_deref() == Some(from))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{} isn't its active library", from.display()),
            )
        })?;
    if !libraries.known.iter().any(|known| known == to) {
        libraries.known.retain(|known| known != from);
        libraries.known.push(to.to_path_buf());
    }
    libraries.active = Some(to.to_path_buf());
    write_config(&libraries)?;
    tracing::info!(from = %from.display(), to = %to.display(), "active library found in another place");
    Ok(())
}

/// Records the profile last in use, once there's a `libraries.toml` to hold it.
pub fn remember_profile(profile_id: &str) {
    let result = read_config()
        .map_err(io::Error::from)
        .and_then(|libraries| match libraries {
            Some(mut libraries) if libraries.profile.as_deref() != Some(profile_id) => {
                libraries.profile = Some(profile_id.to_owned());
                write_config(&libraries)
            }
            Some(_) | None => Ok(()),
        });
    if let Err(err) = result {
        tracing::warn!(profile_id, %err, "cannot record the active profile in libraries.toml");
    }
}

/// Writes the pointer the migration ends with.
pub(crate) fn commit(known: Vec<PathBuf>, active: Option<PathBuf>, profile: Option<String>) -> io::Result<()> {
    write_config(&Libraries { known, active, profile })
}

fn read_config() -> Result<Option<Libraries>, ConfigError> {
    let Some(path) = config_path() else {
        return Ok(None);
    };
    match read_bytes(&path)? {
        Some(content) => parse_config(&path, &content).map(Some),
        None => Ok(None),
    }
}

fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, ConfigError> {
    match fs::read(path) {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(ConfigError::Unreadable {
            path: path.to_path_buf(),
            reason: err.to_string(),
        }),
    }
}

fn parse_config(path: &Path, content: &[u8]) -> Result<Libraries, ConfigError> {
    let damaged = |reason: String| ConfigError::Damaged {
        path: path.to_path_buf(),
        reason,
    };
    let text = std::str::from_utf8(content).map_err(|err| damaged(err.to_string()))?;
    let text = crate::bom::strip_str(text, path);
    // Valid TOML with nothing in it, which decanter never writes: what a disk that filled up or lost
    // power leaves of the file.
    if text.trim().is_empty() {
        return Err(damaged("it is empty".to_owned()));
    }
    toml::from_str(text).map_err(|err| damaged(err.message().to_owned()))
}

/// How many of the paths in a damaged file are looked at: a list of libraries has a few, and each
/// one is a visit to its disk.
const MAX_SALVAGED: usize = 64;

/// The libraries on this machine that [`rebuild`] can list, the last one used first: the paths
/// still legible in `libraries.toml` and in the copy an unfinished write left beside it, the ones
/// the migration noted down, the default library, and the ones on removable disks. Only those whose
/// database reads. Blocking: it asks every one of those disks.
#[must_use]
pub fn find_libraries() -> Vec<PathBuf> {
    usable(noted_places().chain(crate::mounts::removable_mounts()))
}

fn noted_places() -> impl Iterator<Item = PathBuf> {
    let texts = config_path().into_iter().flat_map(|path| {
        let partial = path.with_extension("toml.part");
        [path, partial]
    });
    let salvaged = texts
        .filter_map(|path| fs::read(path).ok())
        .flat_map(|content| quoted_paths(&String::from_utf8_lossy(&content)));
    let migrated = legacy_dir()
        .and_then(|dir| fs::read_to_string(dir.join(crate::migrate::NOTE)).ok())
        .into_iter()
        .flat_map(|note| {
            note.lines()
                .filter_map(|line| Path::new(line).parent().map(Path::to_path_buf))
                .collect::<Vec<_>>()
        });
    salvaged.chain(migrated).chain(Library::default_path())
}

fn usable(places: impl Iterator<Item = PathBuf>) -> Vec<PathBuf> {
    let mut seen = HashSet::new();
    let mut found: Vec<(SystemTime, PathBuf)> = places
        .filter_map(|place| library_in(&place))
        // One folder reached by two paths is one library.
        .filter(|root| platform::folder_identity(root).is_ok_and(|identity| seen.insert(identity)))
        .map(|root| {
            let used = fs::metadata(db_path(&root))
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            (used, root)
        })
        .collect();
    found.sort_by_key(|(used, _)| Reverse(*used));
    found.into_iter().map(|(_, root)| root).collect()
}

/// Every absolute path between quotes in `text`, which doesn't parse.
fn quoted_paths(text: &str) -> Vec<PathBuf> {
    text.split(['"', '\'', '\n'])
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .take(MAX_SALVAGED)
        .collect()
}

/// Writes `libraries.toml` again listing `roots`, the first one active, in place of a damaged one,
/// and returns the copy of the damaged file left beside it. Only after the user agreed. With no
/// `roots` the first-run screen makes a library. `None`, with the file left alone, when it is not
/// damaged any more.
///
/// # Errors
/// Fails when the file can't be read, copied or written; the damaged one stays in its place then.
pub fn rebuild(roots: &[PathBuf]) -> io::Result<Option<PathBuf>> {
    let path = config_path().ok_or_else(no_config_dir)?;
    let content = read_bytes(&path)?;
    let Some(content) = content.filter(|content| parse_config(&path, content).is_err()) else {
        forget();
        return Ok(None);
    };
    let copy = keep_copy(&path, &content)?;
    write_config(&Libraries {
        known: roots.to_vec(),
        active: roots.first().cloned(),
        profile: None,
    })?;
    tracing::warn!(copy = %copy.display(), ?roots, "rebuilt the damaged libraries.toml");
    Ok(Some(copy))
}

/// Under a name of its own, so that a second damage doesn't replace the copy of the first.
fn keep_copy(path: &Path, content: &[u8]) -> io::Result<PathBuf> {
    let mut number = 1_u32;
    let (copy, mut file) = loop {
        let copy = path.with_extension(format!("toml.damaged-{number}"));
        match OpenOptions::new().write(true).create_new(true).open(&copy) {
            Ok(file) => break (copy, file),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => number = number.saturating_add(1),
            Err(err) => return Err(err),
        }
    };
    file.write_all(content)?;
    file.sync_all()?;
    Ok(copy)
}

fn no_config_dir() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "no config directory")
}

/// Written aside, synced and renamed into place: this file is what says a
/// migration finished, so it's either there whole or not at all.
fn write_config(libraries: &Libraries) -> io::Result<()> {
    let path = config_path().ok_or_else(no_config_dir)?;
    let dir = path.parent().unwrap_or_else(|| Path::new("/"));
    fs::create_dir_all(dir)?;
    let text = toml::to_string(libraries).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let partial = path.with_extension("toml.part");
    let mut file = File::create(&partial)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    fs::rename(&partial, &path)?;
    File::open(dir)?.sync_all()?;
    forget();
    Ok(())
}

fn open_lock() -> Option<File> {
    let path = platform::lock_dir()?.join("decanter.lock");
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .inspect_err(|err| tracing::warn!(path = %path.display(), %err, "cannot open the runtime lock"))
        .ok()
}

/// Takes the shared lock every running decanter holds, waiting out a
/// migration or library move in progress.
pub fn hold_shared() {
    let Some(file) = open_lock() else {
        return;
    };
    if let Err(err) = file.lock_shared() {
        tracing::warn!(%err, "cannot take the shared runtime lock");
        return;
    }
    let _ = HELD.set(file);
}

/// Runs `work` while no other decanter holds the runtime lock, or returns
/// `None` without running it when one does.
pub fn exclusive<T>(work: impl FnOnce() -> T) -> Option<T> {
    let Some(held) = HELD.get() else {
        let file = open_lock();
        if let Some(file) = &file
            && !try_exclusive(file)
        {
            return None;
        }
        return Some(work());
    };
    let locked = try_exclusive(held);
    let result = locked.then(work);
    // Converting a flock drops the old lock first, even when the new one
    // is refused, so the shared one is taken back either way.
    if let Err(err) = held.lock_shared() {
        tracing::warn!(%err, "cannot take the shared runtime lock back");
    }
    result
}

fn try_exclusive(file: &File) -> bool {
    match file.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(err)) => {
            tracing::warn!(%err, "cannot take the exclusive runtime lock");
            false
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::own_config;

    type Outcome = std::result::Result<(), Box<dyn std::error::Error>>;

    fn make_library(root: &Path) -> Outcome {
        fs::create_dir_all(library_data_dir(root))?;
        Db::open(db_path(root))?.upsert_profile("profile", "Profile", 0)?;
        Ok(())
    }

    #[test]
    fn a_moved_library_is_followed_to_its_new_place() -> Outcome {
        let Some(base) = own_config::enter("bootstrap::tests::a_moved_library_is_followed_to_its_new_place")? else {
            return Ok(());
        };
        let (old, disk, other) = (
            base.join("old/steamapps"),
            base.join("disk"),
            base.join("other/steamapps"),
        );
        make_library(&old)?;
        make_library(&other)?;
        activate(&other)?;
        activate(&old)?;
        remember_profile("profile");
        fs::create_dir_all(&disk)?;
        fs::rename(&old, disk.join("steamapps"))?;
        forget();
        assert_eq!(unavailable_root(), Some(old.clone()));

        // The folder above it, as a file picker is often left on.
        let found = library_in(&disk).ok_or("not found")?;
        assert_eq!(found, disk.join("steamapps"));
        relocate(&old, &found)?;

        assert_eq!(location(), Location::Library(found.clone()));
        assert_eq!(known_roots(), [other, found.clone()]);
        let kept = read_config()?.and_then(|libraries| libraries.profile);
        assert_eq!(kept.as_deref(), Some("profile"));
        assert!(!old.exists());

        // Not the active library any more, so nothing is rewritten for it.
        assert!(relocate(&old, &disk).is_err());
        assert_eq!(location(), Location::Library(found));
        Ok(())
    }

    #[test]
    fn a_known_library_picked_as_the_moved_one_keeps_both_listed() -> Outcome {
        let name = "bootstrap::tests::a_known_library_picked_as_the_moved_one_keeps_both_listed";
        let Some(base) = own_config::enter(name)? else {
            return Ok(());
        };
        let (away, other) = (base.join("away"), base.join("other"));
        make_library(&other)?;
        activate(&other)?;
        activate(&away)?;
        relocate(&away, &other)?;
        assert_eq!(location(), Location::Library(other.clone()));
        assert_eq!(known_roots(), [other, away]);
        Ok(())
    }

    fn write_damaged(content: &[u8]) -> std::result::Result<PathBuf, Box<dyn std::error::Error>> {
        let path = config_path().ok_or("no config directory")?;
        fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        fs::write(&path, content)?;
        forget();
        Ok(path)
    }

    #[test]
    fn a_damaged_list_is_never_taken_for_a_first_run() -> Outcome {
        let name = "bootstrap::tests::a_damaged_list_is_never_taken_for_a_first_run";
        let Some(base) = own_config::enter(name)? else {
            return Ok(());
        };
        let root = base.join("library");
        make_library(&root)?;
        for content in [
            &b"known = [\"/half"[..],
            b"",
            b" \n",
            &[0; 64],
            b"\xff\xfe\x00",
            b"known = 3\n",
            b"active = [\"/a\"]\n",
        ] {
            let path = write_damaged(content)?;
            assert!(matches!(location(), Location::Unknown(ConfigError::Damaged { .. })));
            assert_eq!(
                (active_root(), unavailable_root(), active_db_path()),
                (None, None, None)
            );
            assert!(matches!(
                Db::open_active(),
                Err(crate::Error::Config(ConfigError::Damaged { .. }))
            ));
            // Nothing writes over it without the user's answer.
            assert!(activate(&root).is_err());
            assert!(relocate(&base, &root).is_err());
            remember_profile("profile");
            assert_eq!(fs::read(&path)?, content);
        }

        // Written by hand or by decanter, and with no library yet: a first run after all.
        write_damaged(b"known = []\n")?;
        assert_eq!(location(), Location::Unconfigured);
        Ok(())
    }

    #[test]
    fn a_list_out_of_reach_is_not_damaged() -> Outcome {
        let Some(base) = own_config::enter("bootstrap::tests::a_list_out_of_reach_is_not_damaged")? else {
            return Ok(());
        };
        let path = config_path().ok_or("no config directory")?;
        // A folder fails to read as a file whoever runs the test, root included.
        fs::create_dir_all(&path)?;
        assert!(matches!(location(), Location::Unknown(ConfigError::Unreadable { .. })));
        assert!(rebuild(&[base.join("library")]).is_err());
        assert!(path.is_dir());
        assert_eq!(fs::read_dir(path.parent().ok_or("no parent")?)?.count(), 1);

        fs::remove_dir(&path)?;
        recheck();
        assert_eq!(location(), Location::Unconfigured);
        Ok(())
    }

    #[test]
    fn a_damaged_list_is_rebuilt_from_the_libraries_on_disk() -> Outcome {
        let name = "bootstrap::tests::a_damaged_list_is_rebuilt_from_the_libraries_on_disk";
        let Some(base) = own_config::enter(name)? else {
            return Ok(());
        };
        let default = Library::default_path().ok_or("no default library")?;
        let (listed, noted, partial) = (base.join("listed"), base.join("noted"), base.join("partial"));
        for (age, root) in [&noted, &default, &partial, &listed].into_iter().enumerate() {
            make_library(root)?;
            let used = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000 + age as u64);
            File::options().write(true).open(db_path(root))?.set_modified(used)?;
        }
        let legacy = legacy_dir().ok_or("no legacy folder")?;
        fs::create_dir_all(&legacy)?;
        fs::write(
            legacy.join(crate::migrate::NOTE),
            format!(
                "decanter now keeps its data in:\n{}\n",
                library_data_dir(&noted).display()
            ),
        )?;
        std::os::unix::fs::symlink(&listed, base.join("alias"))?;
        let damaged = format!(
            "known = [\"{}\", \"{}\", \"/nowhere\", \"relative\", \"{}\"]\nactive = \"/trunc",
            listed.display(),
            base.join("alias").display(),
            base.display(),
        );
        let path = write_damaged(damaged.as_bytes())?;
        fs::write(
            path.with_extension("toml.part"),
            format!("known = ['{}'", partial.display()),
        )?;

        // Not `find_libraries`, which would open the ones on this machine's removable disks.
        let found = usable(noted_places());
        assert_eq!(found, [listed.clone(), partial, default, noted]);
        assert_eq!(fs::read_to_string(&path)?, damaged);

        let copy = rebuild(&found)?.ok_or("nothing rebuilt")?;
        assert_eq!(fs::read_to_string(&copy)?, damaged);
        assert_eq!(location(), Location::Library(listed));
        assert_eq!(known_roots(), found);

        // A list that reads is left alone, and a second copy never replaces the first.
        assert_eq!(rebuild(&[])?, None);
        assert_eq!(known_roots(), found);
        write_damaged(b"again =")?;
        let second = rebuild(&[])?.ok_or("nothing rebuilt")?;
        assert_ne!(second, copy);
        assert_eq!(fs::read_to_string(&copy)?, damaged);
        assert_eq!(location(), Location::Unconfigured);
        Ok(())
    }

    #[test]
    fn a_damaged_list_full_of_paths_asks_only_a_few_disks() {
        let hostile = "\"/a\" ".repeat(10_000);
        assert_eq!(quoted_paths(&hostile).len(), MAX_SALVAGED);
    }

    #[test]
    fn only_a_decanter_library_passes_as_one() -> Outcome {
        let base = std::env::temp_dir().join(format!("decanter-library-in-{}", std::process::id()));
        let folder = |name: &str| base.join(name);
        fs::create_dir_all(folder("empty"))?;
        // Steam's layout: manifests loose at the root.
        fs::create_dir_all(folder("steam/common"))?;
        fs::write(folder("steam/appmanifest_10.acf"), "")?;
        for (name, content) in [("garbage", &b"not a database"[..]), ("blank", b"")] {
            fs::create_dir_all(library_data_dir(&folder(name)))?;
            fs::write(db_path(&folder(name)), content)?;
        }
        fs::create_dir_all(db_path(&folder("folder-as-db")))?;
        fs::create_dir_all(folder("bare-manifests/manifests/1"))?;
        fs::create_dir_all(library_data_dir(&folder("dangling")))?;
        std::os::unix::fs::symlink(folder("nowhere"), db_path(&folder("dangling")))?;
        let refused: Vec<bool> = [
            "missing",
            "empty",
            "steam",
            "garbage",
            "blank",
            "folder-as-db",
            "bare-manifests",
            "dangling",
        ]
        .into_iter()
        .map(|name| library_in(&folder(name)).is_none() && library_folder_in(&folder(name)).is_none())
        .collect();

        make_library(&folder("library"))?;
        fs::create_dir_all(folder("games/manifests/1"))?;
        fs::write(folder("games/manifests/1/appmanifest_GOG_2.acf"), "")?;
        fs::create_dir_all(folder("dumps/steamapps/psport/games"))?;
        let taken = [
            library_in(&folder("library")),
            library_folder_in(&folder("library")),
            library_in(&folder("games")),
            library_folder_in(&folder("games")),
            library_folder_in(&folder("dumps")),
            library_in(Path::new("library")),
        ];
        let expected = [
            Some(folder("library")),
            Some(folder("library")),
            None,
            Some(folder("games")),
            Some(folder("dumps/steamapps")),
            None,
        ];
        fs::remove_dir_all(&base)?;
        assert_eq!(refused, [true; 8]);
        assert_eq!(taken, expected);
        Ok(())
    }
}
