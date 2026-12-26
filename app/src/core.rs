//! decanter's storage, opened once at startup so every screen can assume
//! it's there.
//!
//! Two halves, and neither has a long-lived handle to share.
//! [`decanter_core::Db`] is a SQLite connection and isn't `Send`, and
//! [`decanter_core::Library`] is just a path — so screens make their own
//! for the query they're making, the way `library::data` always has. Whether
//! the database opened at all is resolved once, in `state::Session`.

use std::path::{Path, PathBuf};

use decanter_core::bootstrap::{ConfigError, Location};
use decanter_core::{Db, InstalledGame, Library, Profile, SteamMark, Storefront};
use gpui::{App, Global};

use crate::i18n::Text;

/// The text of a database a newer decanter wrote, which the main window has a screen for.
pub const NEWER_DATABASE: &str = "messages.errors.db_newer";

/// Why the database or a library can't be reached: logged as it is, worded for the UI by
/// [`StoreError::localized`], which is also what it becomes as one of the [`Text`] errors the
/// views show.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("no library configured")]
    NoLibrary,
    #[error("library at {} is not mounted", .0.display())]
    Unavailable(PathBuf),
    #[error(transparent)]
    Config(ConfigError),
    #[error("database open failed: {0}")]
    Open(decanter_core::Error),
    #[error("database query failed: {0}")]
    Query(decanter_core::Error),
    #[error("{0} has no manifest")]
    NotInstalled(String),
    #[error("manifest write failed: {0}")]
    Manifest(std::io::Error),
}

impl StoreError {
    pub fn localized(&self) -> Text {
        match self {
            Self::NoLibrary => Text::new("messages.errors.no_library"),
            Self::Unavailable(root) => Text::new("messages.errors.library_unavailable").arg("path", root.display()),
            Self::Config(err) => config_problem(err),
            Self::Open(err) => open_problem(err),
            Self::Query(err) => Text::verbatim(err),
            Self::NotInstalled(_) => Text::new("messages.errors.not_installed"),
            Self::Manifest(err) => Text::new("messages.errors.save_manifest").arg("error", err),
        }
    }
}

impl From<StoreError> for Text {
    fn from(err: StoreError) -> Self {
        err.localized()
    }
}

pub fn db() -> Result<Db, StoreError> {
    match Db::open_active() {
        Ok(db) => {
            // Called on nearly every read across the app, so success is
            // trace-level noise — only a failed open is worth a line.
            tracing::trace!("opened db");
            Ok(db)
        }
        Err(
            decanter_core::Error::LibraryUnavailable(_)
            | decanter_core::Error::NoLibrary
            | decanter_core::Error::Config(_),
        ) => Err(no_library()),
        Err(err @ (decanter_core::Error::Sqlite(_) | decanter_core::Error::Newer { .. })) => {
            // Every caller below either propagates this as a hard error or
            // swallows it into a default/empty state; this is the one place
            // that always sees it, so it's the one place that logs it.
            tracing::warn!(%err, "failed to open db");
            Err(StoreError::Open(err))
        }
    }
}

fn no_library() -> StoreError {
    if let Location::Unknown(err) = decanter_core::bootstrap::location() {
        return StoreError::Config(err);
    }
    decanter_core::bootstrap::unavailable_root().map_or(StoreError::NoLibrary, StoreError::Unavailable)
}

/// Why a database didn't open.
fn open_problem(err: &decanter_core::Error) -> Text {
    match err {
        decanter_core::Error::Newer { path, .. } => Text::new(NEWER_DATABASE).arg("path", path.display()),
        _ => Text::new("messages.errors.db_open").arg("error", err),
    }
}

/// What is wrong with `libraries.toml`, which only the window's own screen can put right.
pub fn config_problem(err: &ConfigError) -> Text {
    let (key, path, reason) = match err {
        ConfigError::Damaged { path, reason } => ("chrome.libraries_file.damaged", path, reason),
        ConfigError::Unreadable { path, reason } => ("chrome.libraries_file.unreadable", path, reason),
    };
    Text::new(key).arg("path", path.display()).arg("error", reason)
}

/// Creates a fresh profile and makes it the active one — the only way a
/// profile comes to exist: onboarding's first-run screen and the navbar
/// switcher's "+ Crear perfil" both call this rather than each rolling
/// their own id/timestamp/activation logic.
///
/// `library_path`: `Some` only when the user picked a folder in the
/// creation form instead of leaving it on the pre-filled default — `None`
/// leaves the profile's `library_path` column unset, same as every profile
/// created before this existed.
pub fn create_profile(name: &str, library_path: Option<&str>) -> Result<Profile, Text> {
    // The first profile makes the first library, where its database goes.
    let library_path = if decanter_core::bootstrap::location() == decanter_core::bootstrap::Location::Unconfigured {
        let root = crate::achv_try!(
            library_path
                .map(std::path::PathBuf::from)
                .or_else(Library::default_path)
                .ok_or_else(no_library)
        );
        crate::achv_try!(std::fs::create_dir_all(&root).map_err(|err| {
            Text::new("messages.errors.create_dir")
                .arg("path", root.display())
                .arg("error", err)
        }));
        crate::achv_try!(
            decanter_core::bootstrap::activate(&root)
                .map_err(|err| Text::new("messages.errors.save_libraries").arg("error", err))
        );
        None
    } else {
        library_path.filter(|path| !is_database_root(Path::new(path)))
    };
    let db = db()?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let profile = crate::achv_try!(
        db.upsert_profile(&id, name, now)
            .inspect_err(|err| tracing::error!(profile_name = name, %err, "failed to create profile"))
            .map_err(Text::verbatim)
    );
    if let Some(path) = library_path {
        crate::achv_try!(
            db.set_profile_library_path(&profile.id, Some(path))
                .inspect_err(|err| tracing::error!(profile_id = %profile.id, path, %err, "failed to set new profile's library path"))
                .map_err(Text::verbatim)
        );
    }
    crate::achv_try!(
        db.set_active_profile(&profile.id)
            .inspect_err(|err| tracing::error!(profile_id = %profile.id, %err, "failed to activate new profile"))
            .map_err(Text::verbatim)
    );
    decanter_core::bootstrap::remember_profile(&profile.id);
    tracing::info!(profile_id = %profile.id, profile_name = %profile.name, "profile created");
    Ok(profile)
}

