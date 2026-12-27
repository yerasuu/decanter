//! Raven ([mirkobrombin/raven](https://github.com/mirkobrombin/raven)) on the library's
//! [`RavenChannel`]: on Release, the nightly its project publishes, downloaded and run as it is
//! ([`nightly`]); on Testing, built in the library from [`RAVEN_COMMIT`], or from the newest commit
//! of its default branch when the owner asks for it (#1238), once the owner confirmed that commit
//! (#1067), inside a nix environment of its own ([`RECIPE`]), and run from the toolchain that built
//! it. What follows is Testing's.
//!
//! The commit Raven runs at is the pinned one unless [`CHOSEN`] names another whose build is there;
//! choosing the pinned commit removes that file, so a decanter that moves its pin takes the new one.
//!
//! The build happens where it stays, `<raven>/<commit>/`, because CMake writes absolute paths into
//! the build tree and Raven runs from it; it counts as installed only once one rename puts its
//! marker in place, after every step passed. A build cut short leaves no marker, and its folder
//! goes with it.

mod build;
mod link;
mod nightly;

use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use decanter_core::FolderGrant;
use decanter_core::runner::{Commit, Installed, Origin, Pin, Progress, Stage, Status};
use decanter_nix::{Recipe, Toolchain};

use crate::Launch;
use crate::runner::{RAVEN_COMMIT, RavenChannel, RavenHead, raven_dir};

const RECIPE: Recipe = Recipe {
    name: "raven",
    env_file: "raven.nix",
    env: include_str!("raven.nix"),
    host_check: HOST_CHECK,
};

/// What [`RECIPE`] brings, asked of the host before nix is used.
const HOST_CHECK: &str = "command -v gcc && command -v g++ && command -v cmake && command -v ninja \
     && command -v python3 && command -v pkg-config && command -v x86_64-w64-mingw32-gcc \
     && command -v x86_64-w64-mingw32-windres && command -v i686-w64-mingw32-gcc && command -v i686-w64-mingw32-windres \
     && command -v x86_64-w64-mingw32-dlltool && command -v i686-w64-mingw32-dlltool && command -v widl \
     && command -v bison && command -v patch && command -v clang && command -v clang++ && command -v gn \
     && command -v git && python3 -c 'import fontTools' \
     && pkg-config --exists libffi wayland-client wayland-protocols xkbcommon pixman-1 freetype2 libpng openssl";

/// The runtime, relative to the checkout: what the build makes and what runs programs.
const BINARY: &str = "build/native/raven";

/// In the checkout once its build finished, holding the id of the toolchain that built it.
const BUILT: &str = ".decanter-built";

const CONFIRMED: &str = "confirmed";
/// The commit chosen to run at instead of [`RAVEN_COMMIT`].
const CHOSEN: &str = "chosen";
const LOG: &str = "build.log";
const LOCK: &str = ".lock";
const TOOLCHAIN: &str = "toolchain";
/// Ends the name of a cut-short build set aside to be removed.
const TRASH: &str = ".trash";

/// Raven is only ever built from a commit; [`Commit`] already holds it to a full id.
fn commit_of(pin: &Pin) -> anyhow::Result<Commit> {
    match pin {
        Pin::Commit(commit) => Ok(commit.clone()),
        Pin::Release(_) => bail!("Raven {pin} is no commit; Raven has no releases decanter takes"),
    }
}

fn folder() -> io::Result<PathBuf> {
    raven_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the active library isn't available"))
}

fn is_built(checkout: &Path) -> bool {
    checkout.join(BUILT).is_file() && checkout.join(BINARY).is_file()
}

fn installed(commit: Commit, checkout: &Path) -> Installed {
    Installed {
        pin: Pin::Commit(commit),
        origin: Origin::Local,
        path: checkout.join(BINARY),
    }
}

/// The active library's channel, read off the async runtime's threads.
async fn channel() -> RavenChannel {
    tokio::task::spawn_blocking(RavenChannel::active)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(%err, "could not read the Raven channel; using Release");
            RavenChannel::Release
        })
}

pub(crate) fn raven_status() -> Status {
    match RavenChannel::active() {
        RavenChannel::Release => nightly::status(),
        RavenChannel::Testing => built_status(),
    }
}

