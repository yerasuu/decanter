//! Starting and stopping a game, shared by the library's PLAY button, the
//! right-click menu, and the compatibility screen.
//!
//! The running-state bookkeeping lives here once instead of at each of
//! those call sites. Every caller runs [`start`] as a detached app-level
//! task, not a view's: it writes to `running`, which swaps the button that
//! started it out of existence.
//!
//! How a game is started is its [`Kind`]'s, one module each with the same
//! functions: Proton in a prefix of its own (`umu`), a Linux program run as
//! itself (`linux_native`), the system's own program on Windows and macOS
//! (`native`), or a program of the Raven section run by Raven (`raven`).
//! A Steam entry is none of them: Steam starts it (`steam`).
//! Every kind is built on every system; which one a game takes is decided
//! when it launches, from the system, where its manifest is filed and its file.

#[cfg(target_os = "linux")]
mod amazon;
mod epic;
mod headless;
mod linux_native;
mod native;
mod pe;
mod raven;
mod steam;
mod umu;

use std::path::{Path, PathBuf};

pub use headless::play as play_headless;
pub use umu::{open_registry_editor, reset_prefix};

use decanter_core::capabilities::Feature;
use decanter_core::{InstalledGame, platform};
use decanter_ps::process::{self, Event, Job, JobKind};
use decanter_ps::run_log::{RunLog, describe_exit};
use decanter_runtime::{Launch, Prepared};
use gpui::{AppContext as _, AsyncApp, Entity};
use rust_i18n::t;
use tokio::sync::mpsc::UnboundedReceiver;

use crate::state::Background;

/// How one game is started.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A Windows program under Proton through `umu-run`, in its own prefix.
    Umu,
    /// A Linux program run as itself, its prefix only naming its session.
    LinuxNative,
    /// A program of the system's own (Windows, macOS), from its folder.
    Native,
    /// A Windows program of the Raven section, run by Raven in its own prefix.
    Raven,
}

impl Kind {
    /// The kind a Windows game takes here: under Proton where the system
    /// offers it (Linux), else as the program it is.
    fn host() -> Self {
        if platform::support(Feature::Proton).is_offered() {
            Self::Umu
        } else {
            Self::Native
        }
    }

    /// Read from the file rather than kept in the manifest: what decides is
    /// what the executable is now, and only an external game can be a Linux
    /// program.
    fn of(game: &InstalledGame, executable: &Path) -> Self {
        if crate::raven::is_program(&game.account_id, &game.game_id) {
            return Self::Raven;
        }
        let host = Self::host();
        if host == Self::Umu
            && game.storefront == decanter_core::Storefront::Unspecified
            && crate::external::probe::is_native_linux(executable)
        {
            Self::LinuxNative
        } else {
            host
        }
    }
}

/// Whether games here run in a prefix of their own, which everything about
/// prefixes and Proton (their settings, tabs and imports) exists for.
pub fn in_prefixes() -> bool {
    Kind::host() == Kind::Umu
}

/// A launch resolved before anything is synced or spawned, so a game with
/// nowhere to run fails before its cloud saves are touched.
struct Planned {
    launch: Launch,
    /// What a run that never started couldn't start, for its log.
    launcher: &'static str,
    /// Where decanter-hook writes this session's unlocks; GOG games only.
    achievement_log: Option<PathBuf>,
    /// Header lines for the run's log.
    facts: Vec<(&'static str, String)>,
    /// The game's key, its library's root and whether MangoHud logs from
    /// the start, when it runs with MangoHud.
    mangohud: Option<(String, PathBuf, bool)>,
    /// The launch is of the Windows program, which [`Planned::prepare`] turns
    /// into Raven's own, since finding the toolchain that built Raven awaits.
    is_raven: bool,
    /// The environment the user added to this game, set after everything decanter adds in
    /// [`Planned::prepare`] so that it wins over all of it.
    custom_env: Vec<(String, String)>,
}

impl Planned {
    fn plan(kind: Kind, account_id: &str, game: &InstalledGame, executable: PathBuf) -> Option<Self> {
        match kind {
            Kind::Umu => umu::plan(account_id, game, executable),
            Kind::LinuxNative => linux_native::plan(account_id, game, executable),
            Kind::Native => native::plan(account_id, game, executable),
            Kind::Raven => raven::plan(account_id, game, executable),
        }
    }

