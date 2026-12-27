//! The Raven section's state (decision #1069): the library's Raven channel; on Release, the nightly
//! Raven's project publishes, downloaded once the player confirms it; on Testing, Raven's builds in
//! the active library, each built only when the player confirms it, at the pinned commit or at the
//! newest commit of Raven's branch once a check asked for it (#1238), and which one runs; and the
//! Windows programs of the active profile that run with it.
//!
//! Created the first time the section opens or a file is dropped on it, and kept after that, so a
//! build or download outlives switching to another section. Cancelling one is dropping its task: a
//! build's tools end with their process group, a download's files go with it
//! ([`decanter_runtime::runner`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use decanter_core::runner::{Commit, Pin, Progress, Runner, Stage};
use decanter_core::{FolderGrant, InstalledGame};
use decanter_ps::paths;
use decanter_runtime::runner::{self, RavenChannel, RavenHead};
use futures::StreamExt as _;
use futures::channel::mpsc;
use gpui::{App, AppContext as _, AsyncApp, Context, Entity, Global, Task, WeakEntity};

use super::AppState;
use crate::i18n::Text;
use crate::raven::installer::{self, Pending};
use crate::runners;

/// The end of a failed build's log the section shows; the whole of it is in the file.
const SHOWN_LINES: usize = 12;

/// What a build or a download gets: a commit built here (Testing), or the nightly (Release), whose
/// commit is known only once it is downloaded.
#[derive(Clone, PartialEq, Eq)]
pub enum Target {
    Build(Commit),
    Nightly,
}

/// A finished build or a downloaded nightly: its commit and what its folder takes on disk, once
/// measured.
pub struct Built {
    pub commit: Commit,
    pub size: Option<u64>,
}

pub struct Raven {
    profile_id: Option<String>,
    programs: Vec<InstalledGame>,
    /// The ids of the programs that live in their own prefix.
    installed: HashSet<String>,
    /// The installations whose program is still to be picked, the running ones included.
    installs: Vec<Pending>,
    /// The installer picked, waiting for the player's yes, and what it may do with its folder.
    installer: Option<(PathBuf, FolderGrant)>,
    /// The installation whose delete waits for the confirmation.
    confirming_discard: Option<String>,
    /// The installed program whose removal waits for the confirmation.
    confirming_forget: Option<String>,
    /// The folder of the build or nightly Raven runs, while it is there.
    folder: Option<PathBuf>,
    /// Read off the UI thread with what is built.
    channel: Option<RavenChannel>,
    built: Vec<Built>,
    /// The commit Raven runs at, which may not be built.
    in_use: Option<Commit>,
    /// The branch's newest commit, from the last check.
    head: Option<Result<RavenHead, Text>>,
    checking: bool,
    /// What the section asks the confirmation for.
    confirming: Option<Target>,
    /// The confirmation the section asks for before removing Raven.
    confirming_remove: bool,
    /// The build whose delete waits for the confirmation.
    confirming_delete: Option<Commit>,
    /// The build or download running, which dropping stops.
    building: Option<(Target, Task<()>)>,
    progress: Option<Progress>,
    removing: bool,
    error: Option<Text>,
    /// The build log, read with what is built, while it is there.
    log: Option<PathBuf>,
    /// The end of the build log after a failed build.
    log_tail: Vec<String>,
    /// What the latest add, drop or removal did, a line per file, and whether any failed.
    notice: Option<(Vec<Text>, bool)>,
}

struct RavenGlobal(Entity<Raven>);

impl Global for RavenGlobal {}

impl Raven {
    pub fn get(cx: &mut App) -> Entity<Self> {
        if let Some(global) = cx.try_global::<RavenGlobal>() {
            return global.0.clone();
        }
        let session = AppState::get(cx).session.clone();
        let raven = cx.new(|cx| {
            cx.observe(&session, |this: &mut Self, _, cx| this.sync_profile(cx))
                .detach();
            let mut this = Self {
                profile_id: None,
                programs: Vec::new(),
                installed: HashSet::new(),
                installs: Vec::new(),
                installer: None,
                confirming_discard: None,
                confirming_forget: None,
                folder: None,
                channel: None,
                built: Vec::new(),
                in_use: None,
                head: None,
                checking: false,
                confirming: None,
                confirming_remove: false,
                confirming_delete: None,
                building: None,
                progress: None,
                removing: false,
                error: None,
                log: None,
                log_tail: Vec::new(),
                notice: None,
            };
            this.sync_profile(cx);
            this.reload(cx);
            this
        });
        cx.set_global(RavenGlobal(raven.clone()));
        raven
    }

