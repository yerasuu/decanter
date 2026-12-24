//! decanter's side of third-party mods (`decanter_mods`): which folder a game's mods are in, and
//! the play tree a launch starts the game from.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use decanter_core::{InstalledGame, Library, Storefront};
use decanter_mods::{CopiedSaves, GameMods, Installed, KeepSaves, Prepared, SaveFolder, SaveState, Store, Unlinked};
use rust_i18n::t;

use crate::i18n::Text;
use crate::running::{Busy, Claim, Game};

/// Where pressure-vessel shares the host's files with the game by default, per Valve's
/// [Steam Linux Runtime known issues](https://github.com/ValveSoftware/steam-runtime/blob/master/doc/steamlinuxruntime-known-issues.md).
const SHARED_BY_DEFAULT: [&str; 6] = ["/home", "/media", "/mnt", "/run/media", "/opt", "/srv"];
const SHARE_VARIABLE: &str = "PRESSURE_VESSEL_FILESYSTEMS_RW";

/// The mods folder of an installed GOG, Amazon Games or Epic Games game, all of which install
/// under `common/<InstallDir>` with a manifest of their own, or of a Steam entry Steam has
/// installed. External games get mods later (design, open question 6), so they have none.
pub fn for_game(game: &InstalledGame) -> Option<GameMods> {
    if game.storefront == Storefront::Steam {
        return for_steam(game);
    }
    let store = store_of(game.storefront)?;
    let library = match crate::core::library_for_account(&game.account_id) {
        Ok(library) => library,
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no library, no mods folder");
            return None;
        }
    };
    let install = library.install_dir(&game.install_dir)?;
    GameMods::new(&install, store, &game.game_id)
        .inspect_err(|err| tracing::warn!(game_id = %game.game_id, %err, "no mods folder for the game"))
        .ok()
}

/// Whose games have their mods beside an install of decanter's own.
const fn store_of(storefront: Storefront) -> Option<Store> {
    match storefront {
        Storefront::Gog => Some(Store::Gog),
        Storefront::AmazonGames => Some(Store::Amazon),
        Storefront::EpicGames => Some(Store::Epic),
        _ => None,
    }
}

/// The mods folder `game` has while its install is in the library folder `root`, whether either is
/// there or not.
pub fn in_root(root: &Path, game: &InstalledGame) -> Option<GameMods> {
    let install = root.join("common").join(&game.install_dir);
    GameMods::new(&install, store_of(game.storefront)?, &game.game_id).ok()
}

/// A Steam entry's mods, kept in the decanter library root that files the entry since the Steam
/// library is Steam's, and copied into the folder Steam installed the game in (decision #1725);
/// `None` while Steam has it uninstalled or its disk is unplugged.
fn for_steam(game: &InstalledGame) -> Option<GameMods> {
    let install = crate::external::steam::entries::install_folder(game)?;
    let library = match crate::core::library_for_profile(&game.account_id) {
        Ok(library) => library,
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no library, no mods folder for the steam game");
            return None;
        }
    };
    let root = library
        .root_of(&game.account_id, &game.game_id)
        .unwrap_or_else(|| library.root().to_path_buf());
    GameMods::steam(&install, &root, &game.game_id)
        .inspect_err(|err| tracing::warn!(game_id = %game.game_id, %err, "no mods folder for the steam game"))
        .ok()
}

/// The DLL overrides the account's enabled mods give Wine, as `dll=mode (mod)` for Compatibilidad,
/// which shows everything that changes how Wine loads the game; `None` when there are none. With
/// the game's mods switched off it says they are not applied, since the launch leaves them out.
pub async fn override_summary(account_id: &str, game: &InstalledGame) -> Option<String> {
    let mods = for_game(game)?;
    let account = account_id.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let names = mods.list()?;
        let overrides = mods.dll_overrides(&account)?;
        let lines = overrides
            .iter()
            .map(|wanted| {
                let name = names
                    .iter()
                    .find(|manifest| manifest.id == wanted.from)
                    .map_or_else(|| wanted.from.to_string(), |manifest| manifest.name.clone());
                format!("{}={} ({name})", wanted.dll, wanted.mode)
            })
            .collect::<Vec<_>>();
        Ok::<_, decanter_mods::Error>((lines, mods.is_active(&account)?))
    })
    .await;
    match read {
        Ok(Ok((lines, _))) if lines.is_empty() => None,
        Ok(Ok((lines, true))) => Some(lines.join(", ")),
        Ok(Ok((lines, false))) => Some(t!("mods.toggles.compat_off", overrides = lines.join(", ")).into_owned()),
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "the mods' dll overrides could not be read");
            None
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "reading the mods' dll overrides stopped");
            None
        }
    }
}

/// Whether the account switched the game's mods off, for the Mods tab's label; a set file that
/// can't be read counts as on, since the Mods tab then says why.
pub fn is_switched_off(game: &InstalledGame) -> bool {
    for_game(game).is_some_and(|mods| {
        mods.is_active(&game.account_id)
            .inspect_err(|err| tracing::warn!(game_id = %game.game_id, %err, "the mods switch could not be read"))
            .is_ok_and(|active| !active)
    })
}

