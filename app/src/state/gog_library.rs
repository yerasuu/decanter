//! Keeps one library fetch loop alive per GOG account in the active
//! profile, owned by the app instead of by the library view — so leaving
//! and coming back to Biblioteca doesn't throw the fetched library away,
//! and switching profiles swaps every account's loop at once.
//!
//! Seeds from the local cache on startup and paints it straight away when
//! every wanted account has synced before — a GOG account decanter already
//! knows shouldn't have to wait on a network round trip just to open. The
//! library view only falls back to a loading screen for an account with
//! nothing cached yet (a fresh login), since there truly is nothing else
//! to show. Either way the refresh that follows folds in over what's
//! already on screen rather than wiping it first.
//!
//! Each loop makes two passes, for the reason `decanter_gog::library`
//! documents: the owned list takes seconds, the catalog metadata takes a
//! minute. There's no server pushing updates, so it re-fetches on an
//! interval — the only thing that changes between fetches is ownership
//! (rare) and local install state (which install and uninstall refresh
//! themselves). A later cycle never re-enters "loading": `state` only ever
//! moves forward.

use decanter_runtime::artwork::https_link;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use decanter_core::{Game, InstallState};
use decanter_gog::{Batch, GogMod, LibraryEntry};
use gpui::{AsyncApp, Context, Entity, Task, WeakEntity};

use super::Session;
use super::cache::{has_synced_before, load_cached_games, save_entries};

#[cfg(target_os = "linux")]
mod amazon;
mod epic;

pub(crate) use epic::region as epic_region;
pub use epic::{EpicPhase, EpicStatus};

/// Raised by `main` once GPUI has returned and before the tokio runtime is
/// dropped. Each loop drives its own `block_on` on a blocking-pool thread,
/// and dropping the runtime waits for those threads — so they have to be
/// told to end first, or the next timer they poll panics on a runtime
/// that's already shutting down.
static SHUTDOWN: std::sync::LazyLock<tokio::sync::watch::Sender<bool>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::Sender::new(false));

/// The blocking-pool threads the fetch loops drive themselves on, so quitting can wait for them.
static LOOPS: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>> = std::sync::Mutex::new(Vec::new());

/// Longest a quit waits for the loops to notice the shutdown and return.
const LOOPS_STOP_WAIT: Duration = Duration::from_secs(5);

/// Stops the fetch loops and waits for them to return. Dropping `runtime` first would shut its
/// time driver down under a loop still being polled on a blocking thread, which panics.
pub fn shut_down_fetch_loops(runtime: &tokio::runtime::Runtime) {
    SHUTDOWN.send_replace(true);
    let loops = std::mem::take(&mut *LOOPS.lock().unwrap_or_else(std::sync::PoisonError::into_inner));
    runtime.block_on(async {
        for handle in loops {
            if tokio::time::timeout(LOOPS_STOP_WAIT, handle).await.is_err() {
                tracing::warn!("a fetch loop did not stop in time on quit");
            }
        }
    });
}

/// Long enough that a full re-resolve never overlaps itself in practice.
const REFRESH_INTERVAL: Duration = Duration::from_mins(15);

/// How often every owned game's catalog data is looked up again, rather
/// than only the ones a cycle hasn't seen before.
const FULL_ENRICH_INTERVAL: Duration = Duration::from_hours(24);

/// Whether this game is installed, from this account's appmanifest. The
/// one part of a `Game` that isn't catalog data, and the only part that
/// changes without a trip to GOG.
pub(crate) fn local_install_state(account_id: &str, product_id: &str) -> Option<InstallState> {
    install_state_of(crate::core::installed_game(account_id, product_id))
}

/// [`local_install_state`] for a pass over many games: `library` is resolved once by the caller
/// (`None` when it is unavailable, which reads as nothing installed).
pub(crate) fn local_install_state_in(
    library: Option<&decanter_core::Library>,
    account_id: &str,
    product_id: &str,
) -> Option<InstallState> {
    install_state_of(library.and_then(|library| crate::core::installed_game_in(library, account_id, product_id)))
}

fn install_state_of(installed: Option<decanter_core::InstalledGame>) -> Option<InstallState> {
    let installed = installed?;
    Some(InstallState {
        installed: true,
        installed_version: Some(installed.build_id),
        install_size_bytes: installed.size_on_disk,
        ..Default::default()
    })
}

/// GOG's mods catalog as the Mods list shows it. Nothing else waits on it:
/// while it is anything but `Ready`, no game is marked as a mod.
#[derive(Clone, PartialEq, Eq)]
pub enum ModsState {
    Loading,
    Unavailable,
    Ready(Vec<GogMod>),
}

#[derive(Clone, PartialEq, Eq)]
pub enum LibraryState {
    Idle,
    Loading,
    Loaded,
}

