//! Release: Raven's nightly ([`RAVEN_NIGHTLY`]), the prerelease its CI rebuilds from main every
//! night and republishes under the same tag, downloaded and run as it is published: no patch, no
//! toolchain, no build. It is self-contained (its runtime, guest components, fonts and root
//! certificates, and the source and licence notes its project ships beside them), so nothing else
//! is downloaded.
//!
//! Its `SHA256SUMS` is read anew for every download, since every rebuild changes it, and the
//! tarball must match it before anything is unpacked. A download lands in `<nightly>/<revision>/`,
//! the commit its `BUILD-INFO.json` names, put there whole by one rename together with
//! [`DOWNLOADED`], which holds the tarball's SHA-256 so that an update the nightly has not changed
//! since downloads nothing. The revision it replaces is removed only after that.

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, anyhow, bail};
use decanter_core::runner::{Commit, Installed, Origin, Pin, Progress, Stage, Status};
use sha2::Sha256;

use super::remove_dir;
use crate::download::{self, Expected};
use crate::os::linux::archive::{self, Caps, Layout, Leftovers};
use crate::runner::{RAVEN_NIGHTLY, raven_nightly_dir};

const RELEASES: &str = "https://github.com/mirkobrombin/raven/releases/download";
const ASSET: &str = "raven-nightly-linux-x86_64.tar.gz";
const SUMS: &str = "SHA256SUMS";

/// The runtime, relative to the revision's folder.
const BINARY: &str = "runtime/raven";
const BUILD_INFO: &str = "BUILD-INFO.json";
/// In the revision's folder once it is in place, holding the SHA-256 of the tarball it came from.
const DOWNLOADED: &str = ".decanter-downloaded";

const WHAT: &str = "Raven's nightly";

/// Measured for the nightly of 2026-11-26: a 40 MB tarball of 385 files, 113 MB unpacked, the
/// largest 40 MB, `BUILD-INFO.json` 250 KB, `SHA256SUMS` two lines; the caps leave room for later
/// nightlies, not for another kind of archive.
const MAX_TARBALL_BYTES: u64 = 512 << 20;
const CAPS: Caps = Caps {
    entries: 4096,
    unpacked_bytes: 1 << 30,
    file_bytes: 256 << 20,
};
const MAX_SUMS_BYTES: usize = 64 << 10;
const MAX_BUILD_INFO_BYTES: u64 = 16 << 20;

/// What decanter reads of the nightly's `BUILD-INFO.json`.
#[derive(serde::Deserialize)]
struct BuildInfo {
    revision: String,
}

fn folder() -> io::Result<PathBuf> {
    raven_nightly_dir().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the active library isn't available"))
}

fn is_nightly(pin: &Pin) -> bool {
    matches!(pin, Pin::Release(tag) if tag.as_str() == RAVEN_NIGHTLY)
}

fn is_installed(dir: &Path) -> bool {
    dir.join(DOWNLOADED).is_file() && dir.join(BINARY).is_file()
}

fn installed(revision: Commit, dir: &Path) -> Installed {
    Installed {
        pin: Pin::Commit(revision),
        origin: Origin::Download,
        path: dir.join(BINARY),
    }
}

/// Every revision downloaded into the active library. Blocking file I/O.
pub(super) fn status() -> Status {
    let Some(entries) = raven_nightly_dir().and_then(|folder| std::fs::read_dir(folder).ok()) else {
        return Status::Absent;
    };
    let mut revisions: Vec<Installed> = entries
        .flatten()
        .filter_map(|entry| {
            let revision = entry.file_name().to_str().and_then(Commit::try_new)?;
            let dir = entry.path();
            is_installed(&dir).then(|| installed(revision, &dir))
        })
        .collect();
    if revisions.is_empty() {
        return Status::Absent;
    }
    revisions.sort_by(|left, right| left.path.cmp(&right.path));
    Status::Installed(revisions)
}

/// The revision downloaded last. An update keeps one; a crash between putting a new one in place and
/// removing the old one can leave two. Blocking file I/O.
pub(super) fn in_use() -> Option<Commit> {
    std::fs::read_dir(raven_nightly_dir()?)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let revision = entry.file_name().to_str().and_then(Commit::try_new)?;
            let dir = entry.path();
            let downloaded = std::fs::metadata(dir.join(DOWNLOADED)).and_then(|meta| meta.modified());
            downloaded
                .ok()
                .filter(|_| dir.join(BINARY).is_file())
                .map(|when| (when, revision))
        })
        .max_by_key(|(when, _)| *when)
        .map(|(_, revision)| revision)
}

