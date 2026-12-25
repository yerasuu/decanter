//! Moving an installed game from one library folder to another — Steam's
//! "Move install folder" — files, prefix and manifest together, since a
//! game lives whole in one folder (see `decanter_core::Library`). Its mods,
//! what it wrote with them on and the saves set aside go too.
//!
//! Files and prefix go through the same transfer an imported prefix does:
//! a rename on one disk, otherwise an rsync into a staging directory that
//! only takes the real name once whole. The manifest moves last, so until
//! everything has landed the game is still recorded where it was.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use decanter_core::{InstalledGame, Library, Storefront};
use decanter_ps::library::{Game, Refusal};

use crate::external::transfer::{self, Mode, Progress};
use crate::i18n::Text;

/// Moves `game_id` (of `account_id`, which for an external game is its
/// profile) into the library folder `to`, along with its mods and any game a
/// launcher in its prefix installed. Blocking: on another disk every byte is
/// copied.
pub fn move_game(account_id: &str, game_id: &str, to: &Path, progress: &Progress) -> Result<(), Text> {
    let library = crate::achv_try!(crate::core::library_for_account(account_id));
    let from = crate::achv_try!(
        library
            .root_of(account_id, game_id)
            .ok_or_else(|| Text::new("messages.errors.not_installed"))
    );
    if from == to {
        return Ok(());
    }
    let game = crate::achv_try!(
        movable(&library, account_id, game_id).ok_or_else(|| Text::new("messages.errors.not_installed"))
    );
    if game.prefix_of.is_some() {
        return Err(Text::new("storage.errors.hosted"));
    }
    if crate::launch::is_running(account_id, game_id) {
        return Err(Text::new("storage.errors.running"));
    }
    // Held to the end, since a save written while its folder is copied would go with the original.
    let _claim = crate::achv_try!(
        crate::running::claim(crate::running::Game::pc(account_id, game_id)).map_err(|busy| busy.localized())
    );
    let free = if crate::state::same_disk(&from, to) {
        None
    } else {
        decanter_core::disk_usage(to).map(|(free, _)| free)
    };
    move_between(&library, game, &from, to, free, progress)
}

/// Whose games decanter installed or added itself; a Steam entry's files are Steam's to move.
pub const MOVABLE: [Storefront; 4] = [
    Storefront::Gog,
    Storefront::AmazonGames,
    Storefront::EpicGames,
    Storefront::Unspecified,
];

fn movable(library: &Library, account_id: &str, game_id: &str) -> Option<InstalledGame> {
    MOVABLE
        .into_iter()
        .find_map(|storefront| library.read_manifest(account_id, storefront, game_id))
}

/// A folder of the game and where it goes.
type Folder = (PathBuf, PathBuf);