pub struct GogLibrary {
    /// Every account's games, merged and deduped — see [`merge`]. What the
    /// Biblioteca view reads.
    pub(crate) games: Vec<LibraryEntry>,
    /// Bumped on every change to `games`, so views can cache what they
    /// derive from it instead of re-deriving on every render.
    pub(crate) revision: u64,
    pub(crate) state: LibraryState,
    /// "N of M enriched" while pass two runs, `None` otherwise — a rough
    /// progress hint for [`LibraryState::Loading`], not tracked per
    /// account. With more than one GOG account loading at once this just
    /// reflects whichever wrote most recently, the same simplification
    /// `state` itself already makes.
    pub(crate) enrich_progress: Option<(usize, usize)>,
    /// Library folders whose disk isn't plugged in, as of the last look:
    /// their games read as not installed, which the view warns about.
    pub(crate) offline_folders: Vec<std::path::PathBuf>,
    pub(crate) mods: ModsState,
    /// The ids in `mods`, what [`merge`] marks owned games by.
    mod_ids: HashSet<String>,
    profile: Option<String>,
    /// The active profile's GOG accounts, oldest first — the merge order.
    wanted: Vec<String>,
    /// One raw, unmerged list per account — the merge input, and what
    /// [`GogLibrary::refresh_install_state`] patches before re-merging.
    by_account: HashMap<String, Vec<LibraryEntry>>,
    /// One fetch loop per account. Dropping a task cancels it.
    tasks: HashMap<String, Task<()>>,
    /// The profile's external games (see `crate::external`), read from
    /// their manifests and appended after every account's GOG games.
    external: Vec<LibraryEntry>,
    /// Accounts whose session GOG closed, so the renewal window opens once
    /// per closing rather than on every failed listing after it — renewed
    /// or put off with "Más tarde" alike. Cleared once a listing works again.
    closed_sessions: HashSet<String>,
    /// Every Amazon account's games, merged and deduped, shown after the GOG ones. Empty where
    /// Amazon Games is not supported.
    amazon: Vec<LibraryEntry>,
    amazon_wanted: Vec<String>,
    amazon_by_account: HashMap<String, Vec<LibraryEntry>>,
    amazon_tasks: HashMap<String, Task<()>>,
    /// Every Epic account's games, merged and deduped, shown after the Amazon ones.
    epic: Vec<LibraryEntry>,
    epic_wanted: Vec<String>,
    epic_by_account: HashMap<String, Vec<LibraryEntry>>,
    epic_tasks: HashMap<String, Task<()>>,
    epic_status: HashMap<String, EpicStatus>,
}

impl GogLibrary {
    pub fn new(session: &Entity<Session>, cx: &mut Context<Self>) -> Self {
        cx.observe(session, |this, session, cx| {
            let profile = session.read(cx).active_profile.clone();
            if profile != this.profile {
                this.profile = profile;
                this.reconcile(cx);
            }
        })
        .detach();
        let mut this = Self {
            games: Vec::new(),
            revision: 0,
            state: LibraryState::Idle,
            enrich_progress: None,
            offline_folders: Vec::new(),
            mods: ModsState::Loading,
            mod_ids: HashSet::new(),
            profile: session.read(cx).active_profile.clone(),
            wanted: Vec::new(),
            by_account: HashMap::new(),
            tasks: HashMap::new(),
            external: Vec::new(),
            closed_sessions: HashSet::new(),
            amazon: Vec::new(),
            amazon_wanted: Vec::new(),
            amazon_by_account: HashMap::new(),
            amazon_tasks: HashMap::new(),
            epic: Vec::new(),
            epic_wanted: Vec::new(),
            epic_by_account: HashMap::new(),
            epic_tasks: HashMap::new(),
            epic_status: HashMap::new(),
        };
        this.reconcile(cx);
        cx.spawn(async move |this, cx| watch_library_folders(this, cx).await)
            .detach();
        cx.spawn(async move |this, cx| watch_mods(this, cx).await).detach();
        this
    }