/// Every finished build in the active library's Raven folder.
fn built_status() -> Status {
    let Some(entries) = raven_dir().and_then(|folder| std::fs::read_dir(folder).ok()) else {
        return Status::Absent;
    };
    let mut builds: Vec<Installed> = entries
        .flatten()
        .filter_map(|entry| {
            let commit = entry.file_name().to_str().and_then(Commit::try_new)?;
            let checkout = entry.path();
            is_built(&checkout).then(|| installed(commit, &checkout))
        })
        .collect();
    if builds.is_empty() {
        return Status::Absent;
    }
    builds.sort_by(|left, right| left.path.cmp(&right.path));
    Status::Installed(builds)
}

pub(crate) async fn raven_confirm(pin: &Pin) -> io::Result<()> {
    if channel().await == RavenChannel::Release {
        return nightly::confirm(pin);
    }
    let commit = commit_of(pin).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("{err:#}")))?;
    let folder = folder()?;
    tokio::fs::create_dir_all(&folder).await?;
    tokio::fs::write(folder.join(CONFIRMED), commit.as_str()).await?;
    tracing::info!(%commit, "Raven build confirmed by the owner");
    Ok(())
}

async fn is_confirmed(folder: &Path, commit: &Commit) -> bool {
    tokio::fs::read_to_string(folder.join(CONFIRMED))
        .await
        .is_ok_and(|confirmed| confirmed.trim() == commit.as_str())
}

pub(crate) async fn raven_prepare(pin: &Pin, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    match channel().await {
        RavenChannel::Release => nightly::prepare(pin, on_progress).await,
        RavenChannel::Testing => build(pin, on_progress).await,
    }
}

async fn build(pin: &Pin, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    let commit = commit_of(pin)?;
    let folder = folder()?;
    let checkout = folder.join(commit.as_str());
    if is_built(&checkout) {
        return Ok(installed(commit, &checkout));
    }
    if !is_confirmed(&folder, &commit).await {
        bail!("building Raven {commit} was not confirmed");
    }
    let lock = lock(&folder).await?;
    if is_built(&checkout) {
        return Ok(installed(commit, &checkout));
    }
    let leftover = Leftover(Some(checkout.clone()));
    let mut log = build::Log::create(&folder.join(LOG)).await?;
    log.line(&format!("building Raven {commit} in {}", checkout.display()))
        .await;
    on_progress(Progress {
        stage: Stage::Sources,
        received: 0,
        total: None,
        item: None,
    });
    build::clone(&checkout, &commit, &mut log).await?;
    build::patch(&checkout, &commit, &mut log).await?;
    let toolchain_dir = folder.join(TOOLCHAIN);
    let toolchain = Toolchain::resolve(&toolchain_dir, &RECIPE, |received, total| {
        on_progress(Progress {
            stage: Stage::Downloading,
            received,
            total,
            item: None,
        });
    })
    .await
    .context("getting a toolchain to build Raven")?;
    log.line(&format!("toolchain: {}", toolchain.id())).await;
    let compiled = build::compile(&toolchain, &toolchain_dir, &RECIPE, &checkout, &mut log, on_progress).await;
    if let Err(err) = compiled {
        if toolchain == Toolchain::Host
            && let Err(refused) = Toolchain::refuse_host(&toolchain_dir, &RECIPE).await
        {
            tracing::warn!(%refused, "cannot set the host's tools aside for Raven's next build");
        }
        log.line(&format!("build failed: {err:#}")).await;
        return Err(err);
    }
    mark_built(&checkout, &toolchain).await?;
    log.line("build finished").await;
    leftover.keep();
    drop(lock);
    tracing::info!(%commit, toolchain = toolchain.id(), "Raven built");
    Ok(installed(commit, &checkout))
}

/// One rename, so a build is installed whole or not at all.
async fn mark_built(checkout: &Path, toolchain: &Toolchain) -> anyhow::Result<()> {
    let part = checkout.join(format!("{BUILT}.part"));
    tokio::fs::write(&part, toolchain.id())
        .await
        .context("writing Raven's build marker")?;
    tokio::fs::rename(&part, checkout.join(BUILT))
        .await
        .context("putting Raven's build marker in place")
}

/// On Testing, builds [`RAVEN_COMMIT`] and, once it is newly in, removes the builds
/// [`raven_prune`] removes.
pub(crate) async fn raven_update(on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    if channel().await == RavenChannel::Release {
        return nightly::update(on_progress).await;
    }
    let Some(pin) = crate::runner::raven_pin() else {
        bail!("Raven's pinned commit {RAVEN_COMMIT:?} is no commit id");
    };
    let installed = build(&pin, on_progress).await?;
    prune().await;
    Ok(installed)
}