/// [`in_use`]'s runtime. Blocking file I/O.
pub(super) fn binary() -> Option<PathBuf> {
    let revision = in_use()?;
    raven_nightly_dir().map(|folder| folder.join(revision.as_str()).join(BINARY))
}

/// Nothing to record: the nightly is downloaded from its project's own release and checked against
/// the SHA-256 that release publishes, as a runner's release is, so the section's confirmation is
/// the player's yes.
pub(super) fn confirm(pin: &Pin) -> io::Result<()> {
    if is_nightly(pin) {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Raven's Release channel downloads its {RAVEN_NIGHTLY}, not {pin}"),
        ))
    }
}

/// The nightly once one is downloaded, whichever revision; a revision only if it is there.
pub(super) async fn prepare(pin: &Pin, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    let folder = folder()?;
    match pin {
        Pin::Release(_) if is_nightly(pin) => match in_use() {
            Some(revision) => Ok(installed(revision.clone(), &folder.join(revision.as_str()))),
            None => update(on_progress).await,
        },
        Pin::Commit(revision) if is_installed(&folder.join(revision.as_str())) => {
            Ok(installed(revision.clone(), &folder.join(revision.as_str())))
        }
        Pin::Commit(revision) => bail!("Raven's nightly of {revision} is not downloaded; only the current one can be"),
        Pin::Release(_) => bail!("Raven's Release channel downloads its {RAVEN_NIGHTLY}, not {pin}"),
    }
}

/// The current nightly, downloaded unless its tarball is the one a revision here came from, then
/// every other revision removed.
pub(super) async fn update(on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    let folder = folder()?;
    tokio::fs::create_dir_all(&folder)
        .await
        .context("creating the library's folder for Raven's nightly")?;
    let lock = archive::lock(&folder, WHAT).await?;
    on_progress(Progress {
        stage: Stage::Downloading,
        received: 0,
        total: None,
        item: None,
    });
    let sha256 = published_sha256().await?;
    let (revision, dir) = match downloaded_from(&folder, &sha256).await {
        Some((revision, dir)) => {
            tracing::info!(%revision, sha256, "Raven's nightly is the one already downloaded");
            (revision, dir)
        }
        None => install(&folder, &sha256, on_progress).await?,
    };
    remove_others(&folder, &revision).await;
    drop(lock);
    Ok(installed(revision, &dir))
}

/// The tarball `sha256` names, downloaded, checked and unpacked, then put in place as its
/// revision's folder; the caller holds the folder's lock.
async fn install(
    folder: &Path,
    sha256: &str,
    on_progress: &mut dyn FnMut(Progress),
) -> anyhow::Result<(Commit, PathBuf)> {
    let pid = std::process::id();
    let tarball = folder.join(format!(".{RAVEN_NIGHTLY}.{pid}.tar.gz"));
    let staging = folder.join(format!(".{RAVEN_NIGHTLY}.{pid}.part"));
    let leftovers = Leftovers {
        what: WHAT,
        paths: vec![tarball.clone(), staging.clone()],
    };
    let url = format!("{RELEASES}/{RAVEN_NIGHTLY}/{ASSET}");
    tracing::info!(url, sha256, "downloading Raven's nightly");
    let expected = Expected {
        digest: sha256,
        size: None,
        cap: MAX_TARBALL_BYTES,
    };
    let downloaded = download::fetch::<Sha256>(
        &url,
        &tarball,
        &expected,
        download::github_releases(),
        |received, total| {
            on_progress(Progress {
                stage: Stage::Downloading,
                received,
                total,
                item: None,
            });
        },
    )
    .await;
    match downloaded {
        Ok(()) => {}
        // The nightly is rebuilt under the same tag, so a tarball and the SHA256SUMS read before it
        // can come from two builds.
        Err(download::Error::Checksum) => bail!(
            "Raven's nightly does not match the SHA-256 its {SUMS} publishes; it may have been rebuilt \
             during the download, so try again"
        ),
        Err(err) => return Err(anyhow::Error::new(err).context("downloading Raven's nightly")),
    }
    on_progress(Progress {
        stage: Stage::Unpacking,
        received: 0,
        total: None,
        item: None,
    });
    let layout = Layout {
        what: WHAT,
        top: None,
        caps: CAPS,
    };
    let unpacked = archive::unpack(&tarball, &staging, &layout).await?;
    if !unpacked.join(BINARY).is_file() {
        bail!("Raven's nightly holds no {BINARY}");
    }
    let revision = revision_of(&unpacked).await?;
    tokio::fs::write(unpacked.join(DOWNLOADED), sha256)
        .await
        .context("marking Raven's nightly as downloaded")?;
    let target = folder.join(revision.as_str());
    // A folder of this revision here came from another tarball (the nightly rebuilt at the same
    // commit) or from a move cut short, so the one just checked replaces it.
    remove_dir(&target)
        .await
        .context("removing the Raven nightly it replaces")?;
    tokio::fs::rename(&unpacked, &target)
        .await
        .context("moving Raven's nightly into place")?;
    drop(leftovers);
    tracing::info!(%revision, path = %target.display(), "Raven's nightly installed");
    Ok((revision, target))
}