    /// Re-resolves the profile's accounts and starts a loop for any that
    /// doesn't have one yet — for when something we did (signing in or
    /// out) means the set of accounts just changed.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        tracing::debug!("gog library refresh requested");
        self.reconcile(cx);
    }

    /// A renewed session: its loop starts over at once instead of waiting out
    /// the interval after the listing that failed.
    pub fn session_renewed(&mut self, account_id: &str, cx: &mut Context<Self>) {
        self.closed_sessions.remove(account_id);
        if self.tasks.remove(account_id).is_some() {
            tracing::debug!(account_id, "restarting gog library fetch loop after session renewal");
        }
        self.refresh(cx);
    }

    fn session_closed(&mut self, account_id: &str, cx: &mut Context<Self>) {
        if !self.closed_sessions.insert(account_id.to_owned()) {
            tracing::debug!(account_id, "gog session still closed, renewal already offered");
            return;
        }
        let account = self
            .profile
            .as_deref()
            .and_then(|profile_id| crate::core::db().ok().map(|db| (db, profile_id)))
            .and_then(|(db, profile_id)| {
                db.accounts_in_profile(profile_id)
                    .inspect_err(|err| tracing::warn!(profile_id, %err, "could not list accounts for session renewal"))
                    .ok()
            })
            .and_then(|accounts| {
                accounts
                    .into_iter()
                    .find(|account| account.id == account_id && account.storefront == decanter_core::Storefront::Gog)
            });
        let Some(account) = account else {
            tracing::warn!(account_id, "gog session closed for an account no longer in the profile");
            return;
        };
        tracing::info!(account_id, "gog session closed, offering renewal");
        cx.defer(move |cx| {
            crate::views::session_renewal::open(account, false, cx).detach();
        });
    }

    /// Re-reads one game's local install state after an install or
    /// uninstall.
    ///
    /// Not a full [`refresh`](Self::refresh): that re-resolves every owned
    /// game's catalog data over the network and takes tens of seconds,
    /// while the only thing that changed is a local record. Without this
    /// the game keeps showing its pre-install state until the next
    /// scheduled fetch.
    pub fn refresh_install_state(&mut self, account_id: &str, product_id: &str, cx: &mut Context<Self>) {
        let install_state = local_install_state(account_id, product_id);
        tracing::debug!(
            account_id,
            product_id,
            installed = install_state.is_some(),
            "refreshing local install state for one game"
        );
        if let Some(account_games) = self.by_account.get_mut(account_id) {
            if let Some(entry) = account_games.iter_mut().find(|entry| entry.game.id == product_id) {
                entry.game.install_state = install_state;
            }
        } else if !self.refresh_amazon_install_state(account_id, product_id)
            && !self.refresh_epic_install_state(account_id, product_id)
        {
            tracing::warn!(
                account_id,
                product_id,
                "no active fetch loop for this account, install state not refreshed"
            );
            return;
        }
        self.games = merge(
            &self.by_account,
            &self.wanted,
            &self.amazon,
            &self.epic,
            &self.external,
            &self.mod_ids,
        );
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
    }

    /// Re-reads the profile's external games after one was added, edited
    /// or removed — nothing about them needs the network.
    pub fn refresh_external(&mut self, cx: &mut Context<Self>) {
        self.external = self.profile.as_deref().map(external_entries).unwrap_or_default();
        self.games = merge(
            &self.by_account,
            &self.wanted,
            &self.amazon,
            &self.epic,
            &self.external,
            &self.mod_ids,
        );
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
    }

    /// Re-reads every game's local install state, for when the set of
    /// library folders changed: a folder added can bring installed games
    /// with it, one removed takes them away.
    pub fn refresh_all_install_state(&mut self, cx: &mut Context<Self>) {
        self.offline_folders = self
            .profile
            .as_deref()
            .map(crate::core::offline_library_folders)
            .unwrap_or_default();
        for (account_id, games) in &mut self.by_account {
            let library = crate::core::library_for_account(account_id).ok();
            for entry in games.iter_mut() {
                entry.game.install_state = local_install_state_in(library.as_ref(), account_id, &entry.game.id);
            }
        }
        self.refresh_all_amazon_install_state();
        self.refresh_all_epic_install_state();
        self.refresh_external(cx);
    }

    /// Cancels this account's fetch loop and drops its games right away —
    /// call this from a logout, don't wait for the next reconcile.
    ///
    /// A logged-out account keeps the same id if it's ever logged back in
    /// (GOG hands back the same `user_id`), so a loop left running past
    /// logout would survive a same-session re-login too: reconciling only
    /// cancels a loop whose account dropped out of `wanted`, and after a
    /// fresh login the account is back in `wanted`, so the stale loop reads
    /// as "still correctly running" and keeps serving the old session.
    pub fn forget_account(&mut self, account_id: &str, cx: &mut Context<Self>) {
        if self.tasks.remove(account_id).is_some() {
            tracing::debug!(account_id, "cancelling gog library fetch loop on logout");
        }
        self.by_account.remove(account_id);
        self.closed_sessions.remove(account_id);
        self.wanted.retain(|wanted| wanted != account_id);
        self.games = merge(
            &self.by_account,
            &self.wanted,
            &self.amazon,
            &self.epic,
            &self.external,
            &self.mod_ids,
        );
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
    }

    fn reconcile(&mut self, cx: &mut Context<Self>) {
        let wanted: Vec<String> = self
            .profile
            .as_deref()
            .and_then(|profile_id| crate::core::db().ok().map(|db| (db, profile_id)))
            .map(|(db, profile_id)| {
                db.accounts_in_profile(profile_id)
                    .inspect_err(|err| {
                        tracing::warn!(profile_id, %err, "could not list accounts for profile, treating as none");
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|account| account.storefront == decanter_core::Storefront::Gog)
                    .map(|account| account.id)
                    .collect()
            })
            .unwrap_or_default();
        tracing::debug!(accounts = ?wanted, "resolved gog accounts for active profile");

        // Stops and drops whatever isn't wanted any more — a logged-out
        // account, or one that moved to another profile.
        self.tasks.retain(|account_id, _| {
            let keep = wanted.contains(account_id);
            if !keep {
                tracing::debug!(
                    account_id,
                    "cancelling gog library fetch loop, account no longer wanted"
                );
            }
            keep
        });
        self.by_account.retain(|account_id, _| wanted.contains(account_id));
        self.wanted = wanted;
        self.offline_folders = self
            .profile
            .as_deref()
            .map(crate::core::offline_library_folders)
            .unwrap_or_default();
        self.external = self.profile.as_deref().map(external_entries).unwrap_or_default();

        self.reconcile_amazon(cx);
        self.reconcile_epic(cx);

        if self.wanted.is_empty() {
            self.games = merge(
                &self.by_account,
                &self.wanted,
                &self.amazon,
                &self.epic,
                &self.external,
                &self.mod_ids,
            );
            self.revision = self.revision.wrapping_add(1);
            self.state = if self.amazon_wanted.is_empty() && self.epic_wanted.is_empty() {
                LibraryState::Idle
            } else {
                LibraryState::Loaded
            };
            self.enrich_progress = None;
            cx.notify();
            return;
        }
        // Only a genuinely empty cache (a fresh login, nothing synced yet
        // for that account) has to wait behind the loading screen, and only
        // while its loop's first cycle runs: an account whose first listing
        // failed stays unsynced, and a later refresh() mustn't put it back
        // behind the splash until a cycle that may be a whole interval away.
        // The loop moves a fresh account to `Loaded` itself once its first
        // cycle ends.
        let starting_unseeded = self
            .wanted
            .iter()
            .any(|id| !self.tasks.contains_key(id) && !has_synced_before(id));
        let still_loading = self.state == LibraryState::Loading && !self.wanted.iter().all(|id| has_synced_before(id));
        self.state = if starting_unseeded || still_loading {
            LibraryState::Loading
        } else {
            LibraryState::Loaded
        };

        for account_id in self.wanted.clone() {
            if self.tasks.contains_key(&account_id) {
                continue;
            }
            tracing::debug!(account_id, "starting gog library fetch loop");
            self.by_account
                .insert(account_id.clone(), load_cached_games(&account_id));
            let task = cx.spawn({
                let account_id = account_id.clone();
                async move |this, cx| watch_games(account_id, this, cx).await
            });
            self.tasks.insert(account_id, task);
        }
        self.games = merge(
            &self.by_account,
            &self.wanted,
            &self.amazon,
            &self.epic,
            &self.external,
            &self.mod_ids,
        );
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
    }

    fn set_mods(&mut self, mods: Option<Vec<GogMod>>, cx: &mut Context<Self>) {
        let mods = mods.map_or(ModsState::Unavailable, ModsState::Ready);
        if mods == self.mods {
            return;
        }
        self.mod_ids = match &mods {
            ModsState::Ready(list) => list.iter().map(|product| product.id.clone()).collect(),
            ModsState::Loading | ModsState::Unavailable => HashSet::new(),
        };
        self.mods = mods;
        self.games = merge(
            &self.by_account,
            &self.wanted,
            &self.amazon,
            &self.epic,
            &self.external,
            &self.mod_ids,
        );
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
    }

    /// Replaces one account's raw list and re-merges. `false` once the
    /// account is gone (logged out mid-fetch), so the loop can stop writing.
    fn store(&mut self, account_id: &str, shown: Vec<LibraryEntry>, cx: &mut Context<Self>) -> bool {
        let Some(account_games) = self.by_account.get_mut(account_id) else {
            return false;
        };
        *account_games = shown;
        self.games = merge(
            &self.by_account,
            &self.wanted,
            &self.amazon,
            &self.epic,
            &self.external,
            &self.mod_ids,
        );
        self.revision = self.revision.wrapping_add(1);
        cx.notify();
        true
    }
}