/// Every known library with its profiles, the active one first. The other
/// libraries' databases are only read; one whose disk isn't there has
/// `None`, since nothing can say which profiles it holds until it's back.
pub fn profiles_by_library() -> Vec<(std::path::PathBuf, Option<Vec<Profile>>)> {
    let active = decanter_core::bootstrap::active_root();
    let own = db()
        .and_then(|db| db.list_profiles().map_err(crate::core::StoreError::Query))
        .inspect_err(|err| tracing::warn!(%err, "failed to list profiles"))
        .unwrap_or_default();
    let others = decanter_core::bootstrap::known_roots()
        .into_iter()
        .filter(|root| active.as_ref() != Some(root))
        .map(|root| {
            let path = decanter_core::bootstrap::db_path(&root);
            let profiles = root.is_dir().then(|| {
                if !path.is_file() {
                    return Vec::new();
                }
                Db::open_read_only(&path)
                    .and_then(|db| db.list_profiles())
                    .inspect_err(
                        |err| tracing::warn!(path = %path.display(), %err, "cannot read another library's profiles"),
                    )
                    .unwrap_or_default()
            });
            (root, profiles)
        });
    active
        .clone()
        .map(|root| (root, Some(own)))
        .into_iter()
        .chain(others)
        .collect()
}

/// Makes `profile_id`, which lives in the library at `root`, the active
/// profile, and that library the active one.
pub fn switch_library(root: &std::path::Path, profile_id: &str) -> Result<(), Text> {
    crate::achv_try!(
        Db::open(decanter_core::bootstrap::db_path(root))
            .and_then(|db| db.set_active_profile(profile_id))
            .map_err(|err| open_problem(&err))
    );
    crate::achv_try!(
        decanter_core::bootstrap::activate(root)
            .map_err(|err| Text::new("messages.errors.save_libraries").arg("error", err))
    );
    decanter_core::bootstrap::remember_profile(profile_id);
    Ok(())
}

/// The library the database lives in — what a profile that never chose a
/// location of its own uses, and the fallback for an account that (for
/// whatever reason) resolves to no profile at all.
pub fn library() -> Result<Library, StoreError> {
    match decanter_core::bootstrap::active_root() {
        Some(root) => Ok(Library::new(root)),
        None => {
            tracing::warn!("the active library isn't available");
            Err(no_library())
        }
    }
}

/// Whether `path` is the library the open database lives in, which a profile reaches with its
/// library path unset.
fn is_database_root(path: &Path) -> bool {
    decanter_core::bootstrap::active_root().is_some_and(|root| root == path)
}

/// Unsets every profile's library path that names the library its database lives in. Unset reads
/// the same, and keeps following that library when it moves; spelled out, the path goes stale
/// once the folder moves outside decanter, and the profile then finds none of its games there.
pub fn forget_redundant_library_paths() {
    if decanter_core::bootstrap::active_root().is_none() {
        return;
    }
    // `db()` already warned about why, if it failed.
    let Ok(db) = db() else {
        return;
    };
    let profiles = match db.list_profiles() {
        Ok(profiles) => profiles,
        Err(err) => {
            tracing::warn!(%err, "cannot list profiles to check their library paths");
            return;
        }
    };
    for profile in profiles.iter().filter(|profile| {
        profile
            .library_path
            .as_deref()
            .is_some_and(|path| is_database_root(Path::new(path)))
    }) {
        match db.set_profile_library_path(&profile.id, None) {
            Ok(()) => tracing::info!(
                profile_id = %profile.id,
                path = profile.library_path.as_deref(),
                "profile's library path is its database's own library, now unset to follow it"
            ),
            Err(err) => {
                tracing::warn!(profile_id = %profile.id, %err, "cannot unset the profile's redundant library path");
            }
        }
    }
}

/// Gives every profile with a library of its own the main library as one more folder when that is
/// where its Epic games are: installs landed there until an Epic account resolved to its profile,
/// and read from the profile's own folders alone they would show as not installed.
pub fn list_epic_games_in_main_library() {
    let Some(root) = decanter_core::bootstrap::active_root() else {
        return;
    };
    // `db()` already warned about why, if it failed.
    let Ok(db) = db() else {
        return;
    };
    if let Err(err) = add_root_of_epic_games(&db, &root) {
        tracing::warn!(root = %root.display(), %err, "cannot check the main library for epic games of other profiles");
    }
}

fn add_root_of_epic_games(db: &Db, root: &Path) -> decanter_core::Result<()> {
    let main = Library::new(root);
    let path = root.to_string_lossy();
    for profile in db.list_profiles()? {
        let is_listed = profile.library_path.as_deref().is_none_or(|own| Path::new(own) == root)
            || db
                .profile_extra_libraries(&profile.id)?
                .iter()
                .any(|extra| *extra == path)
            || db
                .steam_marked(&profile.id, SteamMark::RemovedFolder)?
                .contains(path.as_ref());
        if is_listed {
            continue;
        }
        let has_games = db.accounts_in_profile(&profile.id)?.iter().any(|account| {
            account.storefront == Storefront::EpicGames
                && main
                    .scan(&account.id)
                    .values()
                    .any(|game| game.storefront == Storefront::EpicGames)
        });
        if has_games {
            db.add_profile_library(&profile.id, &path, jiff::Timestamp::now().as_second())?;
        }
    }
    Ok(())
}