    pub fn programs(&self) -> &[InstalledGame] {
        &self.programs
    }

    pub fn is_installed(&self, id: &str) -> bool {
        self.installed.contains(id)
    }

    pub fn installs(&self) -> &[Pending] {
        &self.installs
    }

    pub fn installer(&self) -> Option<(&Path, FolderGrant)> {
        self.installer.as_ref().map(|(path, grant)| (path.as_path(), *grant))
    }

    pub fn confirming_discard(&self) -> Option<&str> {
        self.confirming_discard.as_deref()
    }

    pub fn confirming_forget(&self) -> Option<&str> {
        self.confirming_forget.as_deref()
    }

    pub fn folder(&self) -> Option<&Path> {
        self.folder.as_deref()
    }

    pub const fn profile_id(&self) -> Option<&String> {
        self.profile_id.as_ref()
    }

    pub const fn channel(&self) -> Option<RavenChannel> {
        self.channel
    }

    pub fn built(&self) -> &[Built] {
        &self.built
    }

    pub const fn in_use(&self) -> Option<&Commit> {
        self.in_use.as_ref()
    }

    /// The build Raven runs, when it is there.
    pub fn in_use_built(&self) -> Option<&Built> {
        self.built
            .iter()
            .find(|built| Some(&built.commit) == self.in_use.as_ref())
    }

    pub fn is_built(&self, commit: &Commit) -> bool {
        self.built.iter().any(|built| &built.commit == commit)
    }

    pub const fn head(&self) -> Option<&Result<RavenHead, Text>> {
        self.head.as_ref()
    }

    pub const fn is_checking(&self) -> bool {
        self.checking
    }

    pub const fn confirming(&self) -> Option<&Target> {
        self.confirming.as_ref()
    }

    pub const fn is_confirming_remove(&self) -> bool {
        self.confirming_remove
    }

    pub const fn confirming_delete(&self) -> Option<&Commit> {
        self.confirming_delete.as_ref()
    }

    pub fn building(&self) -> Option<&Target> {
        self.building.as_ref().map(|(target, _)| target)
    }

    pub const fn is_building(&self) -> bool {
        self.building.is_some()
    }

    pub const fn progress(&self) -> Option<&Progress> {
        self.progress.as_ref()
    }

    pub const fn is_removing(&self) -> bool {
        self.removing
    }

    pub const fn error(&self) -> Option<&Text> {
        self.error.as_ref()
    }

    pub fn log_tail(&self) -> &[String] {
        &self.log_tail
    }

    pub const fn notice(&self) -> Option<&(Vec<Text>, bool)> {
        self.notice.as_ref()
    }

    pub fn log(&self) -> Option<&Path> {
        self.log.as_deref()
    }

    /// Makes `channel` the library's; never while a build, a download or a removal runs, since
    /// each works on the channel it started on.
    pub fn set_channel(&self, channel: RavenChannel, cx: &mut Context<Self>) {
        if self.channel == Some(channel) || self.building.is_some() || self.removing {
            return;
        }
        cx.spawn(async move |this, cx| {
            let saved = cx.background_spawn(async move { channel.save() }).await;
            let _ = this.update(cx, |this, cx| {
                match saved {
                    Ok(()) => {
                        tracing::info!(?channel, "Raven channel changed");
                        this.channel = Some(channel);
                        this.error = None;
                    }
                    Err(err) => {
                        tracing::warn!(?channel, %err, "could not save the Raven channel");
                        this.error = Some(Text::new("raven.channel.save_error").arg("error", err));
                    }
                }
                this.confirming = None;
                this.confirming_remove = false;
                this.confirming_delete = None;
                this.head = None;
                this.log_tail.clear();
                cx.notify();
            });
            reload(&this, cx).await;
        })
        .detach();
    }

