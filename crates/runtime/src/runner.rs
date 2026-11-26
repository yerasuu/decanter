//! Getting the runners this crate owns onto the machine: the same functions
//! on every system, each answered by the system's own part under `os/`.
//!
//! psport and AnyPS5 are `decanter_ps`'s (`decanter_ps::runner`): asked here, they answer as the PS
//! builds' feature says and refuse everything else.
//!
//! Cancelling is dropping the future. A preparation installs nothing unless
//! every step before it passed, and is a no-op for what is already there. A
//! runner built from a [`Pin::Commit`] runs code nobody vetted for decanter,
//! so it is built only once that commit was [`confirm`]ed.
//!
//! Raven answers for the library's [`RavenChannel`]: on Release, what it installs, lists, runs and
//! removes is the nightly its project publishes; on Testing, the builds made here.

use std::io;
use std::path::PathBuf;

use anyhow::bail;

use decanter_core::capabilities::{Feature, Support};
use decanter_core::runner::{Commit, Installed, Pin, Progress, Runner, Status, Tag};
use decanter_core::{Db, platform};

use crate::Launch;
use crate::os;

/// Why Steam's Proton builds are only listed: Steam and umu own `compatibilitytools.d`.
const UMU_INSTALLS_PROTON: &str = "Proton builds are installed by umu at launch or by the user, not by decanter";
const PS_PREPARES_PORTS: &str = "psport and AnyPS5 are prepared by decanter-ps";

/// The commit of [mirkobrombin/raven](https://github.com/mirkobrombin/raven) decanter builds on
/// Testing, the one its build was tried at (2026-11-26); bumped only after a build at the new one
/// was tried.
pub const RAVEN_COMMIT: &str = "db2fa95c93871cd2f0d48fc541997c7593f50d82";

/// The rolling prerelease of Raven's repository that its CI republishes every night from its main
/// branch, which Release downloads.
pub const RAVEN_NIGHTLY: &str = "nightly";

/// Which Raven a library runs, chosen in the Raven section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RavenChannel {
    /// [`RAVEN_NIGHTLY`], downloaded as its project publishes it.
    Release,
    /// Built here from [`RAVEN_COMMIT`] or a newer commit of its branch, with decanter's patch.
    Testing,
}

impl RavenChannel {
    /// The active library's. Blocking database read: off the UI thread. A library whose database
    /// can't be read gets the default, Release.
    #[must_use]
    #[inline]
    pub fn active() -> Self {
        match Db::open_active().and_then(|db| db.raven_testing()) {
            Ok(true) => Self::Testing,
            Ok(false) => Self::Release,
            Err(err) => {
                tracing::warn!(%err, "could not read the Raven channel; using Release");
                Self::Release
            }
        }
    }

    /// Makes `self` the active library's. Blocking database write: off the UI thread.
    ///
    /// # Errors
    ///
    /// Fails if there is no active library or its database cannot be written.
    #[inline]
    pub fn save(self) -> decanter_core::Result<()> {
        Db::open_active()?.set_raven_testing(self == Self::Testing)
    }
}

/// Everything of Raven's in the active library: its builds, toolchain and build log, the nightly's
/// folder, and the prefix and manifest of each program it runs.
#[must_use]
#[inline]
pub fn raven_dir() -> Option<PathBuf> {
    decanter_core::bootstrap::data_dir().map(|data_dir| data_dir.join("runners").join("raven"))
}

/// Where Release keeps the nightly, a folder per revision it was built from.
#[must_use]
#[inline]
pub fn raven_nightly_dir() -> Option<PathBuf> {
    raven_dir().map(|folder| folder.join(RAVEN_NIGHTLY))
}

/// Raven's [`RAVEN_COMMIT`] as a pin; `None` only if that constant were no commit id.
#[must_use]
#[inline]
pub fn raven_pin() -> Option<Pin> {
    Commit::try_new(RAVEN_COMMIT).map(Pin::Commit)
}

/// [`RAVEN_NIGHTLY`] as a pin, what Release prepares; `None` only if that constant were no tag.
#[must_use]
#[inline]
pub fn raven_nightly_pin() -> Option<Pin> {
    Tag::try_new(RAVEN_NIGHTLY).map(Pin::Release)
}

/// The default branch of Raven's repository and its newest commit, as the remote listed them and
/// checked to be a branch name and a full commit id.
#[derive(Clone, Debug)]
pub struct RavenHead {
    pub branch: String,
    pub commit: Commit,
}

/// Asks Raven's repository for its default branch's newest commit. Network, so only on the
/// owner's request.
///
/// # Errors
///
/// Fails if this system has no Raven, git cannot be run, the remote does not answer in time, or
/// its answer names no usable branch or commit.
#[inline]
pub async fn raven_head() -> anyhow::Result<RavenHead> {
    os::raven_head().await
}

/// The commit Raven runs at.
///
/// On Testing, the one chosen with [`raven_use`] while its build is
/// there, else [`RAVEN_COMMIT`]; on Release, the revision the nightly downloaded was built from,
/// `None` while there is none. `None` where there is no Raven. Blocking: reads the channel.
#[must_use]
#[inline]
pub fn raven_in_use() -> Option<Commit> {
    os::raven_in_use()
}