pub(crate) fn raven_in_use() -> Option<Commit> {
    match RavenChannel::active() {
        RavenChannel::Release => nightly::in_use(),
        RavenChannel::Testing => built_in_use(),
    }
}

/// The commit [`CHOSEN`] names while its build is there, else [`RAVEN_COMMIT`]. Blocking file I/O,
/// one small file.
fn built_in_use() -> Option<Commit> {
    let pinned = Commit::try_new(RAVEN_COMMIT);
    let Some(folder) = raven_dir() else {
        return pinned;
    };
    let text = match std::fs::read_to_string(folder.join(CHOSEN)) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return pinned,
        Err(err) => {
            tracing::warn!(%err, "cannot read which Raven commit was chosen; running the pinned one");
            return pinned;
        }
    };
    match Commit::try_new(text.trim()) {
        Some(commit) if is_built(&folder.join(commit.as_str())) => Some(commit),
        Some(commit) => {
            tracing::warn!(%commit, "the chosen Raven commit is not built; running the pinned one");
            pinned
        }
        None => {
            tracing::warn!("the chosen Raven commit is no commit id; running the pinned one");
            pinned
        }
    }
}

pub(crate) async fn raven_use(commit: &Commit) -> io::Result<()> {
    if channel().await == RavenChannel::Release {
        return nightly::check_use(commit);
    }
    let folder = folder()?;
    if commit.as_str() == RAVEN_COMMIT {
        remove_file(&folder.join(CHOSEN)).await?;
    } else if is_built(&folder.join(commit.as_str())) {
        let part = folder.join(format!("{CHOSEN}.part"));
        tokio::fs::write(&part, commit.as_str()).await?;
        tokio::fs::rename(&part, folder.join(CHOSEN)).await?;
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Raven {commit} is not built"),
        ));
    }
    tracing::info!(%commit, pinned = commit.as_str() == RAVEN_COMMIT, "Raven commit in use chosen");
    Ok(())
}

pub(crate) async fn raven_prune() {
    if channel().await == RavenChannel::Testing {
        prune().await;
    }
}

/// Under the build lock, so a build another decanter process runs keeps its folder; skipped,
/// and said in the log, while that lock is taken.
async fn prune() {
    let Some(folder) = raven_dir() else {
        return;
    };
    let lock = match lock(&folder).await {
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(error = %format_args!("{err:#}"), "old Raven builds left in place");
            return;
        }
    };
    remove_builds_but(&folder, &[Commit::try_new(RAVEN_COMMIT), built_in_use()]).await;
    drop(lock);
}

async fn remove_builds_but(folder: &Path, keep: &[Option<Commit>]) {
    let Ok(mut entries) = tokio::fs::read_dir(folder).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let commit = entry.file_name().to_str().and_then(Commit::try_new);
        if commit.is_none() || keep.contains(&commit) {
            continue;
        }
        let path = entry.path();
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => tracing::info!(path = %path.display(), "old Raven build removed"),
            Err(err) => tracing::warn!(path = %path.display(), %err, "cannot remove an old Raven build"),
        }
    }
}

pub(crate) async fn raven_remove(pin: &Pin) -> io::Result<()> {
    match channel().await {
        RavenChannel::Release => nightly::remove(pin).await,
        RavenChannel::Testing => remove_build(pin).await,
    }
}

/// `pin`'s build, and its choice if it was the chosen one. With the last build go the toolchain,
/// the build log and the confirmation too, so a next build asks again. The programs added to the
/// section and their prefixes are the player's and stay.
async fn remove_build(pin: &Pin) -> io::Result<()> {
    let commit = commit_of(pin).map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("{err:#}")))?;
    let folder = folder()?;
    remove_dir(&folder.join(commit.as_str())).await?;
    let chosen = tokio::fs::read_to_string(folder.join(CHOSEN)).await.ok();
    if chosen.as_deref().map(str::trim) == Some(commit.as_str()) {
        remove_file(&folder.join(CHOSEN)).await?;
    }
    tracing::info!(%commit, folder = %folder.display(), "Raven build removed");
    if matches!(built_status(), Status::Absent) {
        remove_dir(&folder.join(TOOLCHAIN)).await?;
        for name in [LOG, CONFIRMED, CHOSEN] {
            remove_file(&folder.join(name)).await?;
        }
        tracing::info!(folder = %folder.display(), "Raven removed");
    }
    Ok(())
}