/// How many of the account's enabled mods an update of the game changed a file under, which are
/// left out of the play tree until the Mods tab keeps or disables them; checked right after the
/// update so the Updates tab can say so once.
pub async fn check_after_update(account_id: &str, game: &InstalledGame) -> usize {
    let Some(mods) = for_game(game) else {
        return 0;
    };
    let account = account_id.to_owned();
    let build_id = game.build_id.clone();
    match tokio::task::spawn_blocking(move || mods.needing_attention(&account, &build_id)).await {
        Ok(Ok(attention)) => {
            if !attention.is_empty() {
                tracing::warn!(game_id = %game.game_id, mods = attention.len(), "the update changed game files that mods replace");
            }
            attention.len()
        }
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "mods not checked after the update");
            0
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "checking the mods after the update stopped");
            0
        }
    }
}

/// What uninstalling a game removes of its mods, for the confirmation (decision #1133: say what
/// goes and how big it is).
#[derive(Clone, Copy)]
pub struct UninstallMods {
    /// What the game wrote into this account's play tree, which goes with the prefix.
    pub play_bytes: u64,
    pub mods: usize,
    pub mods_bytes: u64,
    /// Only when no other account still has the game installed, since its set may use them.
    pub can_remove_mods: bool,
}

/// Whether an uninstall also deletes the game's mods: off unless ticked (design, open question 9).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum OnUninstall {
    KeepMods,
    RemoveMods,
}

/// `None` when the game has no mods folder.
pub async fn uninstall_summary(account_id: &str, game: &InstalledGame) -> Option<UninstallMods> {
    let mods = for_game(game)?;
    if !mods.dir().exists() {
        return None;
    }
    // Without the library, taken as shared so that nothing another account may use is offered.
    let shared = crate::core::library_for_account(account_id).map_or(true, |library| {
        library.install_dir_is_shared(&game.install_dir, account_id, &game.game_id)
    });
    let account = account_id.to_owned();
    let read = tokio::task::spawn_blocking(move || {
        let all = mods.list()?;
        let play_bytes = mods.play_size(&account)?;
        Ok::<_, decanter_mods::Error>(UninstallMods {
            play_bytes,
            mods: all.len(),
            mods_bytes: all.iter().map(decanter_mods::ModManifest::size).sum(),
            can_remove_mods: !shared,
        })
    })
    .await;
    match read {
        Ok(Ok(summary)) => Some(summary),
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "the game's mods could not be measured for the uninstall");
            None
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "measuring the game's mods stopped");
            None
        }
    }
}

/// After the game's own uninstall: its play tree for the account goes, and its mods when asked.
pub async fn after_uninstall(account_id: &str, mods: Option<GameMods>, choice: OnUninstall) -> Result<(), String> {
    let Some(mods) = mods else {
        return Ok(());
    };
    let account = account_id.to_owned();
    tokio::task::spawn_blocking(move || {
        mods.remove_play(&account)?;
        if choice == OnUninstall::RemoveMods {
            mods.remove_all()?;
        }
        Ok::<_, decanter_mods::Error>(())
    })
    .await
    .map_err(|err| format!("removing the game's mods stopped: {err}"))?
    .map_err(|err| format!("the game is uninstalled, but its mods could not be removed: {err}"))
}

/// What a game's play tree is shaped by, found outside the mods crate, which knows no store.
struct Located {
    saves: Option<PathBuf>,
    program: Option<PathBuf>,
}

impl Located {
    async fn of(account_id: &str, game: &InstalledGame) -> Self {
        let saves = match game.storefront {
            Storefront::EpicGames => crate::epic_saves::folder(account_id, game)
                .await
                .ok()
                .map(|folder| folder.path().to_path_buf()),
            _ => game.cloud_save_path.as_deref().map(PathBuf::from),
        };
        Self {
            saves,
            program: crate::core::executable_for(game),
        }
    }

    fn installed<'game>(
        &'game self,
        game: &'game InstalledGame,
        before_moving: &'game dyn Fn() -> io::Result<()>,
    ) -> Installed<'game> {
        Installed {
            build_id: &game.build_id,
            saves: self.saves.as_deref(),
            program: self.program.as_deref(),
            before_moving,
        }
    }
}

/// A launch from a play tree instead of the install.
pub struct Play {
    install: PathBuf,
    /// The game's own save folder, when it is known.
    saves: Option<PathBuf>,
    prepared: Prepared,
}

/// Brings the account's play tree up to date; `None` when the game starts from its install as it
/// always did. Blocking work, run off the UI. The caller holds the game for `account_id`, and has to ask
/// [`last_sync`] again after it.
pub async fn prepare(account_id: &str, game: &InstalledGame) -> Result<Option<Play>, String> {
    // With no mods folder there is nothing to prepare, nor a save folder worth resolving for it.
    let Some(mods) = for_game(game).filter(|mods| mods.dir().exists()) else {
        return Ok(None);
    };
    let library = crate::core::library_for_account(account_id).map_err(|err| err.to_string())?;
    let located = Located::of(account_id, game).await;
    let (account, game) = (account_id.to_owned(), game.clone());
    let install = mods.install().to_path_buf();
    let saves = located.saves.clone();
    let prepared = tokio::task::spawn_blocking(move || prepare_to_launch(&mods, &library, &account, &game, &located))
        .await
        .map_err(|err| format!("the play tree's preparation stopped: {err}"))?
        .map_err(|err| format!("the game's mods could not be applied: {err}"))?;
    Ok(prepared.map(|prepared| Play {
        install,
        saves,
        prepared,
    }))
}