    fn sync_profile(&mut self, cx: &mut Context<Self>) {
        let active = AppState::get(cx).session.read(cx).active_profile.clone();
        if active != self.profile_id {
            self.profile_id = active;
            self.installer = None;
            self.confirming_discard = None;
            self.confirming_forget = None;
            self.reload_programs(cx);
        }
    }

    fn reload_programs(&mut self, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.clone() else {
            self.programs.clear();
            self.installed.clear();
            self.installs.clear();
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let (programs, installed, installs) = cx
                .background_spawn(async move {
                    let programs = crate::raven::list(&profile_id);
                    let installed = programs
                        .iter()
                        .filter(|program| crate::raven::is_installed(program))
                        .map(|program| program.game_id.clone())
                        .collect();
                    let installs = runner::raven_dir()
                        .map(|raven| installer::pending(&raven, &profile_id))
                        .unwrap_or_default();
                    (programs, installed, installs)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.programs = programs;
                this.installed = installed;
                this.installs = installs;
                cx.notify();
            });
        })
        .detach();
    }

    /// What is built, read from disk, with the build's size measured off the UI thread.
    pub fn reload(&mut self, cx: &mut Context<Self>) {
        self.reload_programs(cx);
        cx.spawn(async move |this, cx| reload(&this, cx).await).detach();
    }

    /// Asks Raven's repository for its branch's newest commit; only when the player presses the
    /// section's check, never on its own.
    pub fn check(&mut self, cx: &mut Context<Self>) {
        if self.checking {
            return;
        }
        self.checking = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let head = runner::raven_head().await.map_err(|err| {
                tracing::warn!(error = %format_args!("{err:#}"), "could not ask Raven's repository for its branch");
                Text::new("raven.update.check_error").arg("error", format!("{err:#}"))
            });
            if let Ok(head) = &head {
                tracing::info!(branch = %head.branch, commit = %head.commit, "Raven's branch checked");
            }
            let _ = this.update(cx, |this, cx| {
                this.checking = false;
                this.head = Some(head);
                cx.notify();
            });
        })
        .detach();
    }

    /// The section's Compilar for a commit, or Descargar for the nightly: the confirmation comes
    /// first, every time, since it says what the build or the download fetches and takes.
    pub fn ask_build(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.building.is_none() && !self.removing {
            self.confirming = Some(target);
            self.confirming_remove = false;
            self.confirming_delete = None;
            self.error = None;
            cx.notify();
        }
    }

    pub fn cancel_confirm(&mut self, cx: &mut Context<Self>) {
        self.confirming = None;
        cx.notify();
    }

    pub fn ask_remove(&mut self, cx: &mut Context<Self>) {
        if self.building.is_none() && !self.removing {
            self.confirming_remove = true;
            self.confirming = None;
            self.confirming_delete = None;
            self.error = None;
            cx.notify();
        }
    }

    pub fn cancel_remove(&mut self, cx: &mut Context<Self>) {
        self.confirming_remove = false;
        cx.notify();
    }

    /// The player's yes, recorded before the build or the download starts.
    pub fn confirm_build(&mut self, cx: &mut Context<Self>) {
        if let Some(target) = self.confirming.take() {
            self.start(target, cx);
        }
    }

    /// The nightly's Actualizar: what the player confirmed when it was first downloaded, fetched
    /// again as it is published now.
    pub fn update_nightly(&mut self, cx: &mut Context<Self>) {
        if self.confirming.is_none() {
            self.start(Target::Nightly, cx);
        }
    }

    fn start(&mut self, target: Target, cx: &mut Context<Self>) {
        if self.building.is_some() || self.removing {
            cx.notify();
            return;
        }
        self.progress = None;
        self.error = None;
        self.log_tail.clear();
        let task = cx.spawn({
            let target = target.clone();
            async move |this, cx| build(&this, &target, cx).await
        });
        self.building = Some((target, task));
        cx.notify();
    }

    /// Stops the build or the download: its task goes, and with it the build's tools and its
    /// folder, or the download's files.
    pub fn stop_build(&mut self, cx: &mut Context<Self>) {
        if let Some((target, task)) = self.building.take() {
            tracing::info!(
                nightly = target == Target::Nightly,
                "Raven build or download stopped by the player"
            );
            drop(task);
            self.progress = None;
            self.error = Some(Text::new(match target {
                Target::Build(_) => "raven.build.stopped",
                Target::Nightly => "raven.nightly.stopped",
            }));
            cx.notify();
            self.reload(cx);
        }
    }

    /// Removes every build of Raven and, with the last, its toolchain, or every nightly downloaded;
    /// never while a program runs or a build runs.
    pub fn remove_build(&mut self, cx: &mut Context<Self>) {
        self.confirming_remove = false;
        // The build in use goes last, so a removal cut short leaves Raven runnable.
        let mut commits: Vec<Commit> = self.built.iter().map(|built| built.commit.clone()).collect();
        commits.sort_by_key(|commit| Some(commit) == self.in_use.as_ref());
        self.remove(commits, cx);
    }

    /// Makes `commit`'s build the one Raven runs from the next launch on.
    pub fn use_build(&mut self, commit: &Commit, cx: &mut Context<Self>) {
        if self.building.is_some() || self.removing {
            return;
        }
        let commit = commit.clone();
        cx.spawn(async move |this, cx| {
            let chosen = runner::raven_use(&commit).await;
            if let Err(err) = &chosen {
                tracing::warn!(%commit, %err, "could not choose the Raven build to run");
            }
            let _ = this.update(cx, |this, cx| {
                this.error = chosen.err().map(|err| Text::new("raven.errors.use").arg("error", err));
                cx.notify();
            });
            reload(&this, cx).await;
        })
        .detach();
    }

    pub fn ask_delete(&mut self, commit: &Commit, cx: &mut Context<Self>) {
        if self.building.is_none() && !self.removing {
            self.confirming_delete = Some(commit.clone());
            self.confirming = None;
            self.confirming_remove = false;
            self.error = None;
            cx.notify();
        }
    }

    pub fn cancel_delete(&mut self, cx: &mut Context<Self>) {
        self.confirming_delete = None;
        cx.notify();
    }

    /// Deletes a build that is not the one in use.
    pub fn delete_build(&mut self, cx: &mut Context<Self>) {
        let Some(commit) = self.confirming_delete.take() else {
            return;
        };
        if self.in_use.as_ref() == Some(&commit) {
            cx.notify();
            return;
        }
        self.remove(vec![commit], cx);
    }

    fn remove(&mut self, commits: Vec<Commit>, cx: &mut Context<Self>) {
        let background = AppState::get(cx).background.read(cx);
        if self
            .programs
            .iter()
            .map(|program| &program.game_id)
            .chain(self.installs.iter().map(|install| &install.id))
            .any(|id| background.is_running(id))
        {
            self.error = Some(Text::new("raven.errors.remove_running"));
            cx.notify();
            return;
        }
        if self.building.is_some() || self.removing {
            return;
        }
        self.removing = true;
        self.error = None;
        cx.notify();
        let root = paths::active();
        cx.spawn(async move |this, cx| {
            let mut failed = None;
            for commit in commits {
                if let Err(err) = runners::remove(&root, Runner::Raven, &Pin::Commit(commit.clone())).await {
                    tracing::warn!(%commit, %err, "could not remove a Raven build");
                    failed = Some(err.text());
                    break;
                }
            }
            let _ = this.update(cx, |this, cx| {
                this.removing = false;
                this.log_tail.clear();
                this.error = failed;
                cx.notify();
            });
            reload(&this, cx).await;
        })
        .detach();
    }

    /// Adds each Windows program among `paths` to the active profile, and says what came of it.
    pub fn add(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let Some(profile_id) = self.profile_id.clone() else {
            self.notice = Some((vec![Text::new("external.drop.no_profile")], true));
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            let outcome = cx
                .background_spawn(async move {
                    paths
                        .iter()
                        .map(|path| {
                            let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                            (file, crate::raven::add(&profile_id, path))
                        })
                        .collect::<Vec<_>>()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = notice(outcome);
                this.reload_programs(cx);
            });
        })
        .detach();
    }

    /// How much of its folder the program may reach, from its next start.
    pub fn set_folder_grant(&mut self, id: &str, grant: Option<FolderGrant>, cx: &mut Context<Self>) {
        let (Some(profile_id), id) = (self.profile_id.clone(), id.to_owned()) else {
            return;
        };
        cx.spawn(async move |this, cx| {
            let saved = cx
                .background_spawn(async move { crate::raven::set_folder_grant(&profile_id, &id, grant) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = saved.err().map(|err| (vec![err], true));
                this.reload_programs(cx);
            });
        })
        .detach();
    }

    /// Keeps the installer picked until the player says to run it.
    pub fn choose_installer(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.installer = Some((path, FolderGrant::Read));
        self.notice = None;
        cx.notify();
    }

    pub fn set_installer_grant(&mut self, grant: FolderGrant, cx: &mut Context<Self>) {
        if let Some((_, chosen)) = &mut self.installer {
            *chosen = grant;
            cx.notify();
        }
    }

    pub fn cancel_installer(&mut self, cx: &mut Context<Self>) {
        self.installer = None;
        cx.notify();
    }

    /// Runs the picked installer in a new prefix and waits for it. A prefix nothing was written to
    /// is forgotten; any other stays listed until the player picks its program or deletes it.
    pub fn run_installer(&mut self, cx: &mut Context<Self>) {
        let (Some(profile_id), Some((path, grant))) = (self.profile_id.clone(), self.installer.take()) else {
            return;
        };
        let Some(raven) = runner::raven_dir() else {
            self.fail(Text::new("raven.errors.no_library"), cx);
            return;
        };
        cx.notify();
        cx.spawn(async move |this, cx| {
            let begun = cx
                .background_spawn({
                    let (raven, profile_id) = (raven.clone(), profile_id.clone());
                    async move { installer::begin(&raven, &profile_id, &path) }
                })
                .await;
            let begun = match begun {
                Ok(begun) => begun,
                Err(err) => {
                    let _ = this.update(cx, |this, cx| this.fail(err, cx));
                    return;
                }
            };
            let _ = this.update(cx, Self::reload_programs);
            let name = begun
                .installer
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let executable = begun.installer.to_string_lossy().into_owned();
            let mut program = crate::raven::manifest(&profile_id, &begun.id, name, executable);
            program.folder_grant = Some(grant);
            let background = cx.update(|cx| AppState::get(cx).background.clone());
            crate::launch::install(profile_id.clone(), program, background.clone(), cx).await;
            let id = begun.id;
            let why = background.read_with(cx, |background, cx| {
                background
                    .runs
                    .get(&id)
                    .and_then(|job| job.read(cx).lines.back().cloned())
            });
            let forgotten = cx
                .background_spawn(async move { installer::discard_if_empty(&raven, &profile_id, &id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if forgotten {
                    let why = why.unwrap_or_default();
                    this.fail(Text::new("raven.install.not_started").arg("error", why), cx);
                }
                this.reload_programs(cx);
            });
        })
        .detach();
    }

    /// Adds the program the player picked in installation `id`.
    pub fn adopt(&mut self, id: &str, executable: PathBuf, cx: &mut Context<Self>) {
        let (Some(profile_id), Some(raven), id) = (self.profile_id.clone(), runner::raven_dir(), id.to_owned()) else {
            return;
        };
        if self.is_install_busy(&profile_id, &id, cx) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let adopted = cx
                .background_spawn(async move { installer::adopt(&raven, &profile_id, &id, &executable) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = Some(match adopted {
                    Ok(program) => (vec![Text::new("raven.programs.added").arg("name", program.name)], false),
                    Err(err) => (vec![err], true),
                });
                this.reload_programs(cx);
            });
        })
        .detach();
    }

    pub fn ask_discard(&mut self, id: &str, cx: &mut Context<Self>) {
        self.confirming_discard = Some(id.to_owned());
        cx.notify();
    }

    pub fn cancel_discard(&mut self, cx: &mut Context<Self>) {
        self.confirming_discard = None;
        cx.notify();
    }

    /// Deletes the installation the player confirmed, never while something runs in its prefix.
    pub fn discard(&mut self, cx: &mut Context<Self>) {
        let (Some(profile_id), Some(raven), Some(id)) = (
            self.profile_id.clone(),
            runner::raven_dir(),
            self.confirming_discard.take(),
        ) else {
            return;
        };
        if self.is_install_busy(&profile_id, &id, cx) {
            return;
        }
        cx.spawn(async move |this, cx| {
            let discarded = cx
                .background_spawn(async move { installer::discard(&raven, &profile_id, &id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = discarded.err().map(|err| (vec![err], true));
                this.reload_programs(cx);
            });
        })
        .detach();
    }

    /// Whether the installer of `id`, or something it left, still runs, said in the notice.
    fn is_install_busy(&mut self, profile_id: &str, id: &str, cx: &mut Context<Self>) -> bool {
        let is_busy = AppState::get(cx).background.read(cx).is_running(id) || crate::launch::is_running(profile_id, id);
        if is_busy {
            self.fail(Text::new("raven.install.errors.running"), cx);
        }
        is_busy
    }

    fn fail(&mut self, error: Text, cx: &mut Context<Self>) {
        self.notice = Some((vec![error], true));
        cx.notify();
    }

    pub fn ask_forget(&mut self, id: &str, cx: &mut Context<Self>) {
        self.confirming_forget = Some(id.to_owned());
        cx.notify();
    }

    pub fn cancel_forget(&mut self, cx: &mut Context<Self>) {
        self.confirming_forget = None;
        cx.notify();
    }

    /// Forgets the program and its prefix; never while it runs.
    pub fn remove_program(&mut self, id: &str, cx: &mut Context<Self>) {
        self.confirming_forget = None;
        let (Some(profile_id), id) = (self.profile_id.clone(), id.to_owned()) else {
            return;
        };
        if AppState::get(cx).background.read(cx).is_running(&id) {
            self.notice = Some((vec![Text::new("raven.errors.remove_running")], true));
            cx.notify();
            return;
        }
        cx.spawn(async move |this, cx| {
            let removed = cx
                .background_spawn(async move { crate::raven::remove(&profile_id, &id) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.notice = removed.err().map(|err| (vec![err], true));
                this.reload_programs(cx);
            });
        })
        .detach();
    }
}