    async fn prepare(mut self) -> anyhow::Result<Prepared> {
        if let Some((key, library_root, autostart_log)) = self.mangohud.take() {
            self.launch.env.extend(
                crate::game_tools::mangohud_env(&key, &library_root, autostart_log)
                    .await
                    .map(|(name, value)| (name.to_owned(), value)),
            );
        }
        self.launch.env.append(&mut self.custom_env);
        if self.is_raven {
            self.launch = decanter_runtime::runner::raven_launch(self.launch).await?;
        }
        decanter_runtime::prepare(self.launch).await
    }
}

/// Per account, the same as a game's manifest: two profiles owning one
/// game run it as two sessions.
fn session_key(account_id: &str, game_id: &str) -> String {
    format!("{account_id}/{game_id}")
}

/// What a game gets on Linux however it starts there: GameMode, MangoHud,
/// its scope's name, captured output and its shader caches. MangoHud's
/// variables wait for [`Planned::prepare`], since reading them awaits.
fn session_tools(account_id: &str, game: &InstalledGame, launch: &mut Launch) -> Option<(String, PathBuf, bool)> {
    let key = crate::taskbar::key(game.storefront, &game.game_id);
    let (mangohud, gamemoded) = crate::core::db()
        .map(|db| {
            (
                crate::game_tools::mangohud(&db, &key),
                crate::game_tools::gamemoded(&db, &key),
            )
        })
        .unwrap_or_default();
    launch.gamemoded = gamemoded;
    let mangohud = mangohud.and_then(|autostart_log| match crate::core::library_for_account(account_id) {
        Ok(library) => Some((key.clone(), library.root().to_path_buf(), autostart_log)),
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no library to log MangoHud to, starting without it");
            None
        }
    });
    launch.identity = Some((key, game.name.clone()));
    launch.capture_output = true;
    launch.env.extend(crate::cache::launch_env(game));
    mangohud
}

/// Tells decanter-hook which product it records for and where to write,
/// which is what lets decanter find what it wrote afterwards.
fn hook_env(launch: &mut Launch, game_id: &str, achievement_log: &Path) {
    launch.env.push(("DECANTER_PRODUCT_ID".to_owned(), game_id.to_owned()));
    launch.env.push((
        "DECANTER_ACHIEVEMENT_LOG".to_owned(),
        achievement_log.display().to_string(),
    ));
}

fn set_running(background: &Entity<Background>, game_id: &str, running: bool, cx: &mut AsyncApp) {
    background.update(cx, |background, cx| {
        if running {
            background.running.insert(game_id.to_owned());
        } else {
            background.running.remove(game_id);
        }
        cx.notify();
    });
}