/// Saves only the play tree has wait for a launch with no session of another account sharing the
/// install, whose sync would still compare with what it started from.
fn prepare_to_launch(
    mods: &GameMods,
    library: &Library,
    account: &str,
    game: &InstalledGame,
    located: &Located,
) -> decanter_mods::Result<Option<Prepared>> {
    let others = RefCell::new(Vec::new());
    let before_moving = || {
        others.replace(claim_others(library, game).map_err(io::Error::other)?);
        forget_syncs(library, game)
    };
    mods.prepare(account, located.installed(game, &before_moving))
}

/// `path`, inside `install`, at the same place in the play tree at `root`.
fn rebased(install: &Path, root: &Path, path: &Path) -> Option<PathBuf> {
    path.strip_prefix(install).ok().map(|relative| root.join(relative))
}

/// `game`, whose own save folder is `folder`, with its cloud save folder where the game started from
/// `root` keeps its saves: `linked` when the play tree links to it, else in the play tree itself. `None`
/// when that is `folder`.
fn with_saves_in(
    install: &Path,
    root: &Path,
    linked: Option<&Path>,
    folder: &Path,
    game: &InstalledGame,
) -> Option<InstalledGame> {
    let played = match linked {
        // The install may spell it in another case.
        Some(real) => (real != folder).then(|| real.to_path_buf())?,
        None => rebased(install, root, folder)?,
    };
    let mut view = game.clone();
    view.cloud_save_path = Some(played.display().to_string());
    Some(view)
}