/// A line per file: what it was added as, or why it was refused.
fn notice(outcome: Vec<(String, Result<InstalledGame, Text>)>) -> Option<(Vec<Text>, bool)> {
    let is_error = outcome.iter().any(|(_, result)| result.is_err());
    let lines: Vec<Text> = outcome
        .into_iter()
        .map(|(file, result)| match result {
            Ok(program) => Text::new("raven.programs.added").arg("name", program.name),
            Err(reason) => Text::new("external.drop.refused.line")
                .arg("file", file)
                .text("reason", reason),
        })
        .collect();
    (!lines.is_empty()).then_some((lines, is_error))
}

async fn reload(this: &WeakEntity<Raven>, cx: &mut AsyncApp) {
    let root = paths::active();
    let (channel, built, in_use, log, in_use_folder) = cx
        .background_spawn(async move {
            let channel = RavenChannel::active();
            // The folder a commit's files are in: a build's checkout and its build tree, or a
            // downloaded nightly.
            let folder = match channel {
                RavenChannel::Release => runner::raven_nightly_dir(),
                RavenChannel::Testing => runner::raven_dir(),
            };
            let status = runners::status(&root, Runner::Raven).await;
            let built = status
                .installed()
                .iter()
                .filter_map(|installed| match &installed.pin {
                    Pin::Commit(commit) => Some(commit.clone()),
                    Pin::Release(_) => None,
                })
                .map(|commit| {
                    let size = folder
                        .as_ref()
                        .and_then(|folder| decanter_core::directory_size(&folder.join(commit.as_str())).ok());
                    Built { commit, size }
                })
                .collect();
            let log = log_path(&root).filter(|log| log.is_file());
            let in_use = runner::raven_in_use();
            let in_use_folder = folder
                .zip(in_use.as_ref())
                .map(|(folder, commit)| folder.join(commit.as_str()))
                .filter(|folder| folder.is_dir());
            (channel, built, in_use, log, in_use_folder)
        })
        .await;
    let _ = this.update(cx, |this, cx| {
        this.channel = Some(channel);
        this.built = built;
        this.in_use = in_use;
        this.log = log;
        this.folder = in_use_folder;
        cx.notify();
    });
}