/// The `Library` `profile_id` actually uses — its own chosen location if
/// it's ever set one, otherwise [`library`]'s shared default — together
/// with every other library folder it keeps games in.
pub fn library_for_profile(profile_id: &str) -> Result<Library, StoreError> {
    let db = db()?;
    let chosen = crate::achv_try!(
        db.profile_library_path(profile_id)
            .inspect_err(|err| tracing::warn!(profile_id, %err, "failed to read profile library path, using default"))
            .map_err(StoreError::Query)
    );
    let primary = match chosen {
        Some(path) => Library::new(path),
        None => crate::achv_try!(library()),
    };
    // Only folders that are there: a disk that's unplugged reads as one
    // with nothing on it rather than failing the whole library.
    let extra = db
        .profile_extra_libraries(profile_id)
        .inspect_err(|err| tracing::warn!(profile_id, %err, "failed to read extra library folders, using main only"))
        .unwrap_or_default()
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_dir());
    Ok(primary.with_extra_roots(extra))
}

/// Every library folder of the active profile, or none when there is no profile or its database
/// can't be read.
pub fn active_profile_roots() -> Vec<PathBuf> {
    let profile = db().and_then(|db| db.active_profile().map_err(StoreError::Query));
    match profile {
        Ok(Some(profile)) => library_for_profile(&profile.id).map_or_else(
            |err| {
                tracing::warn!(profile_id = %profile.id, %err, "cannot read the profile's library folders");
                Vec::new()
            },
            |library| library.roots(),
        ),
        Ok(None) => Vec::new(),
        Err(err) => {
            tracing::debug!(%err, "no active profile to list the library folders of");
            Vec::new()
        }
    }
}

/// The library folder `profile_id` chose for itself when it is not there (moved by hand, or its disk
/// unplugged), so callers can say so instead of reading it as a library with no games, or making it.
pub fn missing_library(profile_id: &str) -> Option<std::path::PathBuf> {
    let chosen = db().ok()?.profile_library_path(profile_id).ok().flatten()?;
    let path = std::path::PathBuf::from(chosen);
    (!path.is_dir()).then_some(path)
}

/// Follows `missing`, one of `profile_id`'s library folders, to `picked`, where the user says it is
/// after moving it outside decanter, and returns the folder it is now. Nothing on disk is touched.
pub fn find_library_folder(profile_id: &str, missing: &Path, picked: &Path) -> Result<PathBuf, Text> {
    let root =
        crate::achv_try!(decanter_core::bootstrap::library_folder_in(picked).ok_or_else(|| not_a_library(picked)));
    let library = library_for_profile(profile_id)?;
    if let Some(clash) = library
        .roots()
        .into_iter()
        .filter(|existing| existing != missing && *existing != root)
        .find(|existing| existing.starts_with(&root) || root.starts_with(existing))
    {
        return Err(Text::new("storage.errors.nested")
            .arg("path", root.display())
            .arg("folder", clash.display()));
    }
    crate::achv_try!(
        db()?
            .follow_moved_folder(missing, &root)
            .inspect_err(|err| tracing::error!(profile_id, missing = %missing.display(), %err, "cannot follow the moved library folder"))
            .map_err(|err| Text::new("storage.errors.add").arg("error", err))
    );
    forget_redundant_library_paths();
    Ok(root)
}

/// Follows the active library, whose folder `missing` is gone, to `picked`, where the user says it
/// is after moving it outside decanter.
pub fn find_active_library(missing: &Path, picked: &Path) -> Result<(), Text> {
    let root = crate::achv_try!(decanter_core::bootstrap::library_in(picked).ok_or_else(|| not_a_library(picked)));
    crate::achv_try!(
        decanter_core::bootstrap::relocate(missing, &root)
            .inspect_err(|err| tracing::error!(missing = %missing.display(), %err, "cannot follow the moved library"))
            .map_err(|err| Text::new("messages.errors.save_libraries").arg("error", err))
    );
    // The library is already found: what still names the old place inside it is only logged.
    match db().map(|db| db.follow_moved_folder(missing, &root)) {
        Ok(Ok(_)) => forget_redundant_library_paths(),
        Ok(Err(err)) => tracing::warn!(root = %root.display(), %err, "cannot correct the paths in the moved library"),
        // `db()` already warned about why.
        Err(_) => {}
    }
    Ok(())
}

/// What picking `picked` as the library that went missing answers when it holds none.
pub fn not_a_library(picked: &Path) -> Text {
    Text::new("chrome.unavailable.not_a_library").arg("path", picked.display())
}