/// Why a game can't be started: shown where its runs are, or only logged, as each check always
/// did.
enum Unready {
    Shown(String),
    Logged(&'static str),
}

impl Unready {
    fn reason(&self) -> &str {
        match self {
            Self::Shown(reason) => reason,
            Self::Logged(reason) => reason,
        }
    }
}

/// A game resolved for a launch: its mods' play tree up to date, the program it starts and its
/// launch planned, what the window's Play and the CLI's `launch` both go on from.
struct Ready {
    kind: Kind,
    planned: Planned,
    /// Held until the session ends, since the launch starts from it.
    play: Option<crate::mods::Play>,
    /// The program asked for, for the hint after a failure.
    hinted: PathBuf,
}

/// Logs why it fails; the caller decides where else that goes.
async fn ready(account_id: &str, game: &InstalledGame) -> Result<Ready, Unready> {
    let Some(executable) = crate::core::executable_for(game) else {
        tracing::error!(game_id = %game.game_id, "no launch executable");
        return Err(Unready::Logged("no launch executable"));
    };
    // A reconcile that fails stops the launch, since starting the game without the mods its
    // player enabled would look like they work.
    let play = match crate::mods::prepare(account_id, game).await {
        Ok(play) => play,
        Err(reason) => {
            tracing::error!(game_id = %game.game_id, %reason, "launch failed");
            return Err(Unready::Shown(reason));
        }
    };
    let executable = match play.as_ref().map(|play| play.rebase(&executable)) {
        Some(Some(in_play)) => in_play,
        Some(None) => {
            tracing::error!(game_id = %game.game_id, path = %executable.display(), "launch executable is outside the install");
            return Err(Unready::Logged("launch executable is outside the install"));
        }
        None => executable,
    };
    if !executable.is_file() {
        tracing::error!(game_id = %game.game_id, path = %executable.display(), "launch executable is not on disk");
        return Err(Unready::Logged("launch executable is not on disk"));
    }
    let kind = Kind::of(game, &executable);
    if kind == Kind::LinuxNative {
        allowed_to_run(&game.game_id, &executable)?;
    }
    let hinted = executable.clone();
    let Some(mut planned) = Planned::plan(kind, account_id, game, executable) else {
        return Err(Unready::Logged("no launch planned, see the log"));
    };
    apply_launch_options(game, &mut planned);
    if let Some(play) = &play {
        planned.facts.extend(play.facts());
        if kind == Kind::Umu {
            planned.launch.env.extend(play.share_env());
            planned.launch.dll_overrides.extend(play.dll_overrides());
        }
    }
    Ok(Ready {
        kind,
        planned,
        play,
        hinted,
    })
}

/// What the user added to `game`'s launch: arguments after the game's own, environment kept for
/// [`Planned::prepare`]. A line that no longer parses is left out and said in the log, so the
/// game doesn't start with half of what was typed.
fn apply_launch_options(game: &InstalledGame, planned: &mut Planned) {
    let key = crate::taskbar::key(game.storefront, &game.game_id);
    let stored = match crate::core::db().map(|db| db.launch_options(&key)) {
        Ok(Ok(stored)) => stored,
        Ok(Err(err)) => {
            tracing::warn!(game_id = %game.game_id, %err, "cannot read the game's launch options, starting without them");
            return;
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no database for the game's launch options, starting without them");
            return;
        }
    };
    match decanter_core::launch_options::parse_env(&stored.env) {
        Ok(env) => planned.custom_env = env,
        Err(err) => tracing::warn!(game_id = %game.game_id, %err, "ignoring the game's environment variables"),
    }
    match decanter_core::launch_options::split(&stored.args) {
        Ok(args) => planned.launch.args.extend(args),
        Err(err) => tracing::warn!(game_id = %game.game_id, %err, "ignoring the game's arguments"),
    }
}

/// Runs `game` to completion, holding it in `running` for as long as its
/// session lasts.
///
/// Returns how long the session lasted, or `None` if it never started —
/// the caller decides whether that's worth recording as playtime.
pub async fn start(
    account_id: String,
    game: InstalledGame,
    background: Entity<Background>,
    cx: &mut AsyncApp,
) -> Option<std::time::Duration> {
    // Steam starts its entries and their session is Steam's, so no other decanter process can
    // hold one and there is nothing to claim.
    if crate::external::steam::entries::app_id(&game).is_some() {
        return steam::start(&account_id, &game, &background, cx).await;
    }
    let claim = match crate::running::claim(crate::running::Game::pc(&account_id, &game.game_id)) {
        Ok(claim) => claim,
        Err(busy) => {
            tracing::info!(game_id = %game.game_id, pid = busy.pid, "not launched, the game is running or its saves are syncing");
            show_failure(&background, &game.game_id, &busy.localized().to_string(), cx);
            return None;
        }
    };
    let Ready {
        kind,
        mut planned,
        play,
        hinted,
    } = match ready(&account_id, &game).await {
        Ok(ready) => ready,
        Err(Unready::Shown(reason)) => {
            show_failure(&background, &game.game_id, &reason, cx);
            return None;
        }
        Err(Unready::Logged(_)) => return None,
    };
    let differ = play.as_ref().is_some_and(crate::mods::Play::has_differing_saves);
    background.update(cx, |background, cx| {
        background.set_differing_saves(&account_id, &game.game_id, differ, cx);
    });
    let saves_view = play.as_ref().and_then(|play| play.saves_view(&game));
    let saves_game = saves_view.as_ref().unwrap_or(&game);
    let linked_saves = saves_view
        .as_ref()
        .and(game.cloud_save_path.as_deref())
        .map(std::path::Path::new);

    let cloud_save_checkpoint = sync_cloud_saves_before_launch(&account_id, saves_game, linked_saves).await;
    let achievement_log = planned.achievement_log.take();
    // Held until the game exits; every return before that releases it.
    let galaxy = galaxy_service(&account_id, &game).await;

    // Shown as running while the Galaxy service and the redistributables install, or Amazon's SDK
    // downloads, which can take a minute, so the game reads as starting and can be stopped.
    let notes = if kind == Kind::Umu
        && matches!(
            game.storefront,
            decanter_core::Storefront::Gog
                | decanter_core::Storefront::AmazonGames
                | decanter_core::Storefront::EpicGames
        ) {
        set_running(&background, &game.game_id, true, cx);
        prepare_store_prefix(&account_id, &game, &mut planned.launch).await
    } else {
        Vec::new()
    };
    let Some((job, events, log)) = spawn(&account_id, &game, planned, notes, &background, cx).await else {
        set_running(&background, &game.game_id, false, cx);
        return None;
    };

    set_running(&background, &game.game_id, true, cx);
    let target = crate::closing::Target::Pc {
        account_id: account_id.clone(),
        game_id: game.game_id.clone(),
    };
    cx.update(|cx| crate::closing::started(target.clone(), game.name.clone(), cx));
    let started = std::time::Instant::now();
    let (exit, log) = crate::run_log::follow(&job, events, log, &game.game_id, cx).await;
    let log = match kind {
        Kind::Native => native::hint_after_failure(&hinted, exit, &job, log, &game.game_id, cx).await,
        Kind::Umu => umu::hint_after_mode_failure(&job, log, started.elapsed(), &game.game_id, cx).await,
        Kind::LinuxNative | Kind::Raven => log,
    };
    crate::run_log::finish(log, exit, &game.game_id).await;
    drop(galaxy);
    cx.update(|cx| crate::closing::ended(&target, cx));
    let elapsed = started.elapsed();
    tracing::info!(
        game_id = %game.game_id,
        exit = describe_exit(exit),
        duration_secs = elapsed.as_secs(),
        "game session ended"
    );

    end_session(claim, async {
        sync_cloud_saves_after_exit(&account_id, saves_game, linked_saves, cloud_save_checkpoint).await;
        record_last_played(&account_id, &game);
    })
    .await;
    set_running(&background, &game.game_id, false, cx);
    apply_hook_log(&account_id, &game, achievement_log.as_deref()).await;
    Some(elapsed)
}

/// Runs the installer `program` names as its executable with Raven, in the prefix of its id, to
/// its end; its output is that id's run, as a program's is.
pub async fn install(account_id: String, program: InstalledGame, background: Entity<Background>, cx: &mut AsyncApp) {
    let id = program.game_id.clone();
    let claim = match crate::running::claim(crate::running::Game::pc(&account_id, &id)) {
        Ok(claim) => claim,
        Err(busy) => {
            tracing::info!(game_id = %id, pid = busy.pid, "installer not run, its prefix is in use");
            show_failure(&background, &id, &busy.localized().to_string(), cx);
            return;
        }
    };
    let Some(planned) =
        crate::core::executable_for(&program).and_then(|executable| raven::plan(&account_id, &program, executable))
    else {
        return;
    };
    set_running(&background, &id, true, cx);
    let Some((job, events, log)) = spawn(&account_id, &program, planned, Vec::new(), &background, cx).await else {
        set_running(&background, &id, false, cx);
        return;
    };
    let target = crate::closing::Target::Pc {
        account_id,
        game_id: id.clone(),
    };
    cx.update(|cx| crate::closing::started(target.clone(), program.name.clone(), cx));
    let (exit, log) = crate::run_log::follow(&job, events, log, &id, cx).await;
    crate::run_log::finish(log, exit, &id).await;
    cx.update(|cx| crate::closing::ended(&target, cx));
    tracing::info!(game_id = %id, exit = describe_exit(exit), "Raven installer ended");
    end_session(claim, async {}).await;
    set_running(&background, &id, false, cx);
}

/// Runs what a session leaves to do once its game exits, and only then lets go of the game: `end`
/// syncs its saves against what they were when it started, so mods' saves copied in meanwhile, or a
/// move, a prefix reset or an uninstall half done, would read as saves the player deleted.
async fn end_session(claim: Option<crate::running::Claim>, end: impl Future<Output = ()>) {
    end.await;
    drop(claim);
}

/// What a game under Proton gets from its store before it starts, whichever way it is started; what
/// failed, as lines for the run's log.
pub(crate) async fn prepare_store_prefix(account_id: &str, game: &InstalledGame, launch: &mut Launch) -> Vec<String> {
    match game.storefront {
        decanter_core::Storefront::Gog => prepare_gog_prefix(account_id, game, launch).await,
        #[cfg(target_os = "linux")]
        decanter_core::Storefront::AmazonGames => amazon::prepare(account_id, game, launch).await,
        decanter_core::Storefront::EpicGames => epic::prepare(account_id, game, launch).await,
        _ => Vec::new(),
    }
}

/// What a GOG game under Proton gets in its prefix before it starts, whichever way it is started:
/// the stand-in Galaxy service registered and its redistributables installed. What failed, as lines
/// for the run's log.
pub(crate) async fn prepare_gog_prefix(account_id: &str, game: &InstalledGame, launch: &Launch) -> Vec<String> {
    umu::register_galaxy_service(account_id, game, launch).await;
    umu::install_redist(account_id, game, launch).await
}

/// The local Galaxy service for a GOG game built with Galaxy, which its SDK signs in to instead of a
/// Galaxy client; read from the install, not from the play folder mods are mounted in.
async fn galaxy_service(account_id: &str, game: &InstalledGame) -> Option<decanter_gog::GalaxyLease> {
    if game.storefront != decanter_core::Storefront::Gog {
        return None;
    }
    let Some(db_path) = decanter_core::bootstrap::active_db_path() else {
        tracing::warn!(game_id = %game.game_id, "no active database, the game starts without the local Galaxy service");
        return None;
    };
    let install_root = match crate::core::library_for_account(account_id) {
        Ok(library) => library.install_dir(&game.install_dir),
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "no library, the game starts without the local Galaxy service");
            return None;
        }
    };
    let Some(install_root) = install_root else {
        tracing::warn!(game_id = %game.game_id, install_dir = %game.install_dir, "unusable install directory, the game starts without the local Galaxy service");
        return None;
    };
    decanter_gog::serve_galaxy(&db_path, account_id, &game.game_id, &install_root).await
}