/// One that is not there is already removed.
async fn remove_dir(path: &Path) -> io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// One that is not there is already removed.
async fn remove_file(path: &Path) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) async fn raven_head() -> anyhow::Result<RavenHead> {
    build::head().await
}

pub(crate) fn raven_log_path(pin: &Pin) -> Option<PathBuf> {
    if RavenChannel::active() == RavenChannel::Release {
        return None;
    }
    commit_of(pin).ok()?;
    raven_dir().map(|folder| folder.join(LOG))
}

pub(crate) async fn raven_launch(mut launch: Launch) -> anyhow::Result<Launch> {
    let channel = channel().await;
    let Some(prefix) = launch.prefix.as_ref().map(|prefix| prefix.path().to_owned()) else {
        bail!("no Raven prefix to run {} in", launch.executable.display());
    };
    tokio::fs::create_dir_all(&prefix)
        .await
        .with_context(|| format!("creating the Raven prefix {}", prefix.display()))?;
    // A program installed in the prefix starts from where it is, its own files beside it, and needs
    // nothing of the host granted.
    let is_installed = in_own_prefix(&prefix, &launch.executable).await?;
    let grant = if is_installed { None } else { grant_option(&launch)? };
    // Started from its own folder Raven grants the program that folder read and write, which is
    // what Write asks for; through the link its DLLs and the files beside it are looked for in
    // `C:\launch`, so a program granted its whole folder is better started from there.
    let program = if is_installed || launch.folder_grant == Some(FolderGrant::Write) {
        launch.executable.clone()
    } else {
        link::place(&prefix, &launch.executable).await?
    };
    // No Raven program sees the host's working directory, since its guest starts in `C:\`; the
    // prefix is used so that the program's folder is not held as one, which would keep a removable
    // drive it is on from being unmounted.
    if launch.working_directory.is_none() {
        launch.working_directory = Some(prefix.clone());
    }
    tracing::info!(
        executable = %launch.executable.display(),
        program = %program.display(),
        grant = grant.as_deref().unwrap_or_default(),
        "Raven program's host access"
    );
    match channel {
        RavenChannel::Release => nightly_command(&mut launch, &prefix, &program, grant)?,
        RavenChannel::Testing => built_command(&mut launch, &prefix, &program, grant).await?,
    }
    // Raven leaves a warm host listening for 10 s after a start, and it carries the session's
    // environment, so the session would be taken for running that long after the program exits.
    launch.env.push(("RAVEN_WARM".to_owned(), "0".to_owned()));
    tracing::debug!(
        executable = %launch.executable.display(),
        prefix = %prefix.display(),
        ?channel,
        "Raven command built"
    );
    launch.native = true;
    Ok(launch)
}

/// Raven's option granting the program what its setting asks: the folder of its executable, or with no
/// grant the executable alone, since Raven opens the program through the link in `C:\launch` and the
/// confinement would otherwise refuse the link's target.
fn grant_option(launch: &Launch) -> anyhow::Result<Option<String>> {
    let (option, path) = match launch.folder_grant {
        None => ("--grant-read", launch.executable.as_path()),
        Some(grant) => {
            let Some(folder) = launch.executable.parent() else {
                bail!("{} is in no folder to grant", launch.executable.display());
            };
            let option = match grant {
                FolderGrant::Read => "--grant-read",
                FolderGrant::Write => "--grant-write",
            };
            (option, folder)
        }
    };
    Ok(Some(format!("{option}={}", utf8(path.as_os_str())?)))
}

/// The nightly run as it was published, with no toolchain around it.
fn nightly_command(launch: &mut Launch, prefix: &Path, program: &Path, grant: Option<String>) -> anyhow::Result<()> {
    let Some(binary) = nightly::binary() else {
        bail!("Raven is not downloaded; download it in the Raven section first");
    };
    let mut args: Vec<String> = options().iter().map(|&option| option.to_owned()).collect();
    args.extend(grant);
    args.push(utf8(program.as_os_str())?);
    launch.env.push(("RAVEN_PREFIX".to_owned(), utf8(prefix.as_os_str())?));
    launch.executable = binary;
    launch.args = args;
    Ok(())
}