/// Makes `picked` (or the `steamapps` folder under it, the way Steam lays
/// out a library folder) one more place `profile_id` keeps games, and
/// returns that folder.
pub fn add_library_folder(profile_id: &str, picked: &std::path::Path) -> Result<std::path::PathBuf, Text> {
    let root = Library::root_under(picked);
    let library = library_for_profile(profile_id)?;
    // Nested folders would see each other's games twice, or miss them.
    if let Some(clash) = library
        .roots()
        .into_iter()
        .find(|existing| existing.starts_with(&root) || root.starts_with(existing))
    {
        return Err(Text::new("storage.errors.nested")
            .arg("path", root.display())
            .arg("folder", clash.display()));
    }
    crate::achv_try!(std::fs::create_dir_all(&root).map_err(|err| {
        Text::new("messages.errors.create_dir")
            .arg("path", root.display())
            .arg("error", err)
    }));
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    let db = db()?;
    crate::achv_try!(
        db.add_profile_library(profile_id, &root.to_string_lossy(), now)
            .map_err(|err| Text::new("storage.errors.add").arg("error", err))
    );
    if let Err(err) = db.set_steam_marked(profile_id, SteamMark::RemovedFolder, &root.to_string_lossy(), false) {
        tracing::warn!(profile_id, root = %root.display(), %err, "could not forget that the folder was removed");
    }
    if let Err(err) = library_for_profile(profile_id)
        .map_err(|err| err.to_string())
        .and_then(|library| library.write_libraryfolders().map_err(|err| err.to_string()))
    {
        // Informational only: decanter reads its folders from the database.
        tracing::warn!(profile_id, %err, "could not update libraryfolders.vdf");
    }
    Ok(root)
}

/// `profile_id`'s library folders whose disk isn't there — an unplugged
/// drive or card. Their games' manifests are on that disk too, so nothing
/// can say which games they are until it's back.
pub fn offline_library_folders(profile_id: &str) -> Vec<std::path::PathBuf> {
    db().ok()
        .and_then(|db| db.profile_extra_libraries(profile_id).ok())
        .unwrap_or_default()
        .into_iter()
        .map(std::path::PathBuf::from)
        .filter(|path| !path.is_dir())
        .collect()
}

/// Stops keeping games in `root`. Whatever is on that disk stays there. Remembered, so that finding
/// Steam's library folders doesn't bring it back.
pub fn remove_library_folder(profile_id: &str, root: &std::path::Path) -> Result<(), Text> {
    let db = db()?;
    crate::achv_try!(
        db.remove_profile_library(profile_id, &root.to_string_lossy())
            .map_err(|err| Text::new("storage.errors.remove").arg("error", err))
    );
    if let Err(err) = db.set_steam_marked(profile_id, SteamMark::RemovedFolder, &root.to_string_lossy(), true) {
        tracing::warn!(profile_id, root = %root.display(), %err, "could not remember that the folder was removed");
    }
    // Re-adding the folder later starts again from its default cache, and not hidden.
    if let Err(err) = db.set_library_cache(root, None) {
        tracing::warn!(profile_id, root = %root.display(), %err, "could not forget the folder's cache location");
    }
    if let Err(err) = db.set_folder_hidden(profile_id, root, false) {
        tracing::warn!(profile_id, root = %root.display(), %err, "could not forget that the folder was hidden");
    }
    if let Err(err) = library_for_profile(profile_id)
        .map_err(|err| err.to_string())
        .and_then(|library| library.write_libraryfolders().map_err(|err| err.to_string()))
    {
        tracing::warn!(profile_id, %err, "could not update libraryfolders.vdf");
    }
    Ok(())
}

/// Same as [`library_for_profile`], resolved from an account id instead —
/// every account-scoped call site in this module has one of these in
/// scope, not a `profile_id`. An external game is filed under its profile's
/// id in place of an account (see `crate::external`), so a profile id
/// resolves to that profile's own library too. Falls back to [`library`]
/// for an account that resolves to no profile (shouldn't happen in
/// practice, but an orphaned account is still better served by the shared
/// default than a hard failure).
pub fn library_for_account(account_id: &str) -> Result<Library, StoreError> {
    match profile_for_account(account_id)? {
        Some(profile_id) => library_for_profile(&profile_id),
        None => library(),
    }
}

pub(crate) fn profile_for_account(account_id: &str) -> Result<Option<String>, StoreError> {
    profile_in(&db()?, account_id)
}

fn profile_in(db: &Db, account_id: &str) -> Result<Option<String>, StoreError> {
    for storefront in [Storefront::Gog, Storefront::AmazonGames, Storefront::EpicGames] {
        let found = crate::achv_try!(
            db.profile_id_for_account(account_id, storefront)
                .inspect_err(
                    |err| tracing::warn!(account_id, %err, "failed to resolve profile for account, using default")
                )
                .map_err(StoreError::Query)
        );
        if found.is_some() {
            return Ok(found);
        }
    }
    let is_profile = db
        .list_profiles()
        .inspect_err(|err| tracing::warn!(account_id, %err, "failed to list profiles, using default library"))
        .is_ok_and(|profiles| profiles.iter().any(|profile| profile.id == account_id));
    Ok(is_profile.then(|| account_id.to_owned()))
}

/// The folder new installs of `profile_id` go in when nothing asks, or `None` for its main one.
/// The stored choice counts only while it is still one of the profile's present library folders;
/// a missing disk or a removed folder falls back to the main one and leaves the choice stored.
pub fn default_install_folder(profile_id: &str) -> Option<std::path::PathBuf> {
    let stored = std::path::PathBuf::from(db().ok()?.profile_default_folder(profile_id).ok().flatten()?);
    let library = library_for_profile(profile_id).ok()?;
    (stored.as_path() != library.root() && library.roots().contains(&stored)).then_some(stored)
}

/// Makes `root`, one of `profile_id`'s library folders, receive its new installs by default; the
/// main folder clears the choice. Nothing moves.
pub fn set_default_install_folder(profile_id: &str, root: &std::path::Path) -> Result<(), Text> {
    let library = library_for_profile(profile_id)?;
    if !library.roots().iter().any(|known| known == root) {
        return Err(Text::new("storage.errors.not_a_folder").arg("path", root.display()));
    }
    let db = db()?;
    let saved = if root == library.root() {
        db.set_profile_default_folder(profile_id, None)
    } else {
        db.set_profile_default_folder(profile_id, Some(&root.to_string_lossy()))
    };
    saved.map_err(|err| Text::new("storage.errors.default").arg("error", err))
}