/// The SHA-256 the nightly's `SHA256SUMS` gives its tarball.
async fn published_sha256() -> anyhow::Result<String> {
    let url = format!("{RELEASES}/{RAVEN_NIGHTLY}/{SUMS}");
    let fetched = download::fetch_small(&url, MAX_SUMS_BYTES, download::github_releases())
        .await
        .with_context(|| format!("reading the {SUMS} of Raven's nightly"))?;
    let Some(sums) = fetched else {
        bail!("Raven's {RAVEN_NIGHTLY} release publishes no {SUMS}");
    };
    String::from_utf8_lossy(&sums)
        .lines()
        .find_map(|line| download::checksum_of(line, ASSET))
        .ok_or_else(|| anyhow!("the {SUMS} of Raven's nightly lists no SHA-256 for {ASSET}"))
}

/// The revision whose [`DOWNLOADED`] names `sha256`.
async fn downloaded_from(folder: &Path, sha256: &str) -> Option<(Commit, PathBuf)> {
    let mut entries = tokio::fs::read_dir(folder).await.ok()?;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Some(revision) = entry.file_name().to_str().and_then(Commit::try_new) else {
            continue;
        };
        let dir = entry.path();
        let marked = tokio::fs::read_to_string(dir.join(DOWNLOADED)).await;
        if marked.is_ok_and(|text| text.trim() == sha256) && dir.join(BINARY).is_file() {
            return Some((revision, dir));
        }
    }
    None
}

/// The commit the unpacked nightly's `BUILD-INFO.json` says it was built from, which names its
/// folder, so it is held to a full commit id.
async fn revision_of(unpacked: &Path) -> anyhow::Result<Commit> {
    let path = unpacked.join(BUILD_INFO);
    let size = tokio::fs::metadata(&path)
        .await
        .with_context(|| format!("Raven's nightly holds no readable {BUILD_INFO}"))?
        .len();
    if size > MAX_BUILD_INFO_BYTES {
        bail!("Raven's nightly holds a {BUILD_INFO} of {size} bytes, more than it is known to take");
    }
    let bytes = tokio::fs::read(&path)
        .await
        .with_context(|| format!("reading the {BUILD_INFO} of Raven's nightly"))?;
    let info: BuildInfo =
        serde_json::from_slice(&bytes).with_context(|| format!("the {BUILD_INFO} of Raven's nightly"))?;
    match Commit::try_new(&info.revision) {
        Some(revision) => Ok(revision),
        None => bail!(
            "the {BUILD_INFO} of Raven's nightly names no full commit: {:?}",
            info.revision.chars().take(80).collect::<String>()
        ),
    }
}

/// Best effort, said in the log.
async fn remove_others(folder: &Path, keep: &Commit) {
    let Ok(mut entries) = tokio::fs::read_dir(folder).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let revision = entry.file_name().to_str().and_then(Commit::try_new);
        if revision.is_none() || revision.as_ref() == Some(keep) {
            continue;
        }
        let path = entry.path();
        match tokio::fs::remove_dir_all(&path).await {
            Ok(()) => tracing::info!(path = %path.display(), "old Raven nightly removed"),
            Err(err) => tracing::warn!(path = %path.display(), %err, "cannot remove an old Raven nightly"),
        }
    }
}

/// A revision, or every one for the nightly itself; with the last goes the nightly's folder. The
/// programs added to the section and their prefixes are the player's and stay.
pub(super) async fn remove(pin: &Pin) -> io::Result<()> {
    let folder = folder()?;
    match pin {
        Pin::Commit(revision) => remove_dir(&folder.join(revision.as_str())).await?,
        Pin::Release(_) if is_nightly(pin) => remove_dir(&folder).await?,
        Pin::Release(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Raven's Release channel has no {pin}"),
            ));
        }
    }
    tracing::info!(%pin, folder = %folder.display(), "Raven nightly removed");
    if matches!(status(), Status::Absent) {
        remove_dir(&folder).await?;
    }
    Ok(())
}

/// Release keeps one revision and runs it; there is nothing to choose.
pub(super) fn check_use(revision: &Commit) -> io::Result<()> {
    let is_there = raven_nightly_dir().is_some_and(|folder| is_installed(&folder.join(revision.as_str())));
    if is_there {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Raven's nightly of {revision} is not downloaded"),
        ))
    }
}