#[cfg(not(target_os = "linux"))]
impl GogLibrary {
    fn reconcile_amazon(&mut self, _cx: &Context<Self>) {}

    const fn refresh_amazon_install_state(&mut self, _account_id: &str, _product_id: &str) -> bool {
        false
    }

    const fn refresh_all_amazon_install_state(&mut self) {}
}

/// The library `profile_id` shows, as its last listings left it on disk, for what decides about a
/// game where no window keeps one (`decanter launch`).
pub(crate) fn cached_library(profile_id: &str) -> Vec<LibraryEntry> {
    let accounts = crate::core::db()
        .ok()
        .and_then(|db| {
            db.accounts_in_profile(profile_id)
                .inspect_err(|err| tracing::warn!(profile_id, %err, "could not list accounts for the cached library"))
                .ok()
        })
        .unwrap_or_default();
    let cached = |storefront| {
        let order: Vec<String> = accounts
            .iter()
            .filter(|account| account.storefront == storefront)
            .map(|account| account.id.clone())
            .collect();
        let by_account = order
            .iter()
            .map(|account_id| (account_id.clone(), load_cached_games(account_id)))
            .collect::<HashMap<_, _>>();
        (order, by_account)
    };
    let one_copy = |storefront| {
        let (order, by_account) = cached(storefront);
        one_copy_each(&order, &by_account)
    };
    let (order, by_account) = cached(decanter_core::Storefront::Gog);
    merge(
        &by_account,
        &order,
        &one_copy(decanter_core::Storefront::AmazonGames),
        &one_copy(decanter_core::Storefront::EpicGames),
        &external_entries(profile_id),
        &decanter_gog::cached_mod_ids(),
    )
}

fn external_entries(profile_id: &str) -> Vec<LibraryEntry> {
    crate::external::list(profile_id)
        .iter()
        .map(crate::external::entry)
        .chain(crate::external::steam::entries::rows(profile_id))
        .collect()
}

/// How often library folders are checked for a disk that came or went.
const FOLDER_CHECK_INTERVAL: Duration = Duration::from_secs(30);

/// Notices a library folder's disk being plugged in or pulled out, and
/// re-reads what's installed when one is — nothing announces it, and a
/// game on it should show as installed again without a restart.
async fn watch_library_folders(this: WeakEntity<GogLibrary>, cx: &mut AsyncApp) {
    loop {
        cx.background_executor().timer(FOLDER_CHECK_INTERVAL).await;
        let Ok(profile) = this.read_with(cx, |library, _| library.profile.clone()) else {
            return;
        };
        let Some(profile) = profile else {
            continue;
        };
        let offline = cx
            .background_executor()
            .spawn(async move { crate::core::offline_library_folders(&profile) })
            .await;
        let alive = this.update(cx, |library, cx| {
            if library.offline_folders != offline {
                tracing::info!(offline = ?offline, "a library folder's disk came or went");
                library.refresh_all_install_state(cx);
            }
        });
        if alive.is_err() {
            return;
        }
    }
}

