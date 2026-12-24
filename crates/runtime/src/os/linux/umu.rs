//! Fetching and caching decanter's own copy of `umu-run`.
//!
//! Not resolved off `PATH` — confirmed the hard way: a `PATH`-resolved
//! `umu-run` living under `/nix/store/...` made pressure-vessel (the
//! Steam Linux Runtime container `umu-run` shells out to) fail its own
//! architecture-detection probe on a Nix-influenced host
//! ("pressure-vessel-wrap: W: Unable to determine architecture of
//! provider / ldconfig"), which took Vulkan down with it and crashed
//! every game a few seconds in. The exact same `umu-run`, copied to a
//! plain path outside `/nix/store` and run with an otherwise identical
//! environment, doesn't hit this at all — the bug is in how
//! pressure-vessel resolves *its own* deeply Nix-store-nested symlinks, a
//! known class of issue upstream (e.g. `ValveSoftware/steam-runtime#684`),
//! not anything an env var fixes.

use std::io;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, bail};
use decanter_core::runner::{Installed, Origin, Pin, Progress, Stage, Status, Tag};
use sha2::Sha256;
use tokio::process::Command;

use crate::download::{self, Expected};
use crate::umu::{UMU_LAUNCHER_REPO, UMU_LAUNCHER_SHA256, UMU_LAUNCHER_VERSION, umu_run_path};

/// Where the download in [`umu_update`] comes from — the portable
/// zipapp asset, not a distro package, since it has to run identically
/// regardless of what's installed system-wide.
fn umu_run_download_url() -> String {
    format!(
        "https://github.com/{UMU_LAUNCHER_REPO}/releases/download/\
         {UMU_LAUNCHER_VERSION}/umu-launcher-{UMU_LAUNCHER_VERSION}-zipapp.tar"
    )
}

/// What [`umu_update`] keeps one version of in the library's `bin` folder.
const FILE_PREFIX: &str = "umu-run-";

/// The zipapp is well under a megabyte: the cap only stops a wrong or runaway download.
const MAX_ARCHIVE_BYTES: u64 = 64 << 20;

/// Every `umu-run` in the active library's `bin` folder, by version.
pub(crate) fn umu_status() -> Status {
    let Some(data_dir) = decanter_core::bootstrap::data_dir() else {
        return Status::Absent;
    };
    let Ok(entries) = std::fs::read_dir(data_dir.join("bin")) else {
        return Status::Absent;
    };
    let mut installed: Vec<Installed> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            let tag = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_prefix(FILE_PREFIX))
                .and_then(Tag::try_new)?;
            path.is_file().then_some(Installed {
                pin: Pin::Release(tag),
                origin: Origin::Download,
                path,
            })
        })
        .collect();
    if installed.is_empty() {
        return Status::Absent;
    }
    installed.sort_by(|left, right| left.path.cmp(&right.path));
    Status::Installed(installed)
}

/// Installs `umu-run` at `pin` unless it is there; only [`UMU_LAUNCHER_VERSION`] is accepted, the one
/// decanter tested a real launch against.
pub(crate) async fn umu_prepare(pin: &Pin, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    let Pin::Release(tag) = pin else {
        bail!("umu-run is downloaded from its releases, never built from {pin}");
    };
    if tag.as_str() != UMU_LAUNCHER_VERSION {
        bail!("umu-run {tag} is not the tested {UMU_LAUNCHER_VERSION}");
    }
    let path = pinned_path()?;
    if !path.is_file() {
        install(&path, on_progress).await?;
    }
    Ok(Installed {
        pin: Pin::Release(tag.clone()),
        origin: Origin::Download,
        path,
    })
}

/// Downloads and extracts `umu-run` into [`umu_run_path`] the first time
/// it's needed, and just returns that path on every call after — this
/// module's own doc explains why decanter needs its own copy rather than
/// whatever `umu-run` happens to be on `PATH`. Only [`UMU_LAUNCHER_VERSION`]
/// changing invalidates the cached copy, and the copies of other versions
/// go once the new one is in; nothing here re-checks for updates on its own.
///
/// # Errors
/// Fails if the download, extraction, or making the result executable
/// fails.
pub(crate) async fn umu_update(on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<Installed> {
    let Some(tag) = Tag::try_new(UMU_LAUNCHER_VERSION) else {
        bail!("umu-run's pinned version {UMU_LAUNCHER_VERSION:?} is no release name");
    };
    let was_installed = pinned_path()?.is_file();
    let installed = umu_prepare(&Pin::Release(tag), on_progress).await?;
    if !was_installed {
        remove_other_versions(&installed.path).await;
    }
    Ok(installed)
}

/// Removes `pin`'s copy from the active library.
pub(crate) async fn umu_remove(pin: &Pin) -> io::Result<()> {
    let Some(data_dir) = decanter_core::bootstrap::data_dir() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "the active library isn't available",
        ));
    };
    let Pin::Release(tag) = pin else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("umu-run has no build of {pin}"),
        ));
    };
    let path = data_dir.join("bin").join(format!("{FILE_PREFIX}{tag}"));
    match tokio::fs::remove_file(&path).await {
        Ok(()) => {
            tracing::info!(path = %path.display(), "umu-run removed");
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// A folder holding only `umu-run`, a link to `installed`, the copy [`umu_prepare`] returned: for a
/// tool that looks for `umu-run` on `PATH` (psport's FSR 4.1.1 recording), since decanter's copy is
/// named by its version.
pub(crate) async fn umu_on_path(installed: &Path) -> io::Result<PathBuf> {
    let (Some(bin), Some(name)) = (installed.parent(), installed.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is no umu-run copy", installed.display()),
        ));
    };
    let dir = bin.join("path");
    tokio::fs::create_dir_all(&dir).await?;
    let link = dir.join("umu-run");
    let target = Path::new("..").join(name);
    if tokio::fs::read_link(&link).await.is_ok_and(|current| current == target) {
        return Ok(dir);
    }
    match tokio::fs::remove_file(&link).await {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err),
    }
    tokio::fs::symlink(&target, &link).await?;
    Ok(dir)
}