/// `free` is the room in `to`, `None` when it is not known or nothing has to be copied.
fn move_between(
    library: &Library,
    game: InstalledGame,
    from: &Path,
    to: &Path,
    free: Option<u64>,
    progress: &Progress,
) -> Result<(), Text> {
    let (account_id, game_id) = (game.account_id.clone(), game.game_id.clone());
    // Storefront files under `common/`, which another account in the same
    // folder may share — moving them would pull them out from under it.
    let files = (game.storefront != Storefront::Unspecified)
        .then(|| library.install_dir(&game.install_dir))
        .flatten()
        .filter(|dir| dir.starts_with(from) && dir.is_dir());
    if files.is_some() && library.install_dir_is_shared(&game.install_dir, &account_id, &game_id) {
        return Err(Text::new("storage.errors.shared"));
    }
    let prefix = |root: &Path| root.join("compatdata").join(&account_id).join(&game_id);
    let mut folders: Vec<Folder> = Vec::new();
    folders.extend(files.map(|files| (files, to.join("common").join(&game.install_dir))));
    // From where the install was, also when an earlier move left them behind.
    let mods = crate::mods::in_root(from, &game).zip(crate::mods::in_root(to, &game));
    if let Some((old, new)) = &mods {
        folders.extend(crate::achv_try!(
            old.folders_beside_install(new).map_err(Text::verbatim)
        ));
    }
    folders.push((prefix(from), prefix(to)));
    for (_, target) in &folders {
        if target.exists() && std::fs::read_dir(target).is_ok_and(|mut entries| entries.next().is_some()) {
            return Err(Text::new("storage.errors.exists").arg("path", target.display()));
        }
        crate::achv_try!(create_parent(target));
    }
    tracing::info!(account_id, game_id, from = %from.display(), to = %to.display(), "moving game to another library folder");

    let ready = mods.as_ref().map_or(Ok(()), |(old, _)| old.unlink_play_trees());
    let moved = ready
        .map_err(Text::verbatim)
        .and_then(|()| free.map_or(Ok(()), |free| check_room(&folders, to, free)))
        .and_then(|()| move_folders(&folders, progress).map_err(|err| err.localized()))
        .and_then(|()| copy_records(&game, from, to).inspect_err(|_| put_back(&folders)));
    if let Some((old, new)) = &mods {
        let mods = if moved.is_ok() { new } else { old };
        if let Err(err) = mods.link_saves_again() {
            // The next launch links it, or keeps the saves apart and asks.
            tracing::warn!(account_id, game_id, %err, "could not link the game's save folder after the move");
        }
    }
    crate::achv_try!(moved);

    // External games, and the games their launchers installed, record an
    // absolute executable path; one inside the prefix moved with it.
    let hosted: Vec<InstalledGame> = library
        .scan(&account_id)
        .into_values()
        .filter(|other| other.prefix_of.as_deref() == Some(game_id.as_str()))
        .collect();
    for record in std::iter::once(game.clone()).chain(hosted) {
        let mut record = record;
        for (old, new) in &folders {
            record.rebase_paths(old, new);
        }
        crate::achv_try!(
            library
                .relocate_manifest(&record, to)
                .inspect_err(
                    |err| tracing::error!(account_id, game_id = record.game_id, %err, "could not relocate the manifest")
                )
                .map_err(|err| Text::new("storage.errors.manifest")
                    .arg("game", &record.name)
                    .arg("error", err))
        );
    }
    forget_records(&game, from);
    tracing::info!(account_id, game_id, to = %to.display(), "game moved to another library folder");
    Ok(())
}

fn create_parent(path: &Path) -> Result<(), Text> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent).map_err(|err| {
        Text::new("messages.errors.create_dir")
            .arg("path", parent.display())
            .arg("error", err)
    })
}

/// Refuses, before anything is copied, a game that doesn't fit in `to` whole.
fn check_room(folders: &[Folder], to: &Path, free: u64) -> Result<(), Text> {
    let mut needed = 0_u64;
    for (old, _) in folders.iter().filter(|(old, _)| old.is_dir()) {
        let size = crate::achv_try!(decanter_core::directory_size(old).map_err(|err| {
            tracing::error!(dir = %old.display(), %err, "could not measure a folder of the game");
            transfer::Error::Measure { path: old.clone(), err }.localized()
        }));
        needed = needed.saturating_add(size);
    }
    if needed > free {
        tracing::warn!(to = %to.display(), needed, free, "refusing to move a game that doesn't fit");
        return Err(Text::new("storage.queue.errors.full")
            .arg("path", to.display())
            .arg("needed", crate::format::bytes(needed))
            .arg("free", crate::format::bytes(free)));
    }
    Ok(())
}

/// Moves each folder that is there. Half a game in each library folder runs
/// from neither, so when one fails the ones before it go back.
fn move_folders(folders: &[Folder], progress: &Progress) -> Result<(), transfer::Error> {
    for (index, (old, new)) in folders.iter().enumerate() {
        if !old.is_dir() {
            continue;
        }
        if let Err(err) = transfer::bring(old, new, Mode::Move, progress.stop_flag(), |done| progress.record(done)) {
            tracing::error!(from = %old.display(), %err, "could not move a folder of the game");
            put_back(folders.get(..index).unwrap_or_default());
            return Err(err);
        }
    }
    Ok(())
}

fn put_back(folders: &[Folder]) {
    for (old, new) in folders.iter().rev().filter(|(_, new)| new.is_dir()) {
        if let Err(err) = transfer::bring(new, old, Mode::Move, &AtomicBool::new(false), |_| {}) {
            tracing::error!(from = %new.display(), to = %old.display(), %err, "could not move a folder back after the move failed");
        }
    }
}