/// Hourly, so a request that failed is retried long before the day the
/// cache lasts; a fresh cache answers without the network.
const MODS_CHECK_INTERVAL: Duration = Duration::from_hours(1);

async fn watch_mods(this: WeakEntity<GogLibrary>, cx: &mut AsyncApp) {
    loop {
        let mods = tokio::spawn(decanter_gog::gog_mods())
            .await
            .inspect_err(|err| tracing::warn!(%err, "GOG mods lookup task failed"))
            .ok()
            .flatten();
        if this.update(cx, |library, cx| library.set_mods(mods, cx)).is_err() {
            return;
        }
        cx.background_executor().timer(MODS_CHECK_INTERVAL).await;
    }
}

/// One store's accounts' games in one list, each product once, where its first copy stands. `order`
/// is oldest account first, as `decanter_core::Db::accounts_in_profile` returns it.
///
/// The copy kept is the first installed one, else the first: the rest of the app acts on the
/// account of the entry it finds by product id, so an installed game has to be there under the
/// account that has it. The accounts whose copies were left out are kept in its `other_owners`, so
/// that narrowing to one of them still lists the product. A DLC follows its game's account when that account owns it, because it
/// installs into that account's copy.
fn one_copy_each(order: &[String], by_account: &HashMap<String, Vec<LibraryEntry>>) -> Vec<LibraryEntry> {
    let entries = || {
        order
            .iter()
            .filter_map(|account_id| by_account.get(account_id))
            .flatten()
    };
    let is_installed = |entry: &LibraryEntry| entry.game.install_state.as_ref().is_some_and(|state| state.installed);
    let mut kept: HashMap<&str, &LibraryEntry> = HashMap::new();
    let mut owners: HashMap<&str, Vec<&str>> = HashMap::new();
    for entry in entries() {
        owners.entry(&entry.game.id).or_default().push(&entry.game.account_id);
        kept.entry(&entry.game.id)
            .and_modify(|copy| {
                if is_installed(entry) && !is_installed(copy) {
                    *copy = entry;
                }
            })
            .or_insert(entry);
    }
    for dlc in entries() {
        let game = dlc.parent_id.as_deref().and_then(|parent_id| kept.get(parent_id));
        if game.is_some_and(|game| game.game.account_id == dlc.game.account_id) {
            kept.insert(&dlc.game.id, dlc);
        }
    }
    entries()
        .filter_map(|entry| kept.remove(entry.game.id.as_str()))
        .map(|copy| {
            let mut copy = copy.clone();
            let mut others = owners.remove(copy.game.id.as_str()).unwrap_or_default();
            others.retain(|owner| *owner != copy.game.account_id);
            others.dedup();
            copy.other_owners = others.into_iter().map(str::to_owned).collect();
            copy
        })
        .collect()
}

/// The GOG accounts' games ([`one_copy_each`]), then the Amazon ones, then Epic's, each already
/// deduped, and external games last; they never duplicate anything, and are never GOG mods.
fn merge(
    by_account: &HashMap<String, Vec<LibraryEntry>>,
    order: &[String],
    amazon: &[LibraryEntry],
    epic: &[LibraryEntry],
    external: &[LibraryEntry],
    mod_ids: &HashSet<String>,
) -> Vec<LibraryEntry> {
    let mut merged = one_copy_each(order, by_account);
    for entry in &mut merged {
        entry.is_mod = mod_ids.contains(&entry.game.id);
    }
    merged.extend_from_slice(amazon);
    merged.extend_from_slice(epic);
    merged.extend_from_slice(external);
    merged
}

/// What a fetch loop reports back to the UI thread.
enum Update {
    /// The account's whole list as it now stands.
    Shown(Vec<LibraryEntry>),
    Progress(usize, usize),
    /// The listing failed because GOG closed the session.
    SessionClosed,
    /// Pass one is settled: the library is complete enough to show, whatever pass two still has
    /// to add. `listed` says whether it succeeded.
    Listed {
        listed: bool,
    },
    /// A cycle finished, enrichment included.
    CycleDone,
}