/// The build log, one for every commit, where there is a library to keep it in and the channel
/// builds. Blocking: reads the channel.
fn log_path(root: &paths::Root) -> Option<PathBuf> {
    runner::raven_pin().and_then(|pin| runners::log_path(root, Runner::Raven, &pin))
}

/// What was just built is what runs, and the build it replaces goes ([`runner::raven_prune`]); a
/// nightly's update removes the one it replaces itself.
async fn build(this: &WeakEntity<Raven>, target: &Target, cx: &mut AsyncApp) {
    let (sender, mut receiver) = mpsc::unbounded::<Progress>();
    let shown = this.clone();
    let _shown = cx.spawn(async move |cx| {
        while let Some(progress) = receiver.next().await {
            let _ = shown.update(cx, |this, cx| {
                this.progress = Some(progress);
                cx.notify();
            });
        }
    });
    // A step per Ninja step or mebibyte, since a download reports every chunk.
    let mut last = None;
    let mut report = move |progress: Progress| {
        let step = (
            core::mem::discriminant(&progress.stage),
            match progress.stage {
                Stage::Downloading => progress.received >> 20,
                Stage::Unpacking
                | Stage::Verifying
                | Stage::Sources
                | Stage::Configuring
                | Stage::Compiling
                | Stage::Assembling => progress.received,
            },
        );
        if last != Some(step) {
            last = Some(step);
            let _ = sender.unbounded_send(progress);
        }
    };
    let root = paths::active();
    let (error, log_tail) = match target {
        Target::Build(commit) => build_commit(root, commit, &mut report, cx).await,
        Target::Nightly => (download_nightly(&root, &mut report).await, Vec::new()),
    };
    // Reloaded before `building` is cleared: dropping that task is dropping this one.
    reload(this, cx).await;
    let _ = this.update(cx, |this, cx| {
        this.building = None;
        this.progress = None;
        this.error = error;
        this.log_tail = log_tail;
        cx.notify();
    });
}