/// Copies the manifests a store's install is verified, updated and uninstalled by, which are beside
/// neither its files nor its prefix. The ones in `from` stay until the game is recorded in `to`.
fn copy_records(game: &InstalledGame, from: &Path, to: &Path) -> Result<(), Text> {
    let records = match game.storefront {
        #[cfg(target_os = "linux")]
        Storefront::AmazonGames => decanter_amazon::saved_manifests(from, to, game),
        Storefront::EpicGames => decanter_epic::saved_manifests(from, to, game),
        _ => Vec::new(),
    };
    for (record, target) in records {
        crate::achv_try!(create_parent(&target));
        crate::achv_try!(
            std::fs::copy(&record, &target)
                .inspect_err(
                    |err| tracing::error!(path = %record.display(), %err, "could not copy a store's record of the game")
                )
                .map_err(|err| Text::new("storage.errors.manifest")
                    .arg("game", &game.name)
                    .arg("error", err))
        );
    }
    Ok(())
}

fn forget_records(game: &InstalledGame, from: &Path) {
    let forgotten = match game.storefront {
        #[cfg(target_os = "linux")]
        Storefront::AmazonGames => decanter_amazon::forget_saved_manifests(from, game),
        Storefront::EpicGames => decanter_epic::forget_saved_manifests(from, game),
        _ => Ok(()),
    };
    if let Err(err) = forgotten {
        tracing::warn!(from = %from.display(), game_id = game.game_id, %err, "could not remove a store's record of the moved game");
    }
}

/// Moves the PS dump in `dir` into `library_root`'s games folder, keeping
/// its folder name. The caller makes sure the game isn't running. Blocking:
/// on another disk every byte is copied, and the original is only removed
/// once the copy is whole.
pub fn move_dump(dir: &Path, library_root: &Path, progress: &Progress) -> Result<(), Text> {
    let games = decanter_ps::paths::games_in(library_root);
    // A dump lying straight in a games folder is that folder itself: it
    // gets its own folder first, so the other dumps stay behind.
    let wrapped = if dir.ends_with("psport/games") {
        crate::achv_try!(wrap_root_dump(dir)).map(|(_, wrapped)| wrapped)
    } else {
        None
    };
    let dir = wrapped.as_deref().unwrap_or(dir);
    let Some(name) = dir
        .file_name()
        .filter(|_| dir.parent().is_some_and(|parent| parent.ends_with("psport/games")))
    else {
        return Err(Text::new("messages.errors.not_installed"));
    };
    if dir.parent() == Some(games.as_path()) {
        return Ok(());
    }
    let target = games.join(name);
    if target.exists() && std::fs::read_dir(&target).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(Text::new("storage.errors.exists").arg("path", target.display()));
    }
    crate::achv_try!(std::fs::create_dir_all(&games).map_err(|err| {
        Text::new("messages.errors.create_dir")
            .arg("path", games.display())
            .arg("error", err)
    }));
    tracing::info!(from = %dir.display(), to = %target.display(), "moving PS dump to another library folder");
    crate::achv_try!(
        transfer::bring(dir, &target, Mode::Move, progress.stop_flag(), |done| progress
            .record(done))
        .inspect_err(|err| tracing::error!(dir = %dir.display(), %err, "could not move the PS dump"))
    );
    crate::dump_size::moved(dir, &target);
    tracing::info!(to = %target.display(), "PS dump moved to another library folder");
    Ok(())
}

/// Where the dump `game` read from `source` lands in `games`, the primary
/// games folder: under the picked folder's own name when it is a plain one,
/// else under its title id, never under anything else its metadata says.
/// Refused when `source` is already in one of `games_folders` (the
/// profile's, `games` among them), holds one, or the name is taken.
pub fn dump_target(source: &Path, game: &Game, games: &Path, games_folders: &[PathBuf]) -> Result<PathBuf, Text> {
    // Compared as the filesystem resolves them, so a link to the games
    // folder can't pass for a folder outside it.
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let real_source = real(source);
    for folder in games_folders.iter().map(PathBuf::as_path).chain(std::iter::once(games)) {
        let folder = real(folder);
        if real_source.starts_with(&folder) {
            return Err(Text::new("ps.add.refused.in_games").arg("path", source.display()));
        }
        if folder.starts_with(&real_source) {
            return Err(Text::new("ps.add.refused.holds_games").arg("path", source.display()));
        }
    }
    let name = source
        .file_name()
        .and_then(|name| name.to_str())
        // A leading dot would hide it, and is how staging folders are named.
        .filter(|name| !name.starts_with('.'))
        .unwrap_or(&game.title_id);
    let target = games.join(name);
    if target.exists() && std::fs::read_dir(&target).is_ok_and(|mut entries| entries.next().is_some()) {
        return Err(Text::new("storage.errors.exists").arg("path", target.display()));
    }
    Ok(target)
}