/// One account's fetch loop, split in two: the fetch itself, the cache
/// writes and the merging of each batch run on a tokio worker, so a sync
/// of hundreds of games never stalls the window; this half only applies
/// what the worker reports. Ends once the account is forgotten or the
/// library entity is dropped.
async fn watch_games(account_id: String, this: WeakEntity<GogLibrary>, cx: &mut AsyncApp) {
    let Ok(Some(seed)) = this.read_with(cx, |library, _| library.by_account.get(&account_id).cloned()) else {
        return;
    };
    let (updates, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    // `decanter_gog`'s futures aren't `Send` (their batch callbacks are
    // borrowed closures), so the loop gets a blocking-pool thread of its
    // own and drives itself there. Dropping `receiver` — this task being
    // cancelled — is what tells it to stop.
    let runtime = tokio::runtime::Handle::current();
    let worker_account = account_id.clone();
    let worker = tokio::task::spawn_blocking(move || runtime.block_on(fetch_loop(worker_account, seed, updates)));
    LOOPS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .push(worker);
    // A burst of batches costs one re-render, not one per batch: only the
    // newest list in each burst is applied.
    while let Some(first) = receiver.recv().await {
        let mut burst = vec![first];
        while let Ok(update) = receiver.try_recv() {
            burst.push(update);
        }
        let alive = this.update(cx, |library, cx| {
            let mut latest = None;
            for update in burst {
                match update {
                    Update::Shown(shown) => latest = Some(shown),
                    Update::Progress(done, total) => library.enrich_progress = Some((done, total)),
                    Update::SessionClosed => library.session_closed(&account_id, cx),
                    Update::Listed { listed } => {
                        // `state` starts as `Loading` for a fresh account
                        // (see `reconcile`) and this is the one place that
                        // ever moves it to `Loaded` — a failed first listing
                        // included, since the library works offline and
                        // there's nothing more to wait for. Enrichment only
                        // adds metadata, so it must not hold the splash.
                        library.state = LibraryState::Loaded;
                        if listed {
                            tracing::info!(account_id, "gog library ready");
                            library.closed_sessions.remove(&account_id);
                        }
                    }
                    Update::CycleDone => library.enrich_progress = None,
                }
            }
            let stored = latest.is_none_or(|shown| library.store(&account_id, shown, cx));
            cx.notify();
            stored
        });
        if !matches!(alive, Ok(true)) {
            return;
        }
    }
}

async fn fetch_loop(
    account_id: String,
    mut shown: Vec<LibraryEntry>,
    updates: tokio::sync::mpsc::UnboundedSender<Update>,
) {
    let send = |update: Update| updates.send(update).is_ok();
    let mut shutdown = SHUTDOWN.subscribe();
    // Catalog data barely moves, so after one full enrichment per session
    // a cycle only enriches what it hasn't seen yet, until the next full
    // pass is due.
    let mut enriched_at: Option<Instant> = None;
    let mut enriched: HashSet<String> = HashSet::new();
    loop {
        // The whole pass is dropped the moment the UI side goes away (the
        // account forgotten, the app quitting) instead of running on into
        // a runtime that's shutting down.
        let cycle = async {
            // Checked once per cycle, before any of this round's writes land:
            // a first-ever sync means every row is about to be a fresh INSERT,
            // and none of them carries evidence of having just been added.
            let confirmed_new = has_synced_before(&account_id);

            let listed = list_pass(&account_id, &mut shown, confirmed_new, &send).await;
            let listed_ok = listed.is_ok();
            let Some(collected) = settle_listing(&account_id, &mut shown, listed, &send) else {
                return None;
            };
            if !listed_ok && session_closed(&account_id).await && !send(Update::SessionClosed) {
                return None;
            }

            if !send(Update::Listed { listed: listed_ok }) {
                return None;
            }

            let full = enriched_at.is_none_or(|at| at.elapsed() >= FULL_ENRICH_INTERVAL);
            let to_enrich: Vec<LibraryEntry> = collected
                .into_iter()
                .filter(|entry| full || !enriched.contains(&entry.game.id))
                .collect();

            // Pass two updates entries in place. Everything it does is
            // best-effort inside, so there's nothing to handle out here.
            if !to_enrich.is_empty() {
                tracing::debug!(
                    account_id,
                    count = to_enrich.len(),
                    full,
                    "enriching gog catalog metadata"
                );
                let ids: Vec<String> = to_enrich.iter().map(|entry| entry.game.id.clone()).collect();
                // Its batches each carry an entry as far as enrichment has
                // got with it — a GamesDB batch still has pass one's
                // category, which the product batch after it corrects — so
                // they're folded into a copy and only the settled result is
                // shown and cached. A first sync has nothing better on
                // screen, so it streams them as they come.
                let mut working = shown.clone();
                decanter_gog::enrich_games(
                    &account_id,
                    to_enrich,
                    &mut |batch| {
                        absorb(&account_id, &mut working, batch, Pass::Enriched);
                        if !confirmed_new {
                            send(Update::Shown(working.clone()));
                        }
                    },
                    &mut |done, total| {
                        send(Update::Progress(done, total));
                    },
                )
                .await;
                let changed = changed_since(&shown, &working);
                tracing::debug!(account_id, changed = changed.len(), "gog catalog enrichment finished");
                if !changed.is_empty() {
                    save_entries(&account_id, &changed, confirmed_new);
                    shown = working;
                    if !send(Update::Shown(shown.clone())) {
                        return None;
                    }
                }
                enriched.extend(ids);
                if full {
                    enriched_at = Some(Instant::now());
                }
            }
            Some(())
        };
        let finished = tokio::select! {
            finished = cycle => finished,
            () = updates.closed() => return,
            _ = shutdown.wait_for(|down| *down) => return,
        };
        if finished.is_none() || !send(Update::CycleDone) {
            return;
        }
        tokio::select! {
            () = tokio::time::sleep(REFRESH_INTERVAL) => {}
            () = updates.closed() => return,
            _ = shutdown.wait_for(|down| *down) => return,
        }
    }
}

async fn list_pass(
    account_id: &str,
    shown: &mut Vec<LibraryEntry>,
    confirmed_new: bool,
    send: &(impl Fn(Update) -> bool + Sync),
) -> anyhow::Result<Vec<LibraryEntry>> {
    // Pass one merges into whatever is already on screen rather than
    // starting from empty, so a full cache isn't wiped on every launch
    // and rebuilt over the next ten seconds. Ownership can still drop —
    // a refund, a revoked key — but that's settled by pruning once the
    // fetch is whole, below.
    tracing::debug!(account_id, "listing gog games");
    // Resolved fresh each cycle, not once outside the loop: a library
    // moved to a new location (see Ajustes) should be picked up by the
    // very next refresh, not only after this whole loop restarts.
    match crate::core::library_for_account(account_id) {
        Ok(library) => {
            decanter_gog::list_games(&library, account_id, &mut |batch| {
                let changed = absorb(account_id, shown, batch, Pass::Listed);
                if !changed.is_empty() {
                    save_entries(account_id, &changed, confirmed_new);
                    send(Update::Shown(shown.clone()));
                }
            })
            .await
        }
        Err(err) => Err(anyhow::anyhow!(err)),
    }
}

fn settle_listing(
    account_id: &str,
    shown: &mut Vec<LibraryEntry>,
    listed: anyhow::Result<Vec<LibraryEntry>>,
    send: &impl Fn(Update) -> bool,
) -> Option<Vec<LibraryEntry>> {
    match listed {
        Ok(collected) => {
            tracing::info!(account_id, count = collected.len(), "gog library listed");
            // A complete listing is the whole truth about what's
            // owned, so anything it didn't mention isn't any more.
            if prune(account_id, shown, &collected) && !send(Update::Shown(shown.clone())) {
                return None;
            }
            Some(collected)
        }
        Err(err) => {
            // Whatever the cache seeded stays, unpruned: a failed
            // refresh shouldn't blank a library the user could still
            // browse, and a partial listing is no evidence of a
            // dropped entitlement.
            tracing::warn!(account_id, %err, "gog library listing failed, keeping what was cached");
            Some(Vec::new())
        }
    }
}

/// Whether a failed listing was GOG closing the session. Anything else —
/// GOG down, no network, a local error — only gets a log line: the library
/// shows its cache the same either way.
async fn session_closed(account_id: &str) -> bool {
    match decanter_gog::check_session(account_id).await {
        Ok(decanter_gog::SessionState::Closed) => true,
        Ok(decanter_gog::SessionState::Valid(_)) => {
            tracing::info!(account_id, "gog listing failed but the session is valid");
            false
        }
        Ok(decanter_gog::SessionState::Unreachable(reason)) => {
            tracing::info!(
                account_id,
                reason,
                "gog listing failed and the session could not be checked"
            );
            false
        }
        Err(err) => {
            tracing::warn!(account_id, %err, "gog session check failed locally");
            false
        }
    }
}

/// Drops whatever a complete fetch didn't list, on screen and in the
/// cache alike — the only thing that ever notices an entitlement going
/// away, since a dropped id simply stops coming back. `true` if anything
/// on screen went.
fn prune(account_id: &str, shown: &mut Vec<LibraryEntry>, fetched: &[LibraryEntry]) -> bool {
    let owned: HashSet<&str> = fetched.iter().map(|entry| entry.game.id.as_str()).collect();
    let before = shown.len();
    shown.retain(|entry| owned.contains(entry.game.id.as_str()));

    let keep: Vec<String> = fetched.iter().map(|entry| entry.game.id.clone()).collect();
    match decanter_core::Db::open_active() {
        Ok(db) => match db.retain_games(account_id, decanter_core::Storefront::Gog, &keep) {
            Ok(dropped) if dropped > 0 => {
                tracing::info!(account_id, dropped, "games no longer owned dropped from the cache");
            }
            Ok(_) => {}
            Err(err) => tracing::warn!(account_id, %err, "failed to prune games no longer owned from cache"),
        },
        Err(err) => tracing::warn!(account_id, %err, "failed to open db while pruning dropped games"),
    }
    shown.len() != before
}

/// Which of the two fetch passes a batch came from — they own different
/// parts of an entry. See [`absorb`].
#[derive(Clone, Copy)]
enum Pass {
    Listed,
    Enriched,
}

/// Folds a batch into `shown` and returns the entries that actually
/// changed, as they now stand — what's worth caching and re-rendering.
///
/// Position is kept for an entry that's already there, so pass two filling
/// in a cover doesn't reshuffle the list under someone mid-scroll. Sorting
/// is the UI's job, not the fetch's.
///
/// Pass one only knows GOG's bare product listing: for a game already on
/// screen it updates just install state and library rank, since its art,
/// category and title are the unenriched ones pass two had already
/// replaced — taking them flipped every cover back to GOG's landscape
/// product shot until pass two came round again. Pass two's batches do
/// replace an entry, but never blank a field it already had: a lookup
/// that failed this cycle isn't news that the data went away.
fn absorb(account_id: &str, shown: &mut Vec<LibraryEntry>, batch: Batch, pass: Pass) -> Vec<LibraryEntry> {
    let mut changed = Vec::new();
    for mut entry in batch {
        // Tagged here rather than by decanter_gog itself: this is the one
        // place that knows both the entry and which account's loop it came
        // from, and the merged multi-account view needs to tell two
        // accounts' copies of the same game apart.
        entry.game.account_id = account_id.to_owned();
        let Some(existing) = shown.iter_mut().find(|existing| existing.game.id == entry.game.id) else {
            changed.push(entry.clone());
            shown.push(entry);
            continue;
        };
        let merged = match pass {
            Pass::Listed => LibraryEntry {
                library_rank: entry.library_rank.or(existing.library_rank),
                game: Game {
                    install_state: entry.game.install_state,
                    store_slug: entry.game.store_slug.or_else(|| existing.game.store_slug.clone()),
                    ..existing.game.clone()
                },
                ..existing.clone()
            },
            Pass::Enriched => keep_known(entry, existing),
        };
        if merged != *existing {
            *existing = merged;
            changed.push(existing.clone());
        }
    }
    changed
}

/// `entry`, with anything it left blank taken from `previous`.
fn keep_known(mut entry: LibraryEntry, previous: &LibraryEntry) -> LibraryEntry {
    fn keep<T: Clone>(field: &mut Option<T>, previous: Option<&T>) {
        if field.is_none() {
            *field = previous.cloned();
        }
    }
    // A link cached before they were checked may name a local file.
    fn keep_link(field: &mut Option<String>, previous: Option<&String>) {
        if field.is_none() {
            *field = https_link(previous.map(String::as_str));
        }
    }
    let (game, old) = (&mut entry.game, &previous.game);
    keep_link(&mut game.icon_url, old.icon_url.as_ref());
    keep_link(&mut game.cover_url, old.cover_url.as_ref());
    keep_link(&mut game.background_url, old.background_url.as_ref());
    keep(&mut game.description, old.description.as_ref());
    keep(&mut game.developer, old.developer.as_ref());
    keep(&mut game.publisher, old.publisher.as_ref());
    keep(&mut game.rating, old.rating.as_ref());
    keep(&mut game.release_date, old.release_date.as_ref());
    keep(&mut game.has_macos_build, old.has_macos_build.as_ref());
    keep(&mut game.store_slug, old.store_slug.as_ref());
    if game.genres.is_empty() {
        game.genres.clone_from(&old.genres);
    }
    keep(&mut entry.purchased_at, previous.purchased_at.as_ref());
    keep(&mut entry.library_rank, previous.library_rank.as_ref());
    keep(&mut entry.parent_id, previous.parent_id.as_ref());
    entry
}

/// The entries of `after` that are new or differ from `before`.
fn changed_since(before: &[LibraryEntry], after: &[LibraryEntry]) -> Vec<LibraryEntry> {
    let before: HashMap<&str, &LibraryEntry> = before.iter().map(|entry| (entry.game.id.as_str(), entry)).collect();
    after
        .iter()
        .filter(|entry| before.get(entry.game.id.as_str()) != Some(entry))
        .cloned()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(account_id: &str, id: &str, parent_id: Option<&str>, installed: bool) -> LibraryEntry {
        LibraryEntry {
            game: Game {
                id: id.to_owned(),
                account_id: account_id.to_owned(),
                install_state: installed.then(|| InstallState {
                    installed: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
            kind: decanter_gog::GameKind::Game,
            purchased_at: None,
            library_rank: None,
            installable: true,
            parent_id: parent_id.map(str::to_owned),
            is_mod: false,
            other_owners: Vec::new(),
        }
    }

    fn shown(accounts: [Vec<LibraryEntry>; 2]) -> Vec<(String, String)> {
        let order = ["first".to_owned(), "second".to_owned()];
        let by_account = order.iter().cloned().zip(accounts).collect();
        merge(&by_account, &order, &[], &[], &[], &HashSet::new())
            .into_iter()
            .map(|entry| (entry.game.id, entry.game.account_id))
            .collect()
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(id, account_id)| ((*id).to_owned(), (*account_id).to_owned()))
            .collect()
    }

    #[test]
    fn the_installed_copy_of_a_game_is_the_one_shown() {
        let both = |first, second| {
            shown([
                vec![
                    entry("first", "game", None, first),
                    entry("first", "other", None, false),
                ],
                vec![entry("second", "game", None, second)],
            ])
        };
        let first = pairs(&[("game", "first"), ("other", "first")]);
        assert_eq!(both(false, true), pairs(&[("game", "second"), ("other", "first")]));
        assert_eq!(both(true, true), first);
        assert_eq!(both(true, false), first);
        assert_eq!(both(false, false), first);
    }

    #[test]
    fn the_copy_shown_remembers_the_other_accounts_that_own_it() {
        let order = ["first".to_owned(), "second".to_owned()];
        let accounts = [
            vec![
                entry("first", "game", None, false),
                entry("first", "alone", None, false),
            ],
            vec![entry("second", "game", None, true)],
        ];
        let by_account = order.iter().cloned().zip(accounts).collect();
        let merged = merge(&by_account, &order, &[], &[], &[], &HashSet::new());
        let others: Vec<(&str, &[String])> = merged
            .iter()
            .map(|entry| (entry.game.id.as_str(), entry.other_owners.as_slice()))
            .collect();
        assert_eq!(others, [("game", &order[..1]), ("alone", &[][..])]);
    }

    #[test]
    fn a_dlc_is_shown_from_the_account_of_its_game() {
        let copies = |account_id: &str, installed, own_dlc: &str| {
            vec![
                entry(account_id, "dlc", Some("game"), false),
                entry(account_id, own_dlc, Some("game"), false),
                entry(account_id, "game", None, installed),
            ]
        };
        assert_eq!(
            shown([copies("first", false, "one"), copies("second", true, "two")]),
            pairs(&[
                ("dlc", "second"),
                ("one", "first"),
                ("game", "second"),
                ("two", "second")
            ])
        );
    }

    #[test]
    fn a_cached_local_file_link_is_not_carried_over() {
        let mut old = entry("a", "1", None, false);
        old.game.icon_url = Some("file:///etc/passwd".to_owned());
        old.game.cover_url = Some("https://images.gog.com/a.jpg".to_owned());
        let kept = keep_known(entry("a", "1", None, false), &old);
        assert_eq!(kept.game.icon_url, None);
        assert_eq!(kept.game.cover_url, old.game.cover_url);
    }
}