/// [`default_install_folder`] for the profile `account_id` belongs to.
pub fn default_install_folder_for_account(account_id: &str) -> Option<std::path::PathBuf> {
    default_install_folder(&profile_for_account(account_id).ok()??)
}

/// The library folders `profile_id` hid in Storage.
pub fn hidden_folders(profile_id: &str) -> std::collections::HashSet<PathBuf> {
    db().ok()
        .and_then(|db| {
            db.hidden_folders(profile_id)
                .inspect_err(|err| tracing::warn!(profile_id, %err, "failed to list hidden library folders"))
                .ok()
        })
        .unwrap_or_default()
}

/// The hidden library folders `profile_id` keeps out of sight: all of them unless hiding is on and
/// Storage's "Show hidden libraries" is checked.
pub fn concealed_folders(profile_id: &str) -> std::collections::HashSet<PathBuf> {
    let hidden = hidden_folders(profile_id);
    if hidden.is_empty() {
        return hidden;
    }
    let shown = db().ok().is_some_and(|db| {
        db.hiding_enabled().unwrap_or(false)
            && db
                .setting(&format!("{}:{profile_id}", crate::views::storage::SHOW_HIDDEN_FOLDERS))
                .ok()
                .flatten()
                .as_deref()
                == Some("1")
    });
    if shown {
        std::collections::HashSet::new()
    } else {
        hidden
    }
}

/// `roots` (primary first, as [`Library::roots`] lists them) without the folders `profile_id` hid
/// in Storage, for the places that offer library folders as choices. The default install target
/// and a lone folder stay even when hidden, since a new install has to land in one of them.
pub fn offered_folders(profile_id: &str, roots: Vec<PathBuf>) -> Vec<PathBuf> {
    let hidden = hidden_folders(profile_id);
    if hidden.is_empty() || roots.len() < 2 {
        return roots;
    }
    let default = default_install_folder(profile_id).or_else(|| roots.first().cloned());
    roots
        .into_iter()
        .filter(|root| !hidden.contains(root) || default.as_ref() == Some(root))
        .collect()
}

/// [`offered_folders`] for the profile `account_id` belongs to; all of `roots` when it has none.
pub fn offered_folders_for_account(account_id: &str, roots: Vec<PathBuf>) -> Vec<PathBuf> {
    match profile_for_account(account_id) {
        Ok(Some(profile_id)) => offered_folders(&profile_id, roots),
        Ok(None) | Err(_) => roots,
    }
}

/// Everything this account has installed, newest manifest shape or not.
/// An unreadable library reads as "nothing installed", which is a better
/// failure than a screen that won't render.
pub fn installed(account_id: &str) -> std::collections::BTreeMap<String, InstalledGame> {
    library_for_account(account_id)
        .map(|library| {
            let games = library.scan(account_id);
            tracing::debug!(account_id, count = games.len(), "scanned installed games");
            games
        })
        // `library()` already warned about why; this is just the local fallout.
        .unwrap_or_else(|_| {
            tracing::debug!(account_id, "reporting nothing installed, library unavailable");
            Default::default()
        })
}

/// The GOG language tags a new install of `product_id` asks for, best first: the one chosen for
/// the game before, else those of the app's own language (#1355).
pub fn gog_languages(account_id: &str, product_id: &str) -> Vec<String> {
    let chosen = db().ok().and_then(|db| {
        db.game_language(account_id, Storefront::Gog, product_id)
            .inspect_err(|err| tracing::warn!(account_id, product_id, %err, "failed to read the game's language"))
            .ok()
            .flatten()
    });
    chosen.map_or_else(app_gog_languages, |tag| vec![tag])
}

/// The GOG language tags that fit the app's language, best first.
pub fn app_gog_languages() -> Vec<String> {
    let ui = crate::i18n::saved().unwrap_or_else(crate::i18n::Language::system);
    decanter_gog::language::preferred_for_ui(ui.code())
        .iter()
        .map(|tag| (*tag).to_owned())
        .collect()
}

/// Remembers `tag` as the language `product_id` installs in from now on.
pub fn set_gog_language(account_id: &str, product_id: &str, tag: &str) {
    let saved = db().and_then(|db| {
        db.set_game_language(account_id, Storefront::Gog, product_id, Some(tag))
            .map_err(StoreError::Query)
    });
    if let Err(err) = saved {
        tracing::warn!(account_id, product_id, %err, "failed to save the game's language");
    }
}

pub fn installed_game(account_id: &str, game_id: &str) -> Option<InstalledGame> {
    let Some(library) = library_for_account(account_id).ok() else {
        tracing::debug!(
            account_id,
            game_id,
            "reporting game as not installed, library unavailable"
        );
        return None;
    };
    installed_game_in(&library, account_id, game_id)
}

/// [`installed_game`] against a `library` the caller already resolved, so a pass over many games
/// reads the profile's library settings once instead of once per game.
pub fn installed_game_in(library: &Library, account_id: &str, game_id: &str) -> Option<InstalledGame> {
    // An external game's id is a uuid, never a GOG or Amazon product id, so
    // trying every storefront can't pick up the wrong game. A Steam entry is filed
    // under the profile, which no GOG account ever is.
    library
        .read_manifest(account_id, Storefront::Gog, game_id)
        .or_else(|| library.read_manifest(account_id, Storefront::AmazonGames, game_id))
        .or_else(|| library.read_manifest(account_id, Storefront::EpicGames, game_id))
        .or_else(|| library.read_manifest(account_id, Storefront::Unspecified, game_id))
        .or_else(|| library.read_manifest(account_id, Storefront::Steam, game_id))
}