/// Starts `launch` with its output followed into the game's run, which the
/// library's Registro tab shows, `notes` first; `None` when it never
/// started, with the reason in that run.
async fn spawn(
    account_id: &str,
    game: &InstalledGame,
    mut planned: Planned,
    notes: Vec<String>,
    background: &Entity<Background>,
    cx: &mut AsyncApp,
) -> Option<(Entity<Job>, UnboundedReceiver<Event>, Option<RunLog>)> {
    let facts = core::mem::take(&mut planned.facts);
    let launcher = planned.launcher;
    let mut prepared = match planned.prepare().await {
        Ok(prepared) => prepared,
        Err(err) => {
            tracing::error!(game_id = %game.game_id, error = %format_args!("{err:#}"), "launch failed");
            show_failure(background, &game.game_id, &format!("{err:#}"), cx);
            return None;
        }
    };
    // A run goes on without its file rather than not at all; the log view says so.
    let (log, log_error) = match crate::run_log::start(account_id, &game.game_id, &facts, &mut prepared).await {
        Ok(log) => (Some(log), None),
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, %err, "could not create the run's log file");
            (None, Some(t!("ps.jobs.log_error", error = err).into_owned()))
        }
    };

    // Before the window can appear, so the task bar already knows it.
    crate::taskbar::sync_pc(game).await;
    let mut session = match prepared.spawn() {
        Ok(session) => session,
        Err(err) => {
            tracing::error!(game_id = %game.game_id, error = %format_args!("{err:#}"), "launch failed");
            let reason = format!("{err:#}");
            if let Some(log) = log {
                crate::run_log::abandon(log, &game.game_id, launcher, &reason).await;
            }
            show_failure(background, &game.game_id, &reason, cx);
            return None;
        }
    };
    tracing::info!(
        game_id = %game.game_id,
        name = %game.name,
        log = log.as_ref().map(|log| tracing::field::display(log.path().display())),
        "game launched"
    );
    let (stdout, stderr) = session.take_output();
    let waited = game.game_id.clone();
    let (mut job, events) = process::follow(JobKind::Game, session.launcher_pid(), stdout, stderr, async move {
        match session.wait_status().await {
            Ok(status) => Some(status),
            Err(err) => {
                tracing::warn!(game_id = %waited, error = %format_args!("{err:#}"), "game session ended with an error");
                None
            }
        }
    });
    job.log_file = log.as_ref().map(|log| log.path().to_owned());
    for line in notes.into_iter().chain(log_error) {
        job.push(Event::Line(line));
    }
    let job = cx.new(|_| job);
    background.update(cx, |background, cx| {
        background.runs.insert(game.game_id.clone(), job.clone());
        cx.notify();
    });

    Some((job, events, log))
}