fn pinned_path() -> anyhow::Result<PathBuf> {
    let Some(data_dir) = decanter_core::bootstrap::data_dir() else {
        bail!("the active library isn't available");
    };
    Ok(umu_run_path(&data_dir))
}

async fn install(path: &Path, on_progress: &mut dyn FnMut(Progress)) -> anyhow::Result<()> {
    if !download::is_hex_digest(UMU_LAUNCHER_SHA256, 32) {
        bail!("umu-run {UMU_LAUNCHER_VERSION} has no pinned SHA-256");
    }
    let url = umu_run_download_url();
    tracing::info!(url, "downloading umu-run");
    on_progress(Progress {
        stage: Stage::Downloading,
        received: 0,
        total: None,
        item: None,
    });

    // A fresh temp dir per attempt rather than a fixed name: two decanter
    // processes racing to download at once (unlikely, but a headless CLI
    // command and the GUI both can) must not corrupt each other's
    // in-progress extraction.
    let temp_dir =
        decanter_core::temp::private_temp_dir("umu-run").context("creating temp dir for umu-run extraction")?;
    let archive_path = temp_dir.join("umu-launcher.tar");
    let expected = Expected {
        digest: UMU_LAUNCHER_SHA256,
        size: None,
        cap: MAX_ARCHIVE_BYTES,
    };
    let downloaded = download::fetch::<Sha256>(
        &url,
        &archive_path,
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
    if let Err(err) = downloaded {
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        return Err(err).context("downloading umu-run");
    }

    on_progress(Progress {
        stage: Stage::Unpacking,
        received: 0,
        total: None,
        item: None,
    });
    // Shelled out to rather than pulling in a tar-handling crate for one
    // archive this rarely: `tar` is as close to guaranteed present on
    // Linux as `umu-run` itself needing to be.
    let status = unpack_command(&archive_path, &temp_dir)
        .status()
        .await
        .context("spawning tar to extract umu-run")?;
    if !status.success() {
        bail!("tar exited with {status} extracting umu-run");
    }

    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .context("creating the library's bin folder for umu-run")?;
    }
    tokio::fs::copy(temp_dir.join("umu").join("umu-run"), path)
        .await
        .context("installing the extracted umu-run")?;
    {
        use std::os::unix::fs::PermissionsExt as _;
        tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
            .await
            .context("making umu-run executable")?;
    }

    // Best-effort: a leftover temp dir costs disk space, not correctness.
    let _ = tokio::fs::remove_dir_all(&temp_dir).await;
    tracing::info!(path = %path.display(), "umu-run installed");
    Ok(())
}

fn unpack_command(archive: &Path, into: &Path) -> Command {
    let mut command = Command::new("tar");
    command.arg("-xf").arg(archive).arg("-C").arg(into).env("LC_ALL", "C");
    decanter_core::strip_launcher_env(command.as_std_mut());
    command
}

async fn remove_other_versions(current: &Path) {
    let Some(bin) = current.parent() else {
        return;
    };
    let Ok(mut entries) = tokio::fs::read_dir(bin).await else {
        return;
    };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let stale = path != current && entry.file_name().to_string_lossy().starts_with(FILE_PREFIX);
        if stale && let Err(err) = tokio::fs::remove_file(&path).await {
            tracing::warn!(path = %path.display(), %err, "cannot remove an old umu-run");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn unpacking_runs_tar_without_the_launcher_environment() {
        let command = unpack_command(Path::new("a.tar"), Path::new("into"));
        let envs: Vec<_> = command.as_std().get_envs().collect();
        assert!(envs.contains(&(OsStr::new("LC_ALL"), Some(OsStr::new("C")))));
        for removed in ["LD_LIBRARY_PATH", "LD_PRELOAD"] {
            assert!(envs.contains(&(OsStr::new(removed), None)), "{removed} is inherited");
        }
    }
}