/// Makes `commit`'s build the one Raven runs at from the next launch.
///
/// [`RAVEN_COMMIT`] goes back to the pin. On Release there is one revision to run and nothing to choose.
///
/// # Errors
///
/// Fails if this system has no Raven, `commit` is not [`RAVEN_COMMIT`] and is not built (on
/// Release, not downloaded), or the choice cannot be written.
#[inline]
pub async fn raven_use(commit: &Commit) -> io::Result<()> {
    os::raven_use(commit).await
}

/// Removes the builds a new build replaces.
///
/// Those of every commit but [`RAVEN_COMMIT`] and the one in use; on Release, where [`update`] removes the revision it replaces, it
/// does nothing. Best effort, said in the log.
#[inline]
pub async fn raven_prune() {
    os::raven_prune().await;
}

#[must_use]
#[inline]
pub const fn support(runner: Runner) -> Support {
    match runner {
        Runner::Umu | Runner::Proton | Runner::GeProton => platform::support(Feature::Proton),
        Runner::Raven => platform::support(Feature::Raven),
        Runner::Psport | Runner::AnyPs5 => platform::support(Feature::PsBuilds),
    }
}

/// What is installed, read from disk only.
#[must_use]
#[inline]
pub fn status(runner: Runner) -> Status {
    match runner {
        Runner::Umu => os::umu_status(),
        Runner::Proton => os::proton_status(),
        Runner::GeProton => os::ge_proton_status(),
        Runner::Raven => os::raven_status(),
        Runner::Psport | Runner::AnyPs5 => Status::Unsupported,
    }
}

/// Records the owner's yes to building `pin`, which [`prepare`] asks for
/// before it builds a [`Pin::Commit`]; a release, checked when it is
/// downloaded against its pin or the hash it publishes (Raven's nightly),
/// needs none.
///
/// # Errors
///
/// Fails if this system cannot get the runner, `pin` is not a commit, or the
/// confirmation cannot be written.
#[inline]
pub async fn confirm(runner: Runner, pin: &Pin) -> io::Result<()> {
    match runner {
        Runner::Umu | Runner::Proton | Runner::GeProton => Ok(()),
        Runner::Raven => os::raven_confirm(pin).await,
        Runner::Psport | Runner::AnyPs5 => Err(io::Error::new(io::ErrorKind::Unsupported, PS_PREPARES_PORTS)),
    }
}

/// Installs `pin` unless it is there already.
///
/// # Errors
///
/// Fails if this system cannot get the runner, `pin` is not one decanter
/// tested it at, or a download or install step fails.
#[inline]
pub async fn prepare(runner: Runner, pin: &Pin, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    match runner {
        Runner::Umu => os::umu_prepare(pin, on_progress).await,
        Runner::Proton => bail!(UMU_INSTALLS_PROTON),
        Runner::GeProton => os::ge_proton_prepare(pin, on_progress).await,
        Runner::Raven => os::raven_prepare(pin, on_progress).await,
        Runner::Psport | Runner::AnyPs5 => bail!(PS_PREPARES_PORTS),
    }
}

/// Brings the runner to the version decanter wants, which for a pinned one
/// is its pin rather than the newest release, and only then removes the
/// versions it replaces.
///
/// # Errors
///
/// As [`prepare`].
#[inline]
pub async fn update(runner: Runner, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    match runner {
        Runner::Umu => os::umu_update(on_progress).await,
        Runner::Proton => bail!(UMU_INSTALLS_PROTON),
        Runner::GeProton => os::ge_proton_update(on_progress).await,
        Runner::Raven => os::raven_update(on_progress).await,
        Runner::Psport | Runner::AnyPs5 => bail!(PS_PREPARES_PORTS),
    }
}

/// Removes `pin`; one that is not there is already removed.
///
/// With Raven's last
/// build go its toolchain, its build log, the confirmation and the choice; on
/// Release, `pin` is a downloaded revision, or the nightly itself for all of them.
///
/// # Errors
///
/// Fails if this system cannot get the runner or the files cannot be removed.
#[inline]
pub async fn remove(runner: Runner, pin: &Pin) -> io::Result<()> {
    match runner {
        Runner::Umu => os::umu_remove(pin).await,
        Runner::Proton => Err(io::Error::new(io::ErrorKind::Unsupported, UMU_INSTALLS_PROTON)),
        Runner::GeProton => os::ge_proton_remove(pin).await,
        Runner::Raven => os::raven_remove(pin).await,
        Runner::Psport | Runner::AnyPs5 => Err(io::Error::new(io::ErrorKind::Unsupported, PS_PREPARES_PORTS)),
    }
}

/// The log of the last build of `pin`; `None` for a runner that is only
/// ever downloaded (Raven on Release), or where there is no library to keep
/// it in. Blocking for Raven: reads the channel.
#[must_use]
#[inline]
pub fn log_path(runner: Runner, pin: &Pin) -> Option<PathBuf> {
    match runner {
        Runner::Umu | Runner::Proton | Runner::GeProton | Runner::Psport | Runner::AnyPs5 => None,
        Runner::Raven => os::raven_log_path(pin),
    }
}

/// The Linux program that runs a Windows program under Raven.
///
/// `launch`, of a Windows program in its Raven prefix ([`Launch::prefix`]), turned into the
/// Linux program that runs it under Raven, with its session named after that prefix: the nightly
/// as it was published on Release, inside the toolchain that built Raven on Testing.
///
/// # Errors
///
/// Fails if this system has no Raven, none is built or downloaded, `launch` has no prefix, or a
/// path in it is not UTF-8.
#[inline]
pub async fn raven_launch(launch: Launch) -> anyhow::Result<Launch> {
    os::raven_launch(launch).await
}