/// [`linux_native::allow_to_run`], with why it couldn't for where the game's runs are.
#[cfg(unix)]
fn allowed_to_run(game_id: &str, executable: &Path) -> Result<(), Unready> {
    linux_native::allow_to_run(executable).map_err(|err| {
        tracing::error!(game_id, path = %executable.display(), %err, "could not give the program the permission to run");
        Unready::Shown(t!("external.errors.exec_bit", path = executable.display(), error = err).into_owned())
    })
}

#[cfg(not(unix))]
const fn allowed_to_run(_: &str, _: &Path) -> Result<(), Unready> {
    Ok(())
}

/// Puts why `game_id` never started where its runs show, since no run of it began.
fn show_failure(background: &Entity<Background>, game_id: &str, reason: &str, cx: &mut AsyncApp) {
    let job = cx.new(|_| Job::failed(JobKind::Game, t!("ps.jobs.start_error", error = reason).into_owned()));
    background.update(cx, |background, cx| {
        background.runs.insert(game_id.to_owned(), job);
        cx.notify();
    });
}

/// Folds in whatever decanter-hook recorded this session: a locally
/// witnessed achievement unlock GOG's own servers never hear about without
/// a Galaxy client, and any failure to install its vtable patch in the
/// first place. The poll runs either way, which is how decanter hears of
/// what a running Galaxy client reported for the game.
/// Runs after [`record_last_played`], not before: neither ordering
/// matters to the other, so this just goes last as the newest addition.
///
/// Polls GOG first, same as decanter's own CLI launch path already does
/// after every session -- [`decanter_gog::hook::process_log`] can only
/// attach a local unlock to an achievement this game's cache already
/// knows the name of, so without it a game whose achievements were never
/// fetched yet (never opened past its library card) would keep that unlock
/// in the log until a later session.
async fn apply_hook_log(account_id: &str, game: &InstalledGame, achievement_log: Option<&std::path::Path>) {
    if game.storefront != decanter_core::Storefront::Gog {
        return;
    }
    let Ok(mut db) = decanter_core::Db::open_active() else {
        tracing::debug!(game_id = %game.game_id, "could not open db, decanter-hook log not applied");
        return;
    };
    if let Err(err) = decanter_gog::poll_achievements(&mut db, account_id, &game.game_id).await {
        tracing::warn!(game_id = %game.game_id, %err, "post-session achievement poll failed");
    }
    let Some(path) = achievement_log else {
        return;
    };
    let applied = decanter_gog::hook::process_log(&db, account_id, &game.game_id, path).await;
    if applied > 0 {
        tracing::info!(game_id = %game.game_id, applied, "applied locally-witnessed achievement unlocks");
    }
}