/// Why [`decanter_ps::library::inspect`] turned the folder at `path` down.
pub fn dump_refusal(path: &Path, refusal: &Refusal) -> Text {
    match refusal {
        Refusal::NotFolder => Text::new("ps.add.refused.not_folder"),
        Refusal::NotDump => Text::new("ps.add.refused.not_dump"),
        Refusal::TitleId(title_id) => Text::new("ps.add.refused.title_id").arg("title_id", title_id),
        Refusal::NoEboot => Text::new("ps.add.refused.no_eboot"),
    }
    .arg("path", path.display())
}

/// Brings the dump in `source` to `target` (from [`dump_target`]). Blocking:
/// a copy, or a move to another disk, copies every byte. A copy that fails
/// or is cancelled leaves nothing at `target`, and `source` is only removed
/// by a move once the copy is whole.
pub fn add_dump(source: &Path, target: &Path, mode: Mode, progress: &Progress) -> Result<(), Text> {
    if let Some(games) = target.parent() {
        crate::achv_try!(std::fs::create_dir_all(games).map_err(|err| {
            Text::new("messages.errors.create_dir")
                .arg("path", games.display())
                .arg("error", err)
        }));
    }
    tracing::info!(from = %source.display(), to = %target.display(), moved = mode == Mode::Move, "adding PS dump");
    if let Err(err) = transfer::bring(source, target, mode, progress.stop_flag(), |done| progress.record(done)) {
        if !matches!(err, transfer::Error::Cancelled) {
            tracing::error!(from = %source.display(), %err, "could not add the PS dump");
        }
        // Unlike a prefix import, nothing retries into a dump's staging: a
        // half copy would only sit in the games folder.
        transfer::discard_staging(target);
        return Err(err.localized());
    }
    if mode == Mode::Move {
        crate::dump_size::moved(source, target);
    }
    tracing::info!(to = %target.display(), "PS dump added");
    Ok(())
}

/// Puts a dump lying straight in the games folder `games` into a folder of
/// its own, `games/<TITLE_ID>` (`<TITLE_ID>-2`... when taken): a games
/// folder that is itself a dump can't move without every other dump in it.
///
/// Only renames, on one disk. The dump's entries gather in
/// `.<name>.wrapping`, `sce_sys` last so that the root reads as the dump
/// until everything else is across, and the next call finishes one a crash
/// cut short. Other dumps in `games` and staging folders stay. Blocking; the
/// caller makes sure the game isn't running.
pub fn wrap_root_dump(games: &Path) -> Result<Option<(Game, PathBuf)>, Text> {
    let failed = |path: &Path, err: std::io::Error| {
        tracing::error!(games = %games.display(), path = %path.display(), %err, "could not put a PS dump in its own folder");
        Text::new("ps.games.wrap_failed")
            .arg("path", games.display())
            .arg("error", err)
    };
    let root_dump = decanter_ps::library::read_game(games);
    let (staging, name) = match (unfinished_wrap(games), &root_dump) {
        (Some(unfinished), _) => unfinished,
        (None, None) => return Ok(None),
        (None, Some(game)) => {
            let Some(name) = std::iter::once(game.title_id.clone())
                .chain((2..100).map(|suffix| format!("{}-{suffix}", game.title_id)))
                .find(|name| !games.join(name).exists())
            else {
                return Err(failed(
                    &games.join(&game.title_id),
                    std::io::ErrorKind::AlreadyExists.into(),
                ));
            };
            (games.join(format!(".{name}.wrapping")), name)
        }
    };
    if root_dump.is_some() {
        crate::achv_try!(std::fs::create_dir_all(&staging).map_err(|err| failed(&staging, err)));
        let mut entries: Vec<_> = crate::achv_try!(std::fs::read_dir(games).map_err(|err| failed(games, err)))
            .flatten()
            .filter(|entry| !is_staging(&entry.file_name().to_string_lossy()))
            .filter(|entry| decanter_ps::library::read_game(&entry.path()).is_none())
            .collect();
        entries.sort_by_key(|entry| entry.file_name() == "sce_sys");
        for entry in entries {
            crate::achv_try!(
                std::fs::rename(entry.path(), staging.join(entry.file_name()))
                    .map_err(|err| failed(&entry.path(), err))
            );
        }
    }
    let target = games.join(&name);
    crate::achv_try!(std::fs::rename(&staging, &target).map_err(|err| failed(&target, err)));
    crate::dump_size::moved(games, &target);
    tracing::info!(games = %games.display(), to = %target.display(), "PS dump put in its own folder");
    Ok(decanter_ps::library::read_game(&target).map(|game| (game, target)))
}