/// [`Play::saves_view`] for a sync asked for outside a launch: `None` when the game keeps its saves in
/// its own folder, as one with no play tree does. An idle `tree` is brought up to date first, since a
/// save only it has would read as deleted; that may forget the last sync, so [`last_sync`] is asked after it.
pub async fn saves_view(account_id: &str, game: &InstalledGame, tree: Tree) -> Result<Option<InstalledGame>, String> {
    let Some(mods) = for_game(game).filter(|mods| mods.dir().exists()) else {
        return Ok(None);
    };
    let library = crate::core::library_for_account(account_id).map_err(|err| err.to_string())?;
    let located = Located::of(account_id, game).await;
    let (account, game) = (account_id.to_owned(), game.clone());
    tokio::task::spawn_blocking(move || saves_view_of(&mods, &library, &account, &game, &located, tree))
        .await
        .map_err(|err| format!("the play tree's preparation stopped: {err}"))?
        .map_err(|err| format!("the game's mods could not be applied: {err}"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tree {
    /// The caller holds the game ([`hold_saves`]) until it is done with the view.
    Idle,
    /// Its links may be open, so they stay as the launch left them.
    InUse,
}

fn saves_view_of(
    mods: &GameMods,
    library: &Library,
    account: &str,
    game: &InstalledGame,
    located: &Located,
    tree: Tree,
) -> decanter_mods::Result<Option<InstalledGame>> {
    let (Some(root), Some(saves)) = (mods.play_root(account)?, located.saves.as_deref()) else {
        return Ok(None);
    };
    if tree == Tree::Idle && saves.starts_with(mods.install()) {
        mods.prepare(account, located.installed(game, &|| forget_syncs(library, game)))?;
    }
    let linked = mods.linked_saves(account, saves)?;
    Ok(with_saves_in(mods.install(), &root, linked.as_deref(), saves, game))
}

/// What the Mods tab says and asks about the game's saves.
pub async fn save_state(account_id: &str, game: &InstalledGame) -> Result<SaveState, String> {
    let Some(mods) = for_game(game).filter(|mods| mods.dir().exists()) else {
        return Ok(SaveState::default());
    };
    let located = Located::of(account_id, game).await;
    let (account, game) = (account_id.to_owned(), game.clone());
    tokio::task::spawn_blocking(move || mods.save_state(&account, located.installed(&game, &|| Ok(()))))
        .await
        .map_err(|err| format!("comparing the saves stopped: {err}"))?
        .map_err(|err| err.to_string())
}

/// Goes on with one side of saves that differ; the folder the other side's went to comes back.
pub async fn choose_saves(account_id: &str, game: &InstalledGame, keep: KeepSaves) -> Result<Option<PathBuf>, Text> {
    let Some(mods) = for_game(game) else {
        return Ok(None);
    };
    let library = crate::core::library_for_account(account_id).map_err(|err| err.localized())?;
    let located = Located::of(account_id, game).await;
    let (account, game) = (account_id.to_owned(), game.clone());
    tokio::task::spawn_blocking(move || {
        let _claims = claim_sharing(&library, &game).map_err(|busy| busy.localized())?;
        let before_moving = || forget_syncs(&library, &game);
        let installed = located.installed(&game, &before_moving);
        let state = mods.save_state(&account, installed).map_err(Text::verbatim)?;
        // Before any save moves, so that a choice cut short is not synced unasked either.
        if !state.differs.is_empty() {
            forget_syncs(&library, &game).map_err(Text::verbatim)?;
        }
        mods.choose_saves(&account, installed, keep).map_err(Text::verbatim)
    })
    .await
    .map_err(Text::verbatim)?
}

/// Copies the saves the enabled mods ship into the game's save folder; `None` for a game with no mods.
pub async fn copy_saves(account_id: &str, game: &InstalledGame) -> Result<Option<CopiedSaves>, Text> {
    let Some(mods) = for_game(game) else {
        return Ok(None);
    };
    let library = crate::core::library_for_account(account_id).map_err(|err| err.localized())?;
    let located = Located::of(account_id, game).await;
    let (account, game) = (account_id.to_owned(), game.clone());
    tokio::task::spawn_blocking(move || {
        let _claims = claim_sharing(&library, &game).map_err(|busy| busy.localized())?;
        let staged = mods
            .stage_saves(&account, located.installed(&game, &|| forget_syncs(&library, &game)))
            .map_err(Text::verbatim)?;
        if !staged.is_empty() {
            forget_syncs(&library, &game).map_err(Text::verbatim)?;
        }
        staged.place().map(Some).map_err(Text::verbatim)
    })
    .await
    .map_err(Text::verbatim)?
}

/// Makes the next cloud saves sync of every account sharing `game`'s files compare as a first one,
/// which deletes nothing on either side and asks before replacing a save. Otherwise the mods' saves
/// in a folder a reinstall left empty would make the saves missing there read as deleted by the
/// player, and a mod's save, or the one another account chose, would go up over the player's.
fn forget_syncs(library: &Library, game: &InstalledGame) -> io::Result<()> {
    for mut other in sharing(library, game) {
        if other.cloud_save_last_sync.take().is_some() {
            library.write_manifest(&other)?;
            tracing::info!(account_id = %other.account_id, game_id = %other.game_id, "last cloud saves sync forgotten, the save folder is about to change");
        }
    }
    Ok(())
}

/// When the game's cloud saves last synced, as recorded now: a record read before its play tree was
/// brought up to date may name a sync [`forget_syncs`] has forgotten since. `None`, which deletes and
/// replaces nothing unasked, also when there is no record.
pub fn last_sync(account_id: &str, game_id: &str) -> Option<i64> {
    crate::core::installed_game(account_id, game_id).and_then(|game| game.cloud_save_last_sync)
}

/// The records of every account with `game`'s files, its own included.
fn sharing(library: &Library, game: &InstalledGame) -> Vec<InstalledGame> {
    let Some(files) = library.install_dir(&game.install_dir) else {
        return Vec::new();
    };
    let mut games = library.scan_all();
    games.retain(|other| {
        other.install_dir == game.install_dir
            && library
                .root_of(&other.account_id, &other.game_id)
                .is_some_and(|root| files.starts_with(root))
    });
    games
}

/// Claims `game` for every account with its files, since a session of any of them syncs the save folder
/// they share against what it was when that session started, whatever [`forget_syncs`] wrote since.
fn claim_sharing(library: &Library, game: &InstalledGame) -> Result<Vec<Claim>, Busy> {
    let mut owners = owners(library, game);
    owners.insert((game.account_id.clone(), game.game_id.clone()));
    claim_each(&owners)
}

/// [`claim_sharing`] for a caller that holds `game` itself already.
fn claim_others(library: &Library, game: &InstalledGame) -> Result<Vec<Claim>, Busy> {
    let mut owners = owners(library, game);
    owners.remove(&(game.account_id.clone(), game.game_id.clone()));
    claim_each(&owners)
}

/// By account and game id.
fn owners(library: &Library, game: &InstalledGame) -> BTreeSet<(String, String)> {
    sharing(library, game)
        .into_iter()
        .map(|other| (other.account_id, other.game_id))
        .collect()
}

fn claim_each(owners: &BTreeSet<(String, String)>) -> Result<Vec<Claim>, Busy> {
    owners
        .iter()
        .filter_map(|(account, id)| crate::running::claim(Game::pc(account, id)).transpose())
        .collect()
}

/// A game nothing else plays, syncs or copies saves into for as long as this is kept.
#[must_use = "the game's saves are only held until this is dropped"]
pub struct HeldSaves {
    game: InstalledGame,
    _claims: Vec<Claim>,
}

impl HeldSaves {
    /// Its record as it is while held: what a page read earlier may name a sync that
    /// [`forget_syncs`] has forgotten since.
    pub const fn game(&self) -> &InstalledGame {
        &self.game
    }
}

/// Holds the saves of a game for a sync asked for outside a launch, or says who has them.
pub async fn hold_saves(account_id: &str, game_id: &str) -> Result<HeldSaves, Text> {
    let library = crate::core::library_for_account(account_id).map_err(|err| err.localized())?;
    let (account, id) = (account_id.to_owned(), game_id.to_owned());
    tokio::task::spawn_blocking(move || {
        let read = || {
            crate::core::installed_game_in(&library, &account, &id)
                .ok_or_else(|| Text::new("messages.errors.not_installed"))
        };
        let claims = claim_sharing(&library, &read()?).map_err(|busy| busy.localized())?;
        // Again, since whoever held it until just now may have changed it.
        let game = read()?;
        Ok(HeldSaves { game, _claims: claims })
    })
    .await
    .map_err(Text::verbatim)?
}

impl Play {
    /// `path` inside the install, at the same place in the play tree.
    pub fn rebase(&self, path: &Path) -> Option<PathBuf> {
        rebased(&self.install, &self.prepared.root, path)
    }

    pub fn facts(&self) -> [(&'static str, String); 6] {
        let names = self
            .prepared
            .mods
            .iter()
            .map(|(id, name)| format!("{name} ({id})"))
            .collect::<Vec<_>>()
            .join(", ");
        let left_out = self
            .prepared
            .left_out
            .iter()
            .map(|(id, name)| format!("{name} ({id}), an update changed a game file it replaces"))
            .collect::<Vec<_>>()
            .join(", ");
        let left_out = if left_out.is_empty() {
            "none".to_owned()
        } else {
            left_out
        };
        let overrides = self
            .prepared
            .dll_overrides
            .iter()
            .map(|wanted| format!("{}={}", wanted.dll, wanted.mode))
            .collect::<Vec<_>>()
            .join(";");
        [
            ("mods", if names.is_empty() { "none".to_owned() } else { names }),
            ("play_root", self.prepared.root.display().to_string()),
            (
                "mod_dll_overrides",
                if overrides.is_empty() {
                    "none".to_owned()
                } else {
                    overrides
                },
            ),
            ("mods_left_out", left_out),
            ("saves", self.saves_fact()),
            (
                "mods_active",
                if self.prepared.is_active {
                    "yes"
                } else {
                    "no, switched off in the Mods tab"
                }
                .to_owned(),
            ),
        ]
    }

    fn saves_fact(&self) -> String {
        let place = match &self.prepared.saves {
            SaveFolder::Elsewhere => "outside the game's folder, or not known where".to_owned(),
            SaveFolder::Linked(folder) => format!("in {}", folder.display()),
            SaveFolder::InPlay(Unlinked::WholeInstall) => {
                "in the play folder, the game has them loose in its own".to_owned()
            }
            SaveFolder::InPlay(Unlinked::HoldsProgram) => "in the play folder, they are beside the program".to_owned(),
            SaveFolder::InPlay(Unlinked::Differs(files)) => format!(
                "in the play folder, {} differ from the game's folder, to be chosen in the Mods tab",
                files.len()
            ),
            SaveFolder::InPlay(Unlinked::Failed(reason)) => {
                format!("in the play folder, it could not be linked: {reason}")
            }
            _ => "in the play folder".to_owned(),
        };
        match self.prepared.left_out_of_saves.len() {
            0 => place,
            count => format!("{place}; {count} mod files that go there left out"),
        }
    }

    /// Whether the player has to choose between two versions of the saves.
    pub fn has_differing_saves(&self) -> bool {
        matches!(self.prepared.saves, SaveFolder::InPlay(Unlinked::Differs(_)))
    }

    /// The enabled mods' DLL overrides as `Launch::dll_overrides` takes them, after the launch's own
    /// so that a mod's proxy wins.
    pub fn dll_overrides(&self) -> impl Iterator<Item = (String, String)> + '_ {
        self.prepared
            .dll_overrides
            .iter()
            .map(|wanted| (wanted.dll.clone(), wanted.mode.as_str().to_owned()))
    }

    /// `game` with its cloud save folder where this launch keeps the saves: in the play tree, when it
    /// is inside the install and could not be linked. `None` when it is the game's own.
    pub fn saves_view(&self, game: &InstalledGame) -> Option<InstalledGame> {
        let linked = match &self.prepared.saves {
            SaveFolder::Linked(folder) => Some(folder.as_path()),
            _ => None,
        };
        with_saves_in(&self.install, &self.prepared.root, linked, self.saves.as_deref()?, game)
    }

    /// Shares the library with pressure-vessel's container when it is outside the folders shared
    /// by default, since a link whose target the container can't see is a missing file to the game.
    pub fn share_env(&self) -> Option<(String, String)> {
        let root = self.install.parent().and_then(Path::parent)?;
        let home = dirs::home_dir();
        let shared = SHARED_BY_DEFAULT
            .iter()
            .map(Path::new)
            .chain(home.as_deref())
            .any(|base| root.starts_with(base));
        if shared {
            return None;
        }
        let root = root.display().to_string();
        let value = match std::env::var(SHARE_VARIABLE) {
            Ok(existing) if !existing.is_empty() => format!("{existing}:{root}"),
            Ok(_) | Err(_) => root,
        };
        Some((SHARE_VARIABLE.to_owned(), value))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_epic_games_saves_beside_its_program_are_synced_in_the_play_tree() -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-epic-view-{}", std::process::id()));
        let (install, added) = (base.join("common/Game"), base.join("added"));
        std::fs::create_dir_all(install.join("bin"))?;
        std::fs::create_dir_all(install.join("Saves"))?;
        std::fs::create_dir_all(&added)?;
        std::fs::write(install.join("bin/game.exe"), b"game")?;
        std::fs::write(added.join("mod.txt"), b"mod")?;
        let library = decanter_core::Library::new(&base);
        let manifest = library.manifest_path("1", Storefront::EpicGames, "App").ok_or("ids")?;
        std::fs::create_dir_all(manifest.parent().ok_or("parent")?)?;
        std::fs::write(
            &manifest,
            r#""AppState" { "storefront" "STOREFRONT_EPIC_GAMES" "accountid" "1" "gameid" "App" "installdir" "Game" }"#,
        )?;
        let game = library
            .read_manifest("1", Storefront::EpicGames, "App")
            .ok_or("manifest")?;
        let mods = GameMods::new(&install, Store::Epic, "App")?;
        mods.import_folder(&added, "1", true)?;
        let folder = |saves: &str| {
            let located = Located {
                saves: Some(install.join(saves)),
                program: Some(install.join("bin/game.exe")),
            };
            let play = mods
                .prepare("1", located.installed(&game, &|| Ok(())))?
                .map(|prepared| Play {
                    install: install.clone(),
                    saves: located.saves.clone(),
                    prepared,
                });
            let launched = play.and_then(|play| play.saves_view(&game));
            let asked_for = saves_view_of(&mods, &library, "1", &game, &located, Tree::Idle)?;
            Ok::<_, decanter_mods::Error>([launched, asked_for].map(|view| view.and_then(|view| view.cloud_save_path)))
        };
        let (beside, linked) = (folder("bin")?, folder("Saves")?);
        let play = mods.play_root("1")?.ok_or("no play tree")?.join("bin");
        std::fs::remove_dir_all(&base)?;

        let expected = play.display().to_string();
        assert_eq!(beside, [Some(expected.clone()), Some(expected)]);
        assert_eq!(linked, [None, None]);
        Ok(())
    }

    #[test]
    fn copying_saves_forgets_the_last_sync_of_every_account_with_the_install() -> Result<(), Box<dyn std::error::Error>>
    {
        let base = std::env::temp_dir().join(format!("decanter-forgotten-syncs-{}", std::process::id()));
        let library = Library::new(&base);
        std::fs::create_dir_all(library.common().join("Game"))?;
        std::fs::create_dir_all(library.common().join("Other"))?;
        let accounts = [("1", "2", "Game"), ("9", "2", "Game"), ("1", "3", "Other")];
        for (account, id, folder) in accounts {
            let manifest = library.manifest_path(account, Storefront::Gog, id).ok_or("ids")?;
            std::fs::create_dir_all(manifest.parent().ok_or("parent")?)?;
            std::fs::write(
                &manifest,
                format!(
                    r#""AppState" {{ "storefront" "STOREFRONT_GOG" "accountid" "{account}" "gameid" "{id}"
                        "installdir" "{folder}" "buildid" "A" "CloudSavePath" "/saves" "CloudSaveLastSync" "100" }}"#
                ),
            )?;
        }
        let read = |account, id| library.read_manifest(account, Storefront::Gog, id);
        let before = read("1", "2").ok_or("manifest")?;
        forget_syncs(&library, &before)?;
        let after = accounts.map(|(account, id, _)| read(account, id));
        std::fs::remove_dir_all(&base)?;

        assert_eq!(before.cloud_save_last_sync, Some(100));
        let syncs = after
            .iter()
            .map(|game| game.as_ref().map(|game| game.cloud_save_last_sync));
        assert!(syncs.eq([Some(None), Some(None), Some(Some(100))]));
        assert!(
            after
                .iter()
                .flatten()
                .all(|game| game.cloud_save_path.as_deref() == Some("/saves"))
        );
        Ok(())
    }

    #[test]
    fn copying_saves_waits_for_every_account_with_the_install() -> Result<(), Box<dyn std::error::Error>> {
        let name = "mods::tests::copying_saves_waits_for_every_account_with_the_install";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let library = Library::new(&base);
        for (account, id, folder) in [("1", "2", "Game"), ("9", "2", "Game"), ("1", "3", "Other")] {
            std::fs::create_dir_all(library.common().join(folder))?;
            let manifest = library.manifest_path(account, Storefront::Gog, id).ok_or("ids")?;
            std::fs::create_dir_all(manifest.parent().ok_or("parent")?)?;
            std::fs::write(
                &manifest,
                format!(
                    r#""AppState" {{ "storefront" "STOREFRONT_GOG" "accountid" "{account}" "gameid" "{id}"
                        "installdir" "{folder}" "buildid" "A" }}"#
                ),
            )?;
        }
        let game = library.read_manifest("1", Storefront::Gog, "2").ok_or("manifest")?;
        let unrelated = crate::running::claim(Game::pc("1", "3"))?;
        for account in ["1", "9"] {
            let session = crate::running::claim(Game::pc(account, "2"))?;
            assert!(claim_sharing(&library, &game).is_err());
            drop(session);
        }
        assert_eq!(claim_sharing(&library, &game)?.len(), 2);
        drop(unrelated);
        Ok(())
    }

    #[tokio::test]
    async fn choosing_saves_waits_for_every_account_with_the_install() -> Result<(), Box<dyn std::error::Error>> {
        let name = "mods::tests::choosing_saves_waits_for_every_account_with_the_install";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let library = Library::new(&base);
        for account in ["1", "9"] {
            crate::own_library::install(&library, Storefront::Gog, account, "2", "")?;
        }
        let game = library.read_manifest("1", Storefront::Gog, "2").ok_or("manifest")?;
        for account in ["1", "9"] {
            let session = crate::running::claim(Game::pc(account, "2"))?;
            let chosen = choose_saves("1", &game, KeepSaves::Install).await;
            assert_eq!(chosen, Err(Text::new("common.game_busy")), "{account}");
            drop(session);
        }
        assert_eq!(choose_saves("1", &game, KeepSaves::Install).await, Ok(None));
        Ok(())
    }

    #[tokio::test]
    async fn choosing_saves_makes_every_account_with_the_install_ask_before_syncing()
    -> Result<(), Box<dyn std::error::Error>> {
        let name = "mods::tests::choosing_saves_makes_every_account_with_the_install_ask_before_syncing";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let library = Library::new(&base);
        let (saves, added) = (library.common().join("Game/Saves"), base.join("added"));
        let extra = format!(r#""CloudSavePath" "{}" "CloudSaveLastSync" "100""#, saves.display());
        for account in ["1", "9"] {
            crate::own_library::install(&library, Storefront::Gog, account, "2", &extra)?;
        }
        std::fs::create_dir_all(&saves)?;
        std::fs::create_dir_all(&added)?;
        std::fs::write(saves.join("slot.sav"), b"install")?;
        std::fs::write(added.join("mod.txt"), b"mod")?;
        let game = library.read_manifest("1", Storefront::Gog, "2").ok_or("manifest")?;
        let mods = for_game(&game).ok_or("no mods folder")?;
        mods.import_folder(&added, "1", true)?;
        // As a decanter that did not link the save folder left it.
        let unknown = Located {
            saves: None,
            program: None,
        };
        let play = mods
            .prepare("1", unknown.installed(&game, &|| Ok(())))?
            .ok_or("no play tree")?
            .root;
        let played = play.join("Saves/slot.sav");
        // A link to the install's until the game replaces it.
        std::fs::remove_file(&played)?;
        std::fs::write(&played, b"played")?;
        let syncs = || {
            ["1", "9"].map(|account| {
                library
                    .read_manifest(account, Storefront::Gog, "2")
                    .and_then(|game| game.cloud_save_last_sync)
            })
        };

        assert_eq!(syncs(), [Some(100); 2]);
        let kept = choose_saves("1", &game, KeepSaves::Played)
            .await
            .map_err(|err| err.to_string())?;
        assert!(kept.is_some());
        assert_eq!(std::fs::read(saves.join("slot.sav"))?, b"played");
        assert_eq!(syncs(), [None; 2]);

        // With nothing left to choose, a sync since then still counts.
        for account in ["1", "9"] {
            crate::core::record_cloud_save_sync(account, "2", 200)?;
        }
        assert_eq!(choose_saves("1", &game, KeepSaves::Played).await, Ok(None));
        assert_eq!(syncs(), [Some(200); 2]);
        Ok(())
    }

    /// Accounts `1` and `9` with one install whose last sync was at 100, and `new.sav` only in the play
    /// tree of `1`, as a decanter that did not link the save folder left it.
    fn with_a_save_to_move(base: &Path) -> Result<(Library, PathBuf, InstalledGame), Box<dyn std::error::Error>> {
        let library = Library::new(base);
        let (saves, added) = (library.common().join("Game/Saves"), base.join("added"));
        let extra = format!(r#""CloudSavePath" "{}" "CloudSaveLastSync" "100""#, saves.display());
        for account in ["1", "9"] {
            crate::own_library::install(&library, Storefront::Gog, account, OFFLINE, &extra)?;
        }
        std::fs::create_dir_all(&saves)?;
        std::fs::create_dir_all(&added)?;
        std::fs::write(saves.join("before.sav"), b"save")?;
        std::fs::write(added.join("mod.txt"), b"mod")?;
        let game = library.read_manifest("1", Storefront::Gog, OFFLINE).ok_or("manifest")?;
        let mods = for_game(&game).ok_or("no mods folder")?;
        mods.import_folder(&added, "1", true)?;
        let unknown = Located {
            saves: None,
            program: None,
        };
        let play = mods
            .prepare("1", unknown.installed(&game, &|| Ok(())))?
            .ok_or("no play tree")?
            .root;
        std::fs::write(play.join("Saves/new.sav"), b"save")?;
        Ok((library, saves, game))
    }

    /// GOG's ids are numbers, so a sync of this one ends before it asks GOG anything.
    const OFFLINE: &str = "offline";

    #[tokio::test]
    async fn a_launch_that_moves_saves_makes_every_account_ask_before_syncing() -> Result<(), Box<dyn std::error::Error>>
    {
        let name = "mods::tests::a_launch_that_moves_saves_makes_every_account_ask_before_syncing";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let (_, saves, game) = with_a_save_to_move(&base)?;
        let syncs = || ["1", "9"].map(|account| last_sync(account, OFFLINE));
        let _launching = crate::running::claim(Game::pc("1", OFFLINE))?;

        assert_eq!(syncs(), [Some(100); 2]);
        assert!(prepare("1", &game).await?.is_some());
        assert!(saves.join("new.sav").is_file());
        assert_eq!(syncs(), [None; 2]);
        // The launch goes on with the record it read before that.
        assert_eq!(game.cloud_save_last_sync, Some(100));
        assert_eq!(
            crate::launch::sync_cloud_saves_before_launch("1", &game, None).await,
            None
        );
        assert!(crate::running::claim(Game::pc("9", OFFLINE)).is_ok());

        // With nothing left to move, a launch forgets no sync.
        for account in ["1", "9"] {
            crate::core::record_cloud_save_sync(account, OFFLINE, 200)?;
        }
        assert!(prepare("1", &game).await?.is_some());
        assert_eq!(syncs(), [Some(200); 2]);
        assert_eq!(
            crate::launch::sync_cloud_saves_before_launch("1", &game, None).await,
            Some(200)
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_launch_moves_no_save_while_another_account_is_in_a_session() -> Result<(), Box<dyn std::error::Error>> {
        let name = "mods::tests::a_launch_moves_no_save_while_another_account_is_in_a_session";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let (_, saves, game) = with_a_save_to_move(&base)?;
        let _launching = crate::running::claim(Game::pc("1", OFFLINE))?;
        let session = crate::running::claim(Game::pc("9", OFFLINE))?;

        let play = prepare("1", &game).await?.ok_or("no play tree")?;
        let view = play.saves_view(&game).and_then(|view| view.cloud_save_path);
        assert!(view.is_some_and(|played| Path::new(&played).join("new.sav").is_file()));
        assert!(!saves.join("new.sav").exists());
        assert_eq!(["1", "9"].map(|account| last_sync(account, OFFLINE)), [Some(100); 2]);

        drop(session);
        assert!(prepare("1", &game).await?.is_some());
        assert!(saves.join("new.sav").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn saves_moved_outside_a_launch_forget_the_last_sync_too() -> Result<(), Box<dyn std::error::Error>> {
        let name = "mods::tests::saves_moved_outside_a_launch_forget_the_last_sync_too";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        for way in ["sync", "choose", "copy"] {
            let (_, saves, game) = with_a_save_to_move(&base)?;
            match way {
                "sync" => drop(saves_view("1", &game, Tree::Idle).await?),
                "choose" => drop(
                    choose_saves("1", &game, KeepSaves::Played)
                        .await
                        .map_err(|err| err.to_string())?,
                ),
                _ => drop(copy_saves("1", &game).await.map_err(|err| err.to_string())?),
            }
            assert!(saves.join("new.sav").is_file(), "{way}");
            assert_eq!(
                ["1", "9"].map(|account| last_sync(account, OFFLINE)),
                [None; 2],
                "{way}"
            );
            for_game(&game).ok_or("no mods folder")?.remove_all()?;
            std::fs::remove_dir_all(saves)?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn held_saves_are_everyones_and_as_recorded_now() -> Result<(), Box<dyn std::error::Error>> {
        let name = "mods::tests::held_saves_are_everyones_and_as_recorded_now";
        let Some(base) = crate::own_library::enter(name)? else {
            return Ok(());
        };
        let library = Library::new(&base);
        for account in ["1", "9"] {
            crate::own_library::install(&library, Storefront::Gog, account, "2", r#""CloudSaveLastSync" "100""#)?;
        }
        let shown = library.read_manifest("1", Storefront::Gog, "2").ok_or("manifest")?;
        assert_eq!(shown.cloud_save_last_sync, Some(100));
        forget_syncs(&library, &shown)?;

        let held = hold_saves("1", "2").await.map_err(|err| err.to_string())?;
        assert_eq!(held.game().cloud_save_last_sync, None);
        for account in ["1", "9"] {
            assert!(crate::running::claim(Game::pc(account, "2")).is_err(), "{account}");
        }
        assert!(copy_saves("9", &shown).await.is_err());
        drop(held);
        assert_eq!(claim_sharing(&library, &shown)?.len(), 2);
        Ok(())
    }

    #[test]
    fn saves_are_synced_where_the_modded_game_keeps_them() -> Result<(), Box<dyn std::error::Error>> {
        let base = std::env::temp_dir().join(format!("decanter-played-saves-{}", std::process::id()));
        let (install, added) = (base.join("common/Game"), base.join("added"));
        let saves = install.join("Saves");
        std::fs::create_dir_all(&saves)?;
        std::fs::create_dir_all(&added)?;
        std::fs::write(install.join("game.exe"), b"game")?;
        std::fs::write(saves.join("before.sav"), b"save")?;
        std::fs::write(added.join("mod.txt"), b"mod")?;
        let library = decanter_core::Library::new(&base);
        let manifest = library.manifest_path("1", Storefront::Gog, "2").ok_or("ids")?;
        std::fs::create_dir_all(manifest.parent().ok_or("parent")?)?;
        std::fs::write(
            &manifest,
            format!(
                r#""AppState" {{ "storefront" "STOREFRONT_GOG" "accountid" "1" "gameid" "2" "installdir" "Game"
                    "buildid" "A" "CloudSavePath" "{}" }}"#,
                saves.display()
            ),
        )?;
        let game = library.read_manifest("1", Storefront::Gog, "2").ok_or("manifest")?;
        let mods = GameMods::new(&install, Store::Gog, "2")?;
        let located = Located {
            saves: Some(saves.clone()),
            program: None,
        };
        let unknown = Located {
            saves: None,
            program: None,
        };
        let folder = |tree| {
            saves_view_of(&mods, &library, "1", &game, &located, tree)
                .map(|view| view.and_then(|view| view.cloud_save_path).map(PathBuf::from))
        };

        let unmodded = folder(Tree::Idle)?;
        mods.import_folder(&added, "1", true)?;
        let not_played_yet = folder(Tree::Idle)?;
        // As a decanter that did not link the save folder left it.
        let played = mods
            .prepare("1", unknown.installed(&game, &|| Ok(())))?
            .ok_or("no play tree")?
            .root
            .join("Saves");
        std::fs::write(played.join("new.sav"), b"save")?;
        std::fs::write(saves.join("restored.sav"), b"save")?;
        let running = folder(Tree::InUse)?;
        let is_untouched = !played.join("restored.sav").exists() && !saves.join("new.sav").exists();
        let idle = folder(Tree::Idle)?;
        let linked_running = folder(Tree::InUse)?;
        let found = ["before.sav", "new.sav", "restored.sav"].map(|name| saves.join(name).is_file());
        std::fs::remove_dir_all(&base)?;

        assert_eq!(unmodded, None);
        assert_eq!(not_played_yet, None);
        assert_eq!(running.as_ref(), Some(&played));
        assert!(is_untouched);
        // The folder the game names, which the play tree links to by now.
        assert_eq!(idle, None);
        assert_eq!(linked_running, None);
        assert_eq!(found, [true; 3]);
        Ok(())
    }
}