/// Pulls cloud saves down before a session starts, if this game has a
/// folder configured — best-effort, same as [`record_last_played`]: a
/// failure here costs a stale save, not the launch itself.
///
/// Returns the sync checkpoint to classify *this session's* changes
/// against at exit — the recorded one is what it was before
/// this ran, and a successful sync here already moved it forward, so
/// reusing the stale value at exit would tell the classifier a session's
/// worth of files "changed since" a timestamp cloud saves already knows
/// about, and re-push them for nothing. `game`'s own may be older still,
/// since preparing its play tree can have forgotten it.
pub(crate) async fn sync_cloud_saves_before_launch(
    account_id: &str,
    game: &InstalledGame,
    linked: Option<&std::path::Path>,
) -> Option<i64> {
    let last_sync = crate::mods::last_sync(account_id, &game.game_id);
    if game.storefront == decanter_core::Storefront::EpicGames {
        return crate::epic_saves::before_launch(account_id, game, last_sync).await;
    }
    let Some(local_root) = game.cloud_save_path.as_deref() else {
        return last_sync;
    };
    match decanter_gog::cloud_saves::sync(
        account_id,
        &game.game_id,
        std::path::Path::new(local_root),
        linked,
        last_sync,
        None,
    )
    .await
    {
        Ok(outcome) if outcome.action == decanter_gog::cloud_saves::SyncAction::Conflict => {
            tracing::warn!(
                game_id = %game.game_id,
                "cloud saves conflict before launch, playing with the local copy until resolved"
            );
            last_sync
        }
        Ok(outcome) => {
            if let Err(err) = crate::core::record_cloud_save_sync(account_id, &game.game_id, outcome.last_sync) {
                tracing::warn!(game_id = %game.game_id, error = %err, "could not record the cloud saves sync");
            }
            tracing::info!(game_id = %game.game_id, action = ?outcome.action, "cloud saves synced before launch");
            Some(outcome.last_sync)
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, error = %format_args!("{err:#}"), "cloud saves sync before launch failed");
            last_sync
        }
    }
}