/// The build Raven runs at, entered through the toolchain that built it.
async fn built_command(
    launch: &mut Launch,
    prefix: &Path,
    program: &Path,
    grant: Option<String>,
) -> anyhow::Result<()> {
    let folder = folder()?;
    let Some(commit) = built_in_use() else {
        bail!("Raven's pinned commit {RAVEN_COMMIT:?} is no commit id");
    };
    let checkout = folder.join(commit.as_str());
    if !is_built(&checkout) {
        bail!("Raven is not built; build it in the Raven section first");
    }
    let toolchain_dir = folder.join(TOOLCHAIN);
    let toolchain = built_with(&toolchain_dir, &checkout).await?;
    let (script, variables) = invocation(&checkout.join(BINARY), program, prefix, grant);
    let command = toolchain
        .command(&toolchain_dir, &RECIPE, &checkout, &script)
        .await
        .context("entering Raven's toolchain")?;
    let command = command.as_std();
    let mut args = Vec::new();
    for arg in command.get_args() {
        args.push(utf8(arg)?);
    }
    for (name, value) in command.get_envs() {
        // A variable the toolchain removes is removed again by the launch itself.
        if let Some(value) = value {
            launch.env.push((utf8(name)?, utf8(value)?));
        }
    }
    for (name, value) in variables {
        launch.env.push((name.to_owned(), utf8(value.as_os_str())?));
    }
    tracing::debug!(%commit, toolchain = toolchain.id(), "Raven build entered through its toolchain");
    launch.executable = PathBuf::from(command.get_program());
    launch.args = args;
    Ok(())
}

/// How Raven is asked to run a program, in the order Raven reads its options, its prefix only from
/// `RAVEN_PREFIX` (its README and `native/main.cpp` at [`RAVEN_COMMIT`]); a `--grant-` option
/// follows them, before the program. Without `--timeout-ms` it
/// kills the program after 5 s, and without a terminal a console program's output is not passed
/// on, so the run gets Raven's longest timeout (24 h) and inherited standard streams for its log.
/// `--desktop=wayland` opens the Wayland connection only once the program shows a window; without
/// a desktop a window has nowhere to go. There is no X11 fallback since the recipe builds no X11
/// desktop; the nightly has one (`--desktop=x11` in its usage), which decanter does not ask for yet.
fn options() -> &'static [&'static str] {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        &[
            "--run-process",
            "--execution=native",
            "--timeout-ms=86400000",
            "--desktop=wayland",
            "--stdio=inherit",
        ]
    } else {
        tracing::warn!("no Wayland session: a Raven program cannot show a window");
        &[
            "--run-process",
            "--execution=native",
            "--timeout-ms=86400000",
            "--stdio=inherit",
        ]
    }
}

/// [`options`] as a script for the toolchain's shell, and the variables it and Raven read, since
/// nix-shell's `--run` passes no arguments through.
fn invocation(
    binary: &Path,
    program: &Path,
    prefix: &Path,
    grant: Option<String>,
) -> (String, Vec<(&'static str, OsString)>) {
    let mut variables = Vec::with_capacity(4);
    variables.push(("DECANTER_RAVEN", binary.as_os_str().to_owned()));
    variables.push(("DECANTER_RAVEN_EXE", program.as_os_str().to_owned()));
    variables.push(("RAVEN_PREFIX", prefix.as_os_str().to_owned()));
    let granted = grant.map_or("", |option| {
        variables.push(("DECANTER_RAVEN_GRANT", option.into()));
        " \"$DECANTER_RAVEN_GRANT\""
    });
    (
        format!(
            "exec \"$DECANTER_RAVEN\" {}{granted} \"$DECANTER_RAVEN_EXE\"",
            options().join(" ")
        ),
        variables,
    )
}

/// The toolchain the build at `checkout` came from, as its marker names it.
async fn built_with(toolchain_dir: &Path, checkout: &Path) -> anyhow::Result<Toolchain> {
    let id = tokio::fs::read_to_string(checkout.join(BUILT))
        .await
        .context("reading Raven's build marker")?;
    if id.trim() == Toolchain::Host.id() {
        return Ok(Toolchain::Host);
    }
    Toolchain::nix(toolchain_dir, &RECIPE, |_, _| {})
        .await
        .context("finding the nix that built Raven")
}

fn utf8(text: &std::ffi::OsStr) -> anyhow::Result<String> {
    match text.to_str() {
        Some(text) => Ok(text.to_owned()),
        None => bail!("{} is not UTF-8", text.display()),
    }
}

/// Takes the folder's build lock, then removes what builds cut short by a crash left behind.
async fn lock(folder: &Path) -> anyhow::Result<File> {
    tokio::fs::create_dir_all(folder)
        .await
        .context("creating the library's Raven folder")?;
    let folder = folder.to_owned();
    let locked = tokio::task::spawn_blocking(move || {
        let lock = File::create(folder.join(LOCK))?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "another decanter process is building Raven",
                ));
            }
            Err(TryLockError::Error(err)) => return Err(err),
        }
        sweep_stale(&folder);
        Ok(lock)
    })
    .await
    .context("locking the Raven folder")?;
    locked.context("locking the Raven folder")
}

