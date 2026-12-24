//! Headless CLI, folded into the same binary as the GUI so decanter ships as
//! one executable instead of a separate `decanter-sidecar`. See `decanter-gog`
//! (library listing, installs, achievement polling — all shared with the
//! GUI) and [`launch`] (resolving and running an account's install
//! through `decanter-runtime`) for the actual work; this module is dispatch
//! only. Every subcommand takes `--account-id`, not a profile: these are
//! single-account operations, and the profile that groups accounts is a
//! GUI-only concept the CLI has no need for.
//!
//! `main` calls [`Cli::parse`] before ever touching GPUI: a recognized
//! subcommand runs headless and exits, and no subcommand (the ordinary
//! double-click launch) falls through to the GUI unchanged.

use std::path::PathBuf;

use anyhow::Context;
use clap::{Parser, Subcommand};
use decanter_core::Db;

mod install;
mod launch;
mod ps;
mod ps_prepare;
mod ps_run;
mod ps_settings;

#[derive(Parser)]
#[command(name = "decanter")]
pub struct Cli {
    /// The library root to use instead of the active one in
    /// `libraries.toml` — what a game's desktop entry starts it with.
    #[arg(long, global = true, value_parser = absolute_path)]
    pub library: Option<PathBuf>,
    #[command(subcommand)]
    pub cmd: Option<Cmd>,
}

fn absolute_path(value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    if path.is_absolute() {
        Ok(path)
    } else {
        Err(format!("{value} isn't an absolute path"))
    }
}

#[derive(Subcommand)]
pub enum Cmd {
    /// Launches an account's installed GOG game as the window's Play does — resolved live against
    /// decanter's own library, no separate link step — waits for it to exit, then records its
    /// playtime and polls achievements.
    Launch {
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        product_id: String,
    },
    /// Lists an account's GOG library.
    Library {
        #[arg(long)]
        account_id: String,
    },
    /// Polls achievement status for one game without launching it. The GUI
    /// does this itself on selection now — mainly useful headless (cron,
    /// scripts) or for a quick manual re-check.
    Achievements {
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        product_id: String,
    },
    /// Diagnostic: calls `decanter_gog::install` directly and logs progress —
    /// same call the GUI's install button drives, run headless so its
    /// real behavior can be observed independent of the GUI.
    Install {
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        product_id: String,
        /// Catalog title to record — the depot manifest only carries an
        /// install directory, not a display name.
        #[arg(long)]
        title: String,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        build_id: Option<String>,
        /// GOG language tag to install (`es-ES`, `en-US`). Without it a new
        /// install takes the game's saved language, else the app's, and an
        /// installed game keeps the one it has.
        #[arg(long)]
        language: Option<String>,
        /// Exit at once when another decanter process (the app, say) is
        /// downloading, instead of waiting for its turn.
        #[arg(long)]
        no_wait: bool,
    },
    /// Deletes the unfinished download of this (account, product), such as an
    /// orphan left by a client that died mid-transfer. Fails while another
    /// decanter process is running it.
    CancelInstall {
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        product_id: String,
    },
    /// Lists every decanter-hook installation failure recorded for this
    /// game — the forensic detail `abi_scan` would need to be adapted
    /// for whatever `Galaxy64.dll` shape this one shipped. Empty either
    /// means the hook installed fine, or this game has no Galaxy
    /// integration to hook in the first place.
    HookDiagnostics {
        #[arg(long)]
        account_id: String,
        #[arg(long)]
        product_id: String,
    },
    /// The PS section's headless commands.
    Ps {
        #[command(subcommand)]
        cmd: ps::PsCmd,
    },
}

/// Runs one CLI command to completion and exits the process. Called from
/// `main` only when it parsed a subcommand, so this never returns to a
/// caller that might otherwise go on to launch the GUI.
///
/// The tracing subscriber is already installed by `main` by the time this
/// runs — installing a second one here would panic (`tracing` only ever
/// accepts one global default).
pub fn run(cmd: Cmd) -> ! {
    // `ps run`, `ps play` and `ps prepare` tell what could not start from what failed once started.
    let error_code = if matches!(
        cmd,
        Cmd::Ps {
            cmd: ps::PsCmd::Run { .. } | ps::PsCmd::Play { .. } | ps::PsCmd::Prepare { .. }
        }
    ) {
        ps_run::NOT_STARTED
    } else {
        1
    };
    let runtime = match tokio::runtime::Runtime::new() {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("error: could not start the async runtime: {err}");
            std::process::exit(error_code);
        }
    };
    let outcome = runtime.block_on(dispatch(cmd));
    crate::logs::close();
    match outcome {
        Ok(code) => std::process::exit(code),
        Err(err) => {
            eprintln!("error: {err:?}");
            std::process::exit(error_code);
        }
    }
}