/// A `.<name>.wrapping` folder an earlier [`wrap_root_dump`] left in
/// `games`, with the name it was taking.
fn unfinished_wrap(games: &Path) -> Option<(PathBuf, String)> {
    std::fs::read_dir(games).ok()?.flatten().find_map(|entry| {
        let file_name = entry.file_name();
        let name = file_name.to_str()?.strip_prefix('.')?.strip_suffix(".wrapping")?;
        (!name.is_empty() && !name.starts_with('.')).then(|| (entry.path(), name.to_owned()))
    })
}

/// A copy or wrap under way in a games folder, never part of a dump.
fn is_staging(name: &str) -> bool {
    name.starts_with('.') && (name.ends_with(".partial") || name.ends_with(".wrapping"))
}

#[cfg(all(test, unix))]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    use decanter_mods::{Installed, SaveFolder};

    use super::*;

    type Tested = Result<(), Box<dyn Error>>;

    /// Two library folders, the game in the first; deleted when dropped, so also by a test that fails.
    struct Lab {
        base: PathBuf,
        from: PathBuf,
        to: PathBuf,
        library: Library,
    }

    impl Drop for Lab {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.base) {
                tracing::warn!(%err, "a test's library was left behind");
            }
        }
    }

    impl Lab {
        fn new(name: &str, storefront: Storefront, extra: &str) -> Result<Self, Box<dyn Error>> {
            let base = std::env::temp_dir().join(format!("decanter-move-{name}-{}", std::process::id()));
            let (from, to) = (base.join("from"), base.join("to"));
            let library = Library::new(&from).with_extra_roots([to.clone()]);
            let manifest = library.manifest_path("1", storefront, "2").ok_or("ids")?;
            let lab = Self {
                base,
                from,
                to,
                library,
            };
            put(&lab.from.join("common/Game/game.exe"), "game")?;
            put(&lab.from.join("compatdata/1/2/system.reg"), "registry")?;
            put(
                &manifest,
                &format!(
                    r#""AppState" {{ "storefront" "{}" "accountid" "1" "gameid" "2" "installdir" "Game" {extra} }}"#,
                    storefront.as_str_name()
                ),
            )?;
            fs::create_dir_all(&lab.to)?;
            Ok(lab)
        }

        fn move_it(&self) -> Result<(), Box<dyn Error>> {
            self.move_with(None)
        }

        fn move_with(&self, free: Option<u64>) -> Result<(), Box<dyn Error>> {
            let game = movable(&self.library, "1", "2").ok_or("not movable")?;
            move_between(&self.library, game, &self.from, &self.to, free, &Progress::default())
                .map_err(|err| err.to_string().into())
        }
    }

    fn put(path: &Path, text: &str) -> Tested {
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        fs::write(path, text)?;
        Ok(())
    }

    fn read(path: &Path) -> Option<String> {
        fs::read_to_string(path).ok()
    }

    #[test]
    fn every_stores_game_moves_with_its_own_records() -> Tested {
        for (storefront, records) in [
            (Storefront::Gog, &[][..]),
            (
                Storefront::AmazonGames,
                &[("decanter/amazon/manifests/2.raw", "decanter/amazon/manifests/1/2.raw")],
            ),
            (
                Storefront::EpicGames,
                &[
                    (
                        "decanter/epic/manifests/1/2.manifest",
                        "decanter/epic/manifests/1/2.manifest",
                    ),
                    (
                        "decanter/epic/manifests/3.manifest",
                        "decanter/epic/manifests/1/3.manifest",
                    ),
                ],
            ),
        ] {
            let extra = r#""InstalledDLC" { "3" { "title" "DLC" "buildid" "A" } }"#;
            let lab = Lab::new(&format!("{storefront:?}"), storefront, extra)?;
            for (record, _) in records {
                put(&lab.from.join(record), record)?;
            }
            lab.move_it()?;
            assert_eq!(lab.library.root_of("1", "2").as_ref(), Some(&lab.to), "{storefront:?}");
            assert!(lab.to.join("common/Game/game.exe").is_file());
            assert!(lab.to.join("compatdata/1/2/system.reg").is_file());
            for (record, moved) in records {
                assert_eq!(read(&lab.to.join(moved)).as_deref(), Some(*record));
                assert!(!lab.from.join(record).exists(), "{record}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_game_whose_saves_are_syncing_does_not_read_as_running() -> Tested {
        let name = "relocate::tests::a_game_whose_saves_are_syncing_does_not_read_as_running";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        crate::own_library::install(&Library::new(&base), Storefront::Gog, "1", "2", "")?;
        let session = crate::running::claim(crate::running::Game::pc("1", "2"))?;
        let refused = move_game("1", "2", &base.join("to"), &Progress::default());
        assert_eq!(refused, Err(Text::new("common.game_busy")));
        drop(session);
        Ok(())
    }

    #[test]
    fn a_record_another_account_still_reads_stays() -> Tested {
        let lab = Lab::new("shared-record", Storefront::AmazonGames, "")?;
        let older = "decanter/amazon/manifests/2.raw";
        put(&lab.from.join(older), older)?;
        put(
            &lab.library
                .manifest_path("9", Storefront::AmazonGames, "2")
                .ok_or("ids")?,
            r#""AppState" { "storefront" "STOREFRONT_AMAZON_GAMES" "accountid" "9" "gameid" "2" "installdir" "Other" }"#,
        )?;
        lab.move_it()?;
        assert_eq!(read(&lab.from.join(older)).as_deref(), Some(older));
        assert_eq!(
            read(&lab.to.join("decanter/amazon/manifests/1/2.raw")).as_deref(),
            Some(older)
        );
        Ok(())
    }

    #[test]
    fn a_move_that_fails_halfway_puts_everything_back() -> Tested {
        let lab = Lab::new("undone", Storefront::Gog, "")?;
        let closed = lab.to.join("compatdata/1");
        fs::create_dir_all(&closed)?;
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o555))?;
        let failed = lab.move_it().is_err();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755))?;

        assert!(failed);
        assert_eq!(lab.library.root_of("1", "2").as_ref(), Some(&lab.from));
        assert_eq!(read(&lab.from.join("common/Game/game.exe")).as_deref(), Some("game"));
        assert!(lab.from.join("compatdata/1/2/system.reg").is_file());
        assert!(!lab.to.join("common/Game").exists());
        Ok(())
    }

    fn installed(saves: Option<&Path>) -> Installed<'_> {
        Installed {
            build_id: "A",
            saves,
            program: None,
            before_moving: &|| Ok(()),
        }
    }

    /// The game with a mod on and played, its save folder linked, saves set aside and, for account 9,
    /// saves only its play tree has.
    fn modded(name: &str) -> Result<Lab, Box<dyn Error>> {
        let lab = Lab::new(name, Storefront::Gog, "")?;
        let saves = lab.from.join("common/Game/Saves");
        put(&saves.join("before.sav"), "before")?;
        put(&lab.base.join("added/mod.txt"), "mod")?;
        let mods = lab.mods(&lab.from)?;
        for account in ["1", "9"] {
            mods.import_folder(&lab.base.join("added"), account, true)?;
        }
        let root = mods.prepare("1", installed(Some(&saves)))?.ok_or("no play tree")?.root;
        put(&root.join("Saves/new.sav"), "new")?;
        put(&root.join("game.cfg"), "config")?;
        let other = mods.prepare("9", installed(None))?.ok_or("no play tree")?.root;
        put(&other.join("Saves/only.sav"), "only")?;
        put(&lab.from.join("decanter/kept-saves/gog/2/1-100/slot.sav"), "aside")?;
        put(&lab.to.join("decanter/kept-saves/gog/2/9-50/slot.sav"), "there")?;
        Ok(lab)
    }

    impl Lab {
        fn mods(&self, root: &Path) -> Result<decanter_mods::GameMods, Box<dyn Error>> {
            let game = movable(&self.library, "1", "2").ok_or("not movable")?;
            Ok(crate::mods::in_root(root, &game).ok_or("no mods folder")?)
        }

        /// Everything of the game is in `root`, and the play tree leads to its saves there.
        fn expect_whole_in(&self, root: &Path) -> Tested {
            let mods = self.mods(root)?;
            let saves = root.join("common/Game/Saves");
            let play = mods.play_root("1")?.ok_or("no play tree")?;
            assert_eq!(play.join("Saves").canonicalize()?, saves.canonicalize()?);
            assert_eq!(read(&saves.join("before.sav")).as_deref(), Some("before"));
            assert_eq!(read(&saves.join("new.sav")).as_deref(), Some("new"));
            assert_eq!(read(&play.join("game.cfg")).as_deref(), Some("config"));
            assert_eq!(read(&play.join("mod.txt")).as_deref(), Some("mod"));
            let other = mods.play_root("9")?.ok_or("no play tree")?;
            assert_eq!(read(&other.join("Saves/only.sav")).as_deref(), Some("only"));
            assert_eq!(
                read(&root.join("decanter/kept-saves/gog/2/1-100/slot.sav")).as_deref(),
                Some("aside")
            );
            assert_eq!(
                read(&self.to.join("decanter/kept-saves/gog/2/9-50/slot.sav")).as_deref(),
                Some("there")
            );
            let prepared = mods.prepare("1", installed(Some(&saves)))?.ok_or("no play tree")?;
            assert_eq!(prepared.saves, SaveFolder::Linked(saves));
            assert_eq!(prepared.mods.len(), 1);
            Ok(())
        }
    }

    #[test]
    fn a_moved_game_takes_its_mods_and_every_save() -> Tested {
        let lab = modded("modded")?;
        lab.move_it()?;
        lab.expect_whole_in(&lab.to)?;
        assert!(!lab.from.join("decanter/mods/gog/2").exists());
        assert!(!lab.from.join("decanter/kept-saves/gog/2/1-100").exists());
        Ok(())
    }

    /// A folder that can't be renamed out of its parent is copied and then emptied, as one going to
    /// another disk is.
    #[test]
    fn a_modded_game_that_has_to_be_copied_loses_no_save() -> Tested {
        let lab = modded("copied")?;
        let parents = ["common", "decanter/mods/gog"].map(|parent| lab.from.join(parent));
        let set_mode = |mode| {
            parents
                .iter()
                .try_for_each(|parent| fs::set_permissions(parent, fs::Permissions::from_mode(mode)))
        };
        set_mode(0o555)?;
        let moved = lab.move_it();
        set_mode(0o755)?;
        moved?;
        assert!(!lab.from.join("common/Game/game.exe").exists());
        lab.expect_whole_in(&lab.to)
    }

    #[test]
    fn a_modded_game_whose_move_fails_is_whole_where_it_was() -> Tested {
        let lab = modded("modded-undone")?;
        let closed = lab.to.join("compatdata/1");
        fs::create_dir_all(&closed)?;
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o555))?;
        let failed = lab.move_it().is_err();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755))?;
        assert!(failed);
        lab.expect_whole_in(&lab.from)
    }

    #[test]
    fn a_game_moves_only_where_its_prefix_mods_and_saves_fit_too() -> Tested {
        let lab = modded("room")?;
        let everything = [
            "common/Game",
            "compatdata/1/2",
            "decanter/mods/gog/2",
            "decanter/kept-saves/gog/2/1-100",
        ]
        .iter()
        .map(|folder| decanter_core::directory_size(&lab.from.join(folder)))
        .sum::<std::io::Result<u64>>()?;
        assert!(lab.move_with(Some(everything.saturating_sub(1))).is_err());
        lab.expect_whole_in(&lab.from)?;
        lab.move_with(Some(everything))?;
        lab.expect_whole_in(&lab.to)
    }

    #[test]
    fn mods_already_in_the_destination_are_never_replaced() -> Tested {
        let lab = modded("occupied")?;
        let there = lab.to.join("decanter/mods/gog/2/profiles/9.toml");
        put(&there, "kept")?;
        assert!(lab.move_it().is_err());
        assert_eq!(read(&there).as_deref(), Some("kept"));
        lab.expect_whole_in(&lab.from)
    }
}