/// Sets (or clears) which local folder syncs against this game's Cloud
/// Saves bucket — usually pre-filled from [`detect_cloud_save_locations`],
/// but always overridable by hand.
pub fn set_cloud_save_path(account_id: &str, product_id: &str, path: Option<&str>) -> Result<(), StoreError> {
    let library = crate::achv_try!(library_for_account(account_id));
    let mut current = crate::achv_try!(
        installed_game(account_id, product_id).ok_or_else(|| StoreError::NotInstalled(product_id.to_owned()))
    );
    current.set_cloud_save_path(path.filter(|value| !value.is_empty()).map(str::to_string));
    library
        .write_manifest(&current)
        .inspect(|()| tracing::debug!(account_id, product_id, "cloud save path updated"))
        .inspect_err(|err| tracing::error!(account_id, product_id, %err, "failed to save cloud save path"))
        .map_err(StoreError::Manifest)
}

/// Asks GOG's remote-config where this game keeps its saves. Empty means
/// the game has no auto-detectable location (cloud saves off for this
/// build, or GOG reports none) — the caller falls back to letting the user
/// pick a folder by hand.
pub async fn detect_cloud_save_locations(
    account_id: &str,
    game: &InstalledGame,
) -> Result<Vec<decanter_gog::save_location::SaveLocation>, Text> {
    let library = crate::achv_try!(library_for_account(account_id));
    let install_dir = crate::achv_try!(
        library
            .install_dir(&game.install_dir)
            .ok_or_else(|| Text::new("messages.errors.install_dir"))
    );
    let folders = crate::achv_try!(user_folders(account_id, &game.game_id));
    tracing::debug!(account_id, game_id = %game.game_id, "detecting cloud save locations");
    decanter_gog::save_location::detect(account_id, &game.game_id, &install_dir, &folders)
        .await
        .inspect(|locations| {
            tracing::debug!(account_id, game_id = %game.game_id, found = locations.len(), "cloud save locations detected");
        })
        // Recoverable: the caller falls back to letting the user pick a folder by hand.
        .inspect_err(|err| tracing::warn!(account_id, game_id = %game.game_id, %err, "cloud save location detection failed"))
        .map_err(Text::verbatim)
}

/// The account folders a game sees: the ones inside its prefix under
/// Proton, else the user's own (Windows and macOS).
fn user_folders(account_id: &str, game_id: &str) -> Result<decanter_gog::save_location::UserFolders, Text> {
    if crate::launch::in_prefixes() {
        return prefix_for(account_id, game_id)
            .map(|prefix| decanter_gog::save_location::UserFolders::in_prefix(&prefix.drive_c()))
            .ok_or_else(|| Text::new("messages.errors.prefix"));
    }
    decanter_gog::save_location::UserFolders::native().ok_or_else(|| {
        tracing::warn!(account_id, game_id, "could not resolve this account's folders");
        Text::new("messages.errors.user_folders")
    })
}

/// Stamps the manifest with when cloud saves last synced cleanly — the
/// "changed since when" threshold the next sync classifies against.
pub fn record_cloud_save_sync(account_id: &str, product_id: &str, last_sync: i64) -> Result<(), StoreError> {
    let library = crate::achv_try!(library_for_account(account_id));
    let mut current = crate::achv_try!(
        installed_game(account_id, product_id).ok_or_else(|| StoreError::NotInstalled(product_id.to_owned()))
    );
    current.cloud_save_last_sync = Some(last_sync);
    library
        .write_manifest(&current)
        // Failure is already warned about by every caller of this function; just note the outcome here.
        .inspect(|()| tracing::debug!(account_id, product_id, last_sync, "cloud save sync timestamp recorded"))
        .map_err(StoreError::Manifest)
}

/// Where a game runs: its own prefix, per account, created by umu on first
/// launch.
pub fn prefix_for(account_id: &str, game_id: &str) -> Option<decanter_runtime::Prefix> {
    let Some(library) = library_for_account(account_id).ok() else {
        tracing::debug!(account_id, game_id, "no prefix, library unavailable");
        return None;
    };
    // A game a launcher installed runs in that launcher's prefix.
    let owner = installed_game(account_id, game_id)
        .and_then(|game| game.prefix_of)
        .unwrap_or_else(|| game_id.to_owned());
    let Some(compatdata) = library.compatdata(account_id, &owner) else {
        tracing::warn!(account_id, game_id, "could not resolve compatdata path for prefix");
        return None;
    };
    Some(decanter_runtime::Prefix::new(compatdata))
}

/// The host path to a game's executable, or `None` when the manifest names
/// none — the "instalado, pero sin ejecutable detectado" case.
///
/// A shortcut (`Storefront::Unspecified`) stores its own absolute host
/// path directly rather than a path relative to an install directory
/// under `common/` — it was never installed there, it points at wherever
/// the user's file already lived.
pub fn executable_for(game: &InstalledGame) -> Option<std::path::PathBuf> {
    let Some(executable) = game.launch_executable.as_deref() else {
        return None;
    };
    if game.storefront == Storefront::Unspecified {
        return Some(std::path::PathBuf::from(executable));
    }
    let Some(library) = library_for_account(&game.account_id).ok() else {
        tracing::debug!(game_id = %game.game_id, "no executable path, library unavailable");
        return None;
    };
    let Some(root) = library.install_dir(&game.install_dir) else {
        tracing::warn!(game_id = %game.game_id, install_dir = %game.install_dir, "could not resolve install directory");
        return None;
    };
    // Manifest paths are relative and forward-slashed; rejecting anything
    // that climbs keeps a hand-edited manifest from reaching outside the
    // install directory.
    let Some(relative) = decanter_runtime::sanitize_relative_path(executable) else {
        tracing::warn!(game_id = %game.game_id, executable, "launch executable path rejected as unsafe");
        return None;
    };
    Some(root.join(relative))
}