/// Pushes local changes up once a session ends, mirroring
/// [`sync_cloud_saves_before_launch`]. `checkpoint` is that call's return
/// value, not `game.cloud_save_last_sync` — see its doc for why.
pub(crate) async fn sync_cloud_saves_after_exit(
    account_id: &str,
    game: &InstalledGame,
    linked: Option<&std::path::Path>,
    checkpoint: Option<i64>,
) {
    if game.storefront == decanter_core::Storefront::EpicGames {
        return crate::epic_saves::after_exit(account_id, game, checkpoint).await;
    }
    let Some(local_root) = game.cloud_save_path.as_deref() else {
        return;
    };
    match decanter_gog::cloud_saves::sync(
        account_id,
        &game.game_id,
        std::path::Path::new(local_root),
        linked,
        checkpoint,
        None,
    )
    .await
    {
        Ok(outcome) if outcome.action == decanter_gog::cloud_saves::SyncAction::Conflict => {
            tracing::warn!(game_id = %game.game_id, "cloud saves conflict after exit, left unresolved");
        }
        Ok(outcome) => {
            if let Err(err) = crate::core::record_cloud_save_sync(account_id, &game.game_id, outcome.last_sync) {
                tracing::warn!(game_id = %game.game_id, error = %err, "could not record the cloud saves sync");
            }
            tracing::info!(game_id = %game.game_id, action = ?outcome.action, "cloud saves synced after exit");
        }
        Err(err) => {
            tracing::warn!(game_id = %game.game_id, error = %format_args!("{err:#}"), "cloud saves sync after exit failed");
        }
    }
}

/// Ends a game's session.
pub async fn stop(account_id: String, game_id: String, background: Entity<Background>, cx: &mut AsyncApp) {
    // So the exit this causes reads as a stop in the run's log, not as a crash.
    background.update(cx, |background, cx| {
        if let Some(job) = background.runs.get(&game_id) {
            job.update(cx, |job, _| job.stop_requested = true);
        }
    });
    let player = background.read_with(cx, |background, _| {
        background.player(&account_id, &game_id).map(str::to_owned)
    });
    let account_id = player.unwrap_or(account_id);
    // A native session is this process's alone, so another decanter process's game is stopped by
    // that process; a prefix's stop reaches whatever runs in it, whoever started it.
    let is_elsewhere = background.read_with(cx, |background, _| {
        background.elsewhere.iter().any(|key| key.is(&account_id, &game_id))
    });
    if is_elsewhere && Kind::host() == Kind::Native {
        return crate::running::stop(&crate::running::Game::pc(&account_id, &game_id));
    }
    stop_session(&account_id, &game_id).await;
}

/// Ends a game's session however it runs, without the window's bookkeeping.
async fn stop_session(account_id: &str, game_id: &str) {
    // By the system's kind, not the game's: a Linux program's session is named
    // after its prefix, so the prefix's stop reaches it too. A Raven program's
    // prefix is Raven's, not the one the system's kind would find.
    if crate::raven::is_program(account_id, game_id) || crate::raven::is_install(account_id, game_id) {
        return raven::stop(game_id).await;
    }
    if let Some(app_id) = steam::entry(account_id, game_id) {
        return steam::stop(game_id, app_id).await;
    }
    match Kind::host() {
        Kind::Umu | Kind::LinuxNative => umu::stop(account_id, game_id).await,
        Kind::Native => native::stop(account_id, game_id).await,
        Kind::Raven => raven::stop(game_id).await,
    }
}

/// Whether `game_id` of `account_id` is still running, which moving its
/// files has to wait for.
pub fn is_running(account_id: &str, game_id: &str) -> bool {
    if crate::raven::is_program(account_id, game_id) || crate::raven::is_install(account_id, game_id) {
        return raven::is_running(game_id);
    }
    if let Some(app_id) = steam::entry(account_id, game_id) {
        return steam::is_running(app_id);
    }
    match Kind::host() {
        Kind::Umu | Kind::LinuxNative => umu::is_running(account_id, game_id),
        Kind::Native => native::is_running(account_id, game_id),
        Kind::Raven => raven::is_running(game_id),
    }
}