/// A commit's folder without its marker is a build a crash cut short, and a folder set aside one
/// whose removal a crash cut short. Best effort, said in the log. Blocking file I/O.
fn sweep_stale(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_cut_short = Commit::try_new(&name).is_some() && !is_built(&path);
        let is_set_aside = name.starts_with('.') && name.ends_with(TRASH);
        if !is_cut_short && !is_set_aside {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => tracing::info!(path = %path.display(), "interrupted Raven build removed"),
            Err(err) => tracing::warn!(path = %path.display(), %err, "cannot remove an interrupted Raven build"),
        }
    }
}

/// The checkout of a build that ends early, a cancel dropping its future included: renamed out of
/// the way at once, so a build started right after never meets it, then removed on a thread of its
/// own since a build tree holds gigabytes.
struct Leftover(Option<PathBuf>);

impl Leftover {
    fn keep(mut self) {
        self.0 = None;
    }
}

impl Drop for Leftover {
    fn drop(&mut self) {
        let Some(checkout) = self.0.take() else {
            return;
        };
        let name = checkout.file_name().unwrap_or_default().to_string_lossy();
        let path = checkout.with_file_name(format!(".{name}.{}{TRASH}", std::process::id()));
        if let Err(err) = std::fs::rename(&checkout, &path) {
            if err.kind() != io::ErrorKind::NotFound {
                tracing::warn!(path = %checkout.display(), %err, "cannot set aside what a Raven build left");
            }
            return;
        }
        let spawned = std::thread::Builder::new()
            .name("raven-cleanup".to_owned())
            .spawn(move || {
                if let Err(err) = std::fs::remove_dir_all(&path)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    tracing::warn!(path = %path.display(), %err, "cannot remove what a Raven build left");
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(%err, "cannot start removing what a Raven build left");
        }
    }
}

/// Whether `executable` is filed inside `prefix`, as a program an installer put there is.
///
/// # Errors
/// When a file filed there is really somewhere else: whatever ran in the prefix can swap a folder
/// for a link, and nothing outside was granted to the program.
async fn in_own_prefix(prefix: &Path, executable: &Path) -> anyhow::Result<bool> {
    if !executable.starts_with(prefix) {
        return Ok(false);
    }
    let real = |path: &Path| {
        let path = path.to_owned();
        async move {
            tokio::fs::canonicalize(&path)
                .await
                .with_context(|| format!("reading {}", path.display()))
        }
    };
    if !real(executable).await?.starts_with(real(prefix).await?) {
        bail!("{} leads out of its Raven prefix", executable.display());
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[tokio::test]
    async fn a_program_in_its_own_prefix_is_told_from_one_outside() -> anyhow::Result<()> {
        let base = std::env::temp_dir().join(format!("decanter-raven-own-{}", std::process::id()));
        let prefix = base.join("prefix");
        std::fs::create_dir_all(prefix.join("drive_c/Game"))?;
        std::fs::create_dir_all(base.join("outside"))?;
        std::fs::write(prefix.join("drive_c/Game/game.exe"), "MZ")?;
        std::fs::write(base.join("outside/game.exe"), "MZ")?;
        symlink(base.join("outside"), prefix.join("drive_c/away"))?;
        assert!(in_own_prefix(&prefix, &prefix.join("drive_c/Game/game.exe")).await?);
        assert!(!in_own_prefix(&prefix, &base.join("outside/game.exe")).await?);
        // A folder the program swapped for a link would otherwise be granted from outside.
        assert!(
            in_own_prefix(&prefix, &prefix.join("drive_c/away/game.exe"))
                .await
                .is_err()
        );
        std::fs::remove_dir_all(&base)?;
        Ok(())
    }
}