/// The process's exit code.
async fn dispatch(cmd: Cmd) -> anyhow::Result<i32> {
    note_steam_start(&cmd);
    let mut db = Db::open_active().context("opening decanter cache db")?;
    tracing::debug!("opened db for cli command");

    match cmd {
        Cmd::Ps { cmd } => return ps::run(&db, cmd).await,
        Cmd::Library { account_id } => {
            tracing::debug!(account_id, "listing gog library");
            let library = crate::core::library_for_account(&account_id).map_err(|err| anyhow::anyhow!(err))?;
            let games = decanter_gog::list_games(&library, &account_id, &mut |_| {}).await?;
            tracing::info!(account_id, count = games.len(), "gog library listed");
            for entry in games {
                println!("{}\t{}", entry.game.id, entry.game.title);
            }
        }
        Cmd::Achievements { account_id, product_id } => {
            tracing::debug!(account_id, product_id, "polling achievements");
            report_poll(decanter_gog::poll_achievements(&mut db, &account_id, &product_id).await?);
        }
        Cmd::Launch { account_id, product_id } => {
            launch::launch(&db, &account_id, &product_id).await?;
        }
        Cmd::Install {
            account_id,
            product_id,
            title,
            branch,
            build_id,
            language,
            no_wait,
        } => {
            let target = install::Target {
                account_id: &account_id,
                product_id: &product_id,
                title: &title,
                branch: branch.as_deref(),
                build_id: build_id.as_deref(),
                language: language.as_deref(),
            };
            install::install(target, no_wait).await?;
        }
        Cmd::CancelInstall { account_id, product_id } => {
            if install::cancel(&account_id, &product_id).await? {
                println!("cancelled: what {product_id} had downloaded is deleted");
            } else {
                println!("nothing to cancel: {product_id} has no unfinished download");
            }
        }
        Cmd::HookDiagnostics { account_id, product_id } => {
            let diagnostics = db.list_hook_diagnostics(&account_id, decanter_core::Storefront::Gog, &product_id)?;
            if diagnostics.is_empty() {
                println!("no hook diagnostics recorded for {product_id}");
            }
            for diagnostic in diagnostics {
                println!(
                    "{}\t{}\t{}",
                    diagnostic.recorded_at, diagnostic.stage, diagnostic.detail
                );
            }
        }
    }

    Ok(0)
}

/// One line in the day log when a Steam shortcut started this command, so a start that fails there
/// can be told from one that never reached decanter. Variable names only, since Steam's carry the
/// account's user name and the like.
fn note_steam_start(cmd: &Cmd) {
    let is_game_start = matches!(
        cmd,
        Cmd::Launch { .. }
            | Cmd::Ps {
                cmd: ps::PsCmd::Run { .. } | ps::PsCmd::Play { .. }
            }
    );
    let is_from_steam = ["SteamGameId", "SteamAppId"]
        .into_iter()
        .any(|key| std::env::var_os(key).is_some_and(|value| !value.is_empty()));
    if !is_game_start || !is_from_steam {
        return;
    }
    let mut keys = std::env::vars_os()
        .filter_map(|(key, _)| key.into_string().ok())
        .filter(|key| {
            [
                "Steam",
                "STEAM_",
                "SRT_",
                "PRESSURE_VESSEL_",
                "APPIMAGE",
                "APPDIR",
                "ARGV0",
                "LD_PRELOAD",
                "TMPDIR",
            ]
            .into_iter()
            .any(|prefix| key.starts_with(prefix))
        })
        .collect::<Vec<_>>();
    keys.sort_unstable();
    tracing::info!(keys = keys.join(","), "started from a Steam shortcut");
}

/// Resolves once this command is asked to stop (SIGTERM, SIGINT or SIGHUP; Ctrl+C on Windows), as
/// Steam's Stop asks the command its shortcut started: the game is stopped then rather than left
/// running without it. Never, when the signals can't be watched.
async fn stop_signal() {
    if !crate::platform::exit_signal().await {
        core::future::pending::<()>().await;
    }
}

pub(crate) fn report_poll(newly_unlocked: Vec<decanter_core::CachedAchievement>) {
    for achievement in &newly_unlocked {
        tracing::info!(name = %achievement.name, "achievement unlocked");
    }
    if newly_unlocked.is_empty() {
        tracing::info!("no new achievements this session");
    }
}