/// Stops every game decanter started, and the psport jobs (a game, a port's build or update),
/// which a quit leaves running otherwise.
///
/// Games outlive the app that launched them — umu execs into a container
/// and Proton detaches, and a native game is its own process — so closing
/// decanter without this leaves them running with no way left to reach
/// them from the UI.
pub async fn stop_everything(cx: &mut AsyncApp) {
    tracing::info!("stopping all running games");
    let jobs = cx.update(crate::state::Ps::stop_running);
    decanter_runtime::stop_all().await;
    if jobs == 0 {
        return;
    }
    // A port's build or a game given the chance to finish, then the groups that did not.
    for _ in 0..PS_JOBS_GRACE_STEPS {
        if cx.update(crate::state::Ps::count_running) == 0 {
            return;
        }
        tokio::time::sleep(PS_JOBS_GRACE_STEP).await;
    }
    tracing::warn!("psport jobs outlived the grace on quit, killing their groups");
    cx.update(crate::state::Ps::kill_running);
}

const PS_JOBS_GRACE_STEPS: u32 = 30;
const PS_JOBS_GRACE_STEP: std::time::Duration = std::time::Duration::from_millis(100);

/// Stops everything and exits, for the signals a desktop actually sends —
/// a session logging out, `pkill`, Ctrl+C from a terminal.
///
/// Only the polite ones: `SIGKILL` can't be caught, so a hard kill still
/// leaves games running. Nothing can change that.
pub async fn exit_with_games_on_signal(cx: &mut AsyncApp) {
    if !crate::platform::exit_signal().await {
        return;
    }
    stop_everything(cx).await;
    #[cfg(target_os = "linux")]
    tokio::join!(
        decanter_gog::pause_for_quit(crate::views::library::unfinished::QUIT_WAIT),
        decanter_amazon::pause_for_quit(crate::views::library::unfinished::QUIT_WAIT),
        decanter_epic::pause_for_quit(crate::views::library::unfinished::QUIT_WAIT)
    );
    #[cfg(not(target_os = "linux"))]
    tokio::join!(
        decanter_gog::pause_for_quit(crate::views::library::unfinished::QUIT_WAIT),
        decanter_epic::pause_for_quit(crate::views::library::unfinished::QUIT_WAIT)
    );

    // Not `std::process::exit` -- that tears the process down while other
    // tokio worker threads (a still-in-flight GOG library fetch, say) may
    // still be inside OpenSSL, racing its own `atexit` cleanup and
    // segfaulting in `OPENSSL_cleanup` (confirmed via coredumpctl: SIGSEGV
    // in `ossl_lib_ctx_default_deinit`, concurrent with a `spawn_blocking`
    // GOG session call). Quitting GPUI instead returns from `main`'s run
    // loop, and the tokio runtime `main` owns is then dropped the ordinary
    // way -- which blocks until outstanding `spawn_blocking` work finishes,
    // so nothing is still touching OpenSSL by the time the process exits.
    cx.update(|cx| cx.quit());
}

/// Stamps the manifest with when the session ended. Best-effort: a failed
/// write costs a sort order, not a game.
pub(crate) fn record_last_played(account_id: &str, game: &InstalledGame) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs() as i64);
    if crate::raven::is_program(&game.account_id, &game.game_id) {
        return crate::raven::record_last_played(game, now);
    }
    let Ok(library) = crate::core::library_for_account(account_id) else {
        tracing::debug!(game_id = %game.game_id, "could not record last played, library unavailable");
        return;
    };
    // Re-read rather than reusing the copy this launch started from: the
    // session may have outlasted an edit to the manifest.
    let mut current = library
        .read_manifest(account_id, game.storefront, &game.game_id)
        .unwrap_or_else(|| game.clone());
    current.last_played = Some(now);
    if let Err(err) = library.write_manifest(&current) {
        tracing::warn!(game_id = %game.game_id, %err, "could not record last played");
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::running::{Game, claim};

    #[tokio::test]
    async fn a_closed_game_is_claimed_until_its_saves_are_synced() -> Result<(), Box<dyn std::error::Error>> {
        let name = "launch::tests::a_closed_game_is_claimed_until_its_saves_are_synced";
        if crate::own_library::enter(name)?.is_none() {
            return Ok(());
        }
        let session = claim(Game::pc("1", "2"))?;
        assert!(session.is_some());
        let is_claimed = Cell::new(false);
        end_session(session, async {
            tokio::task::yield_now().await;
            is_claimed.set(claim(Game::pc("1", "2")).is_err());
        })
        .await;
        assert!(is_claimed.get());
        assert!(claim(Game::pc("1", "2"))?.is_some());
        Ok(())
    }
}