async fn adopt(commit: &Commit) -> Option<Text> {
    if let Err(err) = runner::raven_use(commit).await {
        tracing::warn!(%commit, %err, "Raven built, but could not be chosen to run");
        return Some(Text::new("raven.errors.use").arg("error", err));
    }
    runner::raven_prune().await;
    None
}

/// The player's yes recorded, then the build; why it failed and the end of its log if it did.
async fn build_commit(
    root: paths::Root,
    commit: &Commit,
    report: &mut dyn FnMut(Progress),
    cx: &AsyncApp,
) -> (Option<Text>, Vec<String>) {
    let pin = Pin::Commit(commit.clone());
    let built = match runners::confirm(&root, Runner::Raven, &pin).await {
        Ok(()) => runners::prepare(&root, Runner::Raven, &pin, report, &mut |_| {}).await,
        Err(err) => Err(err),
    };
    match built {
        Ok(_) => (adopt(commit).await, Vec::new()),
        Err(err) => {
            tracing::warn!(error = %err, "Raven build failed");
            let log = cx.background_spawn(async move { log_path(&root) }).await;
            (Some(err.text()), log_tail(log).await)
        }
    }
}

/// Confirmed, since the nightly records no confirmation of its own, then fetched as it is published
/// now.
async fn download_nightly(root: &paths::Root, report: &mut dyn FnMut(Progress)) -> Option<Text> {
    let Some(pin) = runner::raven_nightly_pin() else {
        tracing::error!(tag = runner::RAVEN_NIGHTLY, "Raven's nightly is no release tag");
        return Some(Text::new("raven.nightly.failed").arg("error", runner::RAVEN_NIGHTLY));
    };
    let downloaded = match runners::confirm(root, Runner::Raven, &pin).await {
        Ok(()) => runners::update(root, Runner::Raven, report, &mut |_| {}).await,
        Err(err) => Err(err),
    };
    let Err(err) = downloaded else {
        return None;
    };
    tracing::warn!(error = %err, "Raven's nightly download failed");
    Some(match err {
        runners::Error::Prepare(_, err) => Text::new("raven.nightly.failed").arg("error", format!("{err:#}")),
        err => err.text(),
    })
}

async fn log_tail(log: Option<PathBuf>) -> Vec<String> {
    let Some(path) = log else {
        return Vec::new();
    };
    let Ok(text) = tokio::fs::read_to_string(&path).await else {
        return Vec::new();
    };
    let mut tail: Vec<String> = text.lines().rev().take(SHOWN_LINES).map(str::to_owned).collect();
    tail.reverse();
    tail
}