/// Which Proton a game runs on: the one of the collection it inherits
/// from, else its own pin, else the app-wide default, else whatever umu
/// resolves.
pub fn proton_for(game: &InstalledGame) -> decanter_runtime::Proton {
    let inherited = crate::views::library::inherited_runner(decanter_core::GameCopy {
        account_id: &game.account_id,
        storefront: game.storefront,
        product_id: &game.game_id,
    });
    proton_or_default(
        inherited
            .and_then(|collection| collection.proton)
            .or_else(|| game.proton.clone()),
    )
}

/// `pin` if there is one, else the app-wide default, else whatever umu
/// resolves — [`proton_for`] without a manifest to read the pin from.
pub fn proton_or_default(pin: Option<String>) -> decanter_runtime::Proton {
    let pinned = pin.or_else(|| {
        // `db()` already warned about why, if it failed.
        let db = db().ok()?;
        db.default_proton()
            .inspect_err(|err| tracing::warn!(%err, "failed to read default proton"))
            .ok()
            .flatten()
    });
    match pinned {
        Some(proton) => decanter_runtime::Proton::Named(proton),
        None => decanter_runtime::Proton::Latest,
    }
}

/// Whether a change to Steam's shortcuts or library folders is staged and
/// waiting for Steam to be restarted to take effect — see
/// `decanter_core::steam::export`'s own doc for why a write can't always go
/// straight to Steam's files. `false` without a Steam install, which is
/// exactly what nothing pending looks like too.
#[must_use]
pub fn steam_shortcuts_pending() -> bool {
    let Some(steam_root) = decanter_core::steam::steam_root() else {
        return false;
    };
    decanter_core::steam::folders::has_pending(&steam_root)
        || decanter_core::steam::local_user_id(&steam_root)
            .is_some_and(|user_id| decanter_core::steam::has_pending_changes(&steam_root, &user_id))
}

/// Why [`restart_steam_to_apply_pending`] didn't apply the staged change.
pub enum RestartSteamError {
    /// Whether Steam is open can't be told from here (a container without
    /// Steam's `.steam` folder); only the user can confirm it's closed.
    NeedsCloseConfirmation,
    Failed(Text),
}

/// Shuts Steam down, swaps the staged `shortcuts.vdf` and `libraryfolders.vdf` into place, and
/// starts it back up — the button behind [`steam_shortcuts_pending`]'s
/// banner. Runs on a blocking worker since it waits (synchronously, with
/// its own timeout) for the real Steam process to exit.
pub async fn restart_steam_to_apply_pending(user_confirmed_closed: bool) -> Result<(), RestartSteamError> {
    crate::achv_try!(
        tokio::task::spawn_blocking(move || {
            let steam_root = decanter_core::steam::steam_root()
                .ok_or_else(|| RestartSteamError::Failed(Text::new("settings.general.steam.no_install")))?;
            let user_id = decanter_core::steam::local_user_id(&steam_root);
            if user_id.is_none() && !decanter_core::steam::folders::has_pending(&steam_root) {
                return Err(RestartSteamError::Failed(Text::new("settings.general.steam.no_user")));
            }
            crate::steam_compat::apply_pending_and_restart(&steam_root, user_id.as_deref(), user_confirmed_closed)
                .inspect_err(|err| tracing::error!(%err, "failed to restart steam to apply pending shortcuts"))
                .map_err(|err| match err {
                    decanter_core::steam::ApplyError::SteamStateUnknown => RestartSteamError::NeedsCloseConfirmation,
                    decanter_core::steam::ApplyError::Io(err) => RestartSteamError::Failed(Text::verbatim(err)),
                })
        })
        .await
        .map_err(|err| RestartSteamError::Failed(Text::new("common.errors.internal_task").arg("error", err)))
    )
}

/// Whether the hiding options are on, kept where every view can read it without opening the
/// database on each draw.
struct HidingEnabled(bool);

impl Global for HidingEnabled {}

pub fn hiding_enabled(cx: &App) -> bool {
    cx.try_global::<HidingEnabled>().is_some_and(|hiding| hiding.0)
}

pub fn set_hiding_enabled(enabled: bool, cx: &mut App) {
    cx.set_global(HidingEnabled(enabled));
}

/// Reads the saved setting once at startup.
pub fn load_hiding_enabled(cx: &mut App) {
    let enabled = db()
        .and_then(|db| db.hiding_enabled().map_err(StoreError::Query))
        .inspect_err(|err| tracing::warn!(error = %err, "failed to read hiding_enabled setting, defaulting to off"))
        .unwrap_or(false);
    set_hiding_enabled(enabled, cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_of_any_store_resolves_to_its_profile() -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-profile-of-{}", std::process::id()));
        std::fs::create_dir_all(&base)?;
        let db = Db::open(base.join("decanter.db"))?;
        db.upsert_profile("profile", "Profile", 0)?;
        let mut found = Vec::new();
        for storefront in [Storefront::Gog, Storefront::AmazonGames, Storefront::EpicGames] {
            db.upsert_account(storefront.as_str_name(), storefront, "profile", "Name", 0)?;
            found.push(profile_in(&db, storefront.as_str_name())?);
        }
        found.extend([profile_in(&db, "profile")?, profile_in(&db, "nobody")?]);
        drop(db);
        std::fs::remove_dir_all(&base)?;

        let profile = Some("profile".to_owned());
        assert_eq!(
            found,
            [profile.clone(), profile.clone(), profile.clone(), profile, None]
        );
        Ok(())
    }

    #[test]
    fn a_newer_database_says_to_update_decanter() -> Result<(), Box<dyn std::error::Error>> {
        let Some(base) = crate::own_library::enter("core::tests::a_newer_database_says_to_update_decanter")? else {
            return Ok(());
        };
        let path = decanter_core::bootstrap::db_path(&base);
        std::fs::create_dir_all(path.parent().ok_or("parent")?)?;
        drop(Db::open(&path)?);
        // The header's `user_version`: https://www.sqlite.org/fileformat.html#the_database_header
        let mut content = std::fs::read(&path)?;
        content.splice(60..64, i32::MAX.to_be_bytes());
        std::fs::write(&path, &content)?;

        let shown = db().map(|_| ()).map_err(Text::from).err().ok_or("opened")?;
        assert!(shown.is_or_wraps(NEWER_DATABASE));
        assert!(shown.to_string().contains(&path.display().to_string()));
        let switched = switch_library(&base, "profile").err().ok_or("switched")?;
        assert!(switched.is_or_wraps(NEWER_DATABASE));
        // What runs at every start leaves it as it was.
        forget_redundant_library_paths();
        list_epic_games_in_main_library();
        assert_eq!(std::fs::read(&path)?, content);
        Ok(())
    }

    #[test]
    fn a_profile_s_moved_library_is_found_again() -> Result<(), Box<dyn std::error::Error>> {
        let Some(base) = crate::own_library::enter("core::tests::a_profile_s_moved_library_is_found_again")? else {
            return Ok(());
        };
        let (old, new) = (base.join("old").join("steamapps"), base.join("new").join("steamapps"));
        std::fs::create_dir_all(&old)?;
        crate::own_library::install(&Library::new(&old), Storefront::Gog, "1", "2", "")?;
        let db = Db::open_active()?;
        db.upsert_profile("profile", "Profile", 0)?;
        db.set_profile_library_path("profile", old.to_str())?;
        std::fs::rename(base.join("old"), base.join("new"))?;
        assert_eq!(missing_library("profile"), Some(old.clone()));

        // A folder that holds no library leaves everything as it was, and isn't turned into one.
        let empty = base.join("empty");
        std::fs::create_dir_all(&empty)?;
        for wrong in [&empty, &base.join("nowhere"), Path::new("relative")] {
            let refused = find_library_folder("profile", &old, wrong).err();
            assert!(refused.is_some_and(|err| err.is_or_wraps("chrome.unavailable.not_a_library")));
        }
        assert_eq!(std::fs::read_dir(&empty)?.count(), 0);
        assert_eq!(missing_library("profile"), Some(old.clone()));

        assert_eq!(
            find_library_folder("profile", &old, &base.join("new")).ok(),
            Some(new.clone())
        );
        assert_eq!(missing_library("profile"), None);
        assert_eq!(library_for_profile("profile")?.root(), new);
        assert!(!old.exists());

        // Moved into the library its database is in: unset again, to follow that one.
        std::fs::rename(&new, base.join("gone"))?;
        assert_eq!(find_library_folder("profile", &new, &base).ok(), Some(base.clone()));
        assert_eq!(db.profile_library_path("profile")?, None);
        Ok(())
    }

    #[test]
    fn epic_games_in_the_main_library_stay_listed() -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-epic-in-main-{}", std::process::id()));
        let main = base.join("main");
        std::fs::create_dir_all(&main)?;
        let db = Db::open(base.join("decanter.db"))?;
        for (profile, storefront, own) in [
            ("epic", Storefront::EpicGames, Some("own")),
            ("removed", Storefront::EpicGames, Some("own")),
            ("empty", Storefront::EpicGames, Some("own")),
            ("shared", Storefront::EpicGames, None),
            ("gog", Storefront::Gog, Some("own")),
        ] {
            db.upsert_profile(profile, profile, 0)?;
            db.set_profile_library_path(profile, own)?;
            let account = format!("{profile}-account");
            db.upsert_account(&account, storefront, profile, "Name", 0)?;
            if profile == "empty" {
                continue;
            }
            let manifest = Library::new(&main)
                .manifest_path(&account, storefront, "game")
                .ok_or("ids")?;
            std::fs::create_dir_all(manifest.parent().ok_or("parent")?)?;
            std::fs::write(
                manifest,
                format!(
                    r#""AppState" {{ "storefront" "{}" "accountid" "{account}" "gameid" "game" "installdir" "Game" }}"#,
                    storefront.as_str_name()
                ),
            )?;
        }
        let path = main.to_string_lossy();
        db.set_steam_marked("removed", SteamMark::RemovedFolder, &path, true)?;
        add_root_of_epic_games(&db, &main)?;
        add_root_of_epic_games(&db, &main)?;
        let mut listing = Vec::new();
        for profile in ["epic", "removed", "empty", "shared", "gog"] {
            if !db.profile_extra_libraries(profile)?.is_empty() {
                listing.push(profile);
            }
        }
        let folders = db.profile_extra_libraries("epic")?;
        drop(db);
        std::fs::remove_dir_all(&base)?;

        assert_eq!(listing, ["epic"]);
        assert_eq!(folders, [path]);
        Ok(())
    }
}
