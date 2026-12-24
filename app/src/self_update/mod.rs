//! Replaces the AppImage decanter runs from with a newer release, once its
//! minisign signature checks out against the key built in from
//! `keys/release.pub` (see build.rs). Releases are signed by hand next to
//! their tag, never by the CI, so a compromised workflow can't ship an
//! update on its own (decision #400). Anywhere else (a nix-shell, `cargo
//! run`, /nix/store) decanter doesn't rewrite itself, and Ajustes only links
//! the release page.
//!
//! An AppImage in a folder decanter can't write to gets its releases in a
//! copy of decanter's own instead (decision #1102: the user never moves or
//! re-permissions decanter's files), which it then runs.
//!
//! A release with a signed manifest for this architecture is installed file
//! by file into that folder instead (`files`): the AppImage stays the
//! launcher, and only what changed is downloaded. The whole AppImage is the
//! fallback whenever that path can't finish. Such a release is on trial
//! until it opens its window (`trial`): one that keeps failing to is rolled
//! back, and that build isn't installed again.

mod files;
mod manifest;
mod trial;

use std::borrow::Cow;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

use decanter_core::capabilities::Feature;
use minisign_verify::{PublicKey, Signature};
use rust_i18n::t;
use tokio::io::AsyncWriteExt as _;

use crate::releases::DECANTER_REPO;

const RELEASE_KEY: &str = include_str!(concat!(env!("OUT_DIR"), "/release.pub"));
/// The asset the CI uploads to every release (scripts/appimage, ci.yml).
const ASSET: &str = "Decanter-x86_64.AppImage";
const MAX_APPIMAGE: u64 = 512 * 1024 * 1024;
const MAX_SIGNATURE: usize = 4096;
/// GitHub answers a release download with a redirect to its asset storage.
const DOWNLOAD_HOSTS: [&str; 3] = [
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
/// How often the download reports progress, so the UI isn't redrawn per chunk.
const PROGRESS_STEP: u64 = 1024 * 1024;
/// Named as the keyring's application id, not `decanter`: `$XDG_DATA_HOME/decanter`
/// is the legacy folder whose leftovers Storage deletes (`migrate::remove_legacy`).
const MANAGED_DIR: &str = "dev.decanter.Decanter";
/// The tag the managed copy was installed from, beside it.
const VERSION_FILE: &str = "version";
/// Longer than any tag decanter writes, so a garbled file is read no further.
const MAX_VERSION: u64 = 64;
/// The AppImage that started decanter's own copy, so the copy can move the
/// games' desktop entries off it.
const ORIGINAL_ENV: &str = "DECANTER_ORIGINAL_APPIMAGE";

static RESTART: OnceLock<PathBuf> = OnceLock::new();

/// Whether this decanter can install a release over itself.
#[derive(Debug, Clone)]
pub enum Availability {
    /// Running from this AppImage, in a folder decanter may write to.
    AppImage(PathBuf),
    /// Releases go to decanter's own copy, `managed`: the AppImage it runs
    /// from, `original`, sits in a folder it can't write to, or is that copy
    /// (`None`).
    Managed {
        managed: PathBuf,
        original: Option<PathBuf>,
    },
    /// An AppImage it could replace, but this build carries no key to verify a release with.
    NoKey,
    /// Not an AppImage decanter can rewrite.
    Elsewhere,
}

fn in_nix_store(path: &Path) -> bool {
    path.starts_with("/nix/store")
}

/// Decided once per run, and only where the capability table offers it.
pub fn availability() -> Availability {
    static DECIDED: OnceLock<Availability> = OnceLock::new();
    DECIDED.get_or_init(decide).clone()
}

/// The AppImage this process runs from, canonical. `$APPIMAGE` is set by the
/// AppImage runtime, but anything can set it: it only counts when it names
/// an existing file outside the nix store, where the capability table
/// offers self-update.
fn running_appimage() -> Option<PathBuf> {
    if !decanter_core::platform::support(Feature::SelfUpdate).is_offered() {
        return None;
    }
    let Some(appimage) = std::env::var_os("APPIMAGE").filter(|value| !value.is_empty()) else {
        return None;
    };
    let appimage = PathBuf::from(appimage);
    let exe_in_store = std::env::current_exe().is_ok_and(|exe| in_nix_store(&exe));
    match appimage.canonicalize() {
        Ok(path) if path.is_file() && !in_nix_store(&path) && !exe_in_store => Some(path),
        Ok(path) => {
            tracing::info!(appimage = %path.display(), exe_in_store, "not an AppImage decanter can replace");
            None
        }
        Err(err) => {
            tracing::warn!(appimage = %appimage.display(), %err, "APPIMAGE names no file");
            None
        }
    }
}

/// decanter's own folder, for its copy of itself and the releases installed
/// file by file. Outside the library on purpose (docs/data-in-library.md):
/// it has to start before any library is known.
fn managed_dir() -> Option<PathBuf> {
    if !decanter_core::platform::support(Feature::SelfUpdate).is_offered() {
        return None;
    }
    dirs::data_dir().map(|dir| dir.join(MANAGED_DIR))
}

fn managed_path() -> Option<PathBuf> {
    managed_dir().map(|dir| dir.join(ASSET))
}

fn decide() -> Availability {
    let Some(appimage) = running_appimage() else {
        return Availability::Elsewhere;
    };
    let Some(dir) = appimage.parent() else {
        return Availability::Elsewhere;
    };
    let managed = managed_path();
    let is_managed = managed
        .as_deref()
        .and_then(|managed| managed.canonicalize().ok())
        .is_some_and(|managed| managed == appimage);
    let writable = !is_managed
        && crate::platform::check_writable(dir)
            .inspect_err(|err| {
                tracing::info!(dir = %dir.display(), %err, "the AppImage's folder isn't writable, releases go to decanter's own copy");
            })
            .is_ok();
    if RELEASE_KEY.is_empty() {
        tracing::info!("this build carries no release key, updates can't be verified");
        return Availability::NoKey;
    }
    if writable {
        return Availability::AppImage(appimage);
    }
    managed.map_or(Availability::Elsewhere, |managed| Availability::Managed {
        managed,
        original: (!is_managed).then_some(appimage),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum InstallError {
    #[error("no connection to GitHub: {0}")]
    Offline(String),
    #[error("release {0} has no AppImage")]
    MissingAppImage(String),
    #[error("release {0} isn't signed yet")]
    Unsigned(String),
    #[error("download failed: {0}")]
    Download(String),
    #[error("the download is larger than {limit} bytes")]
    TooLarge { limit: u64 },
    #[error("the signature file is malformed: {0}")]
    MalformedSignature(String),
    #[error("signed with a key this build doesn't trust")]
    WrongKey,
    #[error("the signature doesn't match the downloaded AppImage")]
    BadSignature,
    #[error("signed as {found:?}, expected {expected:?}")]
    WrongRelease { expected: String, found: String },
    #[error("no permission to write in {0}")]
    NoPermission(String),
    #[error("no space left in {0}")]
    DiskFull(String),
    #[error("cannot write {path}: {error}")]
    Io { path: String, error: String },
    #[error("the release key built in doesn't parse: {0}")]
    BrokenKey(String),
    #[error("the release's file manifest is invalid: {0}")]
    BadManifest(String),
    #[error("{path} doesn't match the signed manifest: {detail}")]
    Corrupt { path: String, detail: String },
    #[error("release {0} failed to start here and was rolled back")]
    RolledBack(String),
}

impl InstallError {
    pub fn localized(&self) -> Cow<'static, str> {
        match self {
            Self::Offline(_) => t!("settings.updates.errors.offline"),
            Self::MissingAppImage(tag) => t!("settings.updates.install_errors.missing_appimage", tag = tag),
            Self::Unsigned(tag) => t!("settings.updates.install_errors.unsigned", tag = tag),
            Self::Download(detail) => t!("settings.updates.install_errors.download", error = detail),
            Self::TooLarge { limit } => {
                t!(
                    "settings.updates.install_errors.too_large",
                    size = crate::format::bytes(*limit)
                )
            }
            Self::MalformedSignature(_) | Self::BadSignature => t!("settings.updates.install_errors.bad_signature"),
            Self::WrongKey => t!("settings.updates.install_errors.wrong_key"),
            Self::WrongRelease { found, .. } => t!("settings.updates.install_errors.wrong_release", found = found),
            Self::NoPermission(dir) => t!("settings.updates.install_errors.no_permission", dir = dir),
            Self::DiskFull(dir) => t!("settings.updates.install_errors.disk_full", dir = dir),
            Self::Io { path, error } => t!("settings.updates.install_errors.io", path = path, error = error),
            Self::BrokenKey(detail) => t!("settings.updates.install_errors.broken_key", error = detail),
            Self::BadManifest(_) => t!("settings.updates.install_errors.bad_manifest"),
            Self::Corrupt { path, .. } => t!("settings.updates.install_errors.corrupt", path = path),
            Self::RolledBack(tag) => t!("settings.updates.install_errors.rolled_back", tag = tag),
        }
    }
}

fn network_error(err: &reqwest::Error) -> InstallError {
    if err.is_connect() || err.is_timeout() {
        InstallError::Offline(err.to_string())
    } else {
        InstallError::Download(err.to_string())
    }
}

fn write_error(path: &Path, err: &std::io::Error) -> InstallError {
    let dir = || path.parent().unwrap_or(path).display().to_string();
    match err.kind() {
        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem => {
            InstallError::NoPermission(dir())
        }
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded | std::io::ErrorKind::FileTooLarge => {
            InstallError::DiskFull(dir())
        }
        // `ErrorKind` is non-exhaustive; every other failure is reported as it is.
        _ => InstallError::Io {
            path: path.display().to_string(),
            error: err.to_string(),
        },
    }
}

fn signature_error(err: &minisign_verify::Error) -> InstallError {
    match err {
        minisign_verify::Error::UnexpectedKeyId => InstallError::WrongKey,
        minisign_verify::Error::InvalidSignature => InstallError::BadSignature,
        minisign_verify::Error::InvalidEncoding
        | minisign_verify::Error::IoError(_)
        | minisign_verify::Error::UnexpectedAlgorithm
        | minisign_verify::Error::UnsupportedAlgorithm
        | minisign_verify::Error::UnsupportedLegacyMode => InstallError::MalformedSignature(err.to_string()),
    }
}

fn client() -> Result<reqwest::Client, InstallError> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .user_agent(concat!("decanter/", env!("CARGO_PKG_VERSION")))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            let allowed = attempt.url().scheme() == "https"
                && attempt
                    .url()
                    .host_str()
                    .is_some_and(|host| DOWNLOAD_HOSTS.contains(&host));
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if allowed {
                attempt.follow()
            } else {
                tracing::warn!(url = %attempt.url(), "release download redirected off GitHub");
                attempt.error("redirected off GitHub's release storage")
            }
        }))
        .build()
        .map_err(|err| InstallError::Download(err.to_string()))
}

/// `None` when the release has no such asset.
async fn asset(client: &reqwest::Client, tag: &str, name: &str) -> Result<Option<reqwest::Response>, InstallError> {
    let url = format!("https://github.com/{DECANTER_REPO}/releases/download/{tag}/{name}");
    let response = client.get(&url).send().await.map_err(|err| network_error(&err))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        tracing::warn!(url, "release asset not found");
        return Ok(None);
    }
    let response = response.error_for_status().map_err(|err| network_error(&err))?;
    Ok(Some(response))
}

/// Up to `limit` bytes of `response`, telling `on_chunk` each chunk's size.
async fn body(
    mut response: reqwest::Response,
    limit: u64,
    mut on_chunk: impl FnMut(u64),
) -> Result<Vec<u8>, InstallError> {
    if response.content_length().is_some_and(|len| len > limit) {
        return Err(InstallError::TooLarge { limit });
    }
    let expected = response.content_length().unwrap_or(0).min(limit);
    let mut body = Vec::with_capacity(usize::try_from(expected).unwrap_or(0));
    while let Some(chunk) = response.chunk().await.map_err(|err| network_error(&err))? {
        let len = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
        if u64::try_from(body.len()).unwrap_or(u64::MAX).saturating_add(len) > limit {
            return Err(InstallError::TooLarge { limit });
        }
        body.extend_from_slice(&chunk);
        on_chunk(len);
    }
    Ok(body)
}

/// The minisign signature published as asset `name`, as it was published.
async fn signature_text(client: &reqwest::Client, tag: &str, name: &str) -> Result<String, InstallError> {
    let Some(mut response) = asset(client, tag, name).await? else {
        return Err(InstallError::Unsigned(tag.to_owned()));
    };
    let mut text = Vec::with_capacity(1024);
    while let Some(chunk) = response.chunk().await.map_err(|err| network_error(&err))? {
        text.extend_from_slice(&chunk);
        if text.len() > MAX_SIGNATURE {
            return Err(InstallError::MalformedSignature(format!(
                "larger than {MAX_SIGNATURE} bytes"
            )));
        }
    }
    String::from_utf8(text).map_err(|err| InstallError::MalformedSignature(err.to_string()))
}

async fn signature(client: &reqwest::Client, tag: &str, name: &str) -> Result<Signature, InstallError> {
    let text = signature_text(client, tag, name).await?;
    Signature::decode(&text).map_err(|err| signature_error(&err))
}

/// Installs release `tag` file by file into decanter's own folder when it
/// has a signed manifest for this architecture, else, or when that fails
/// before the new release is switched to, its whole AppImage over
/// `appimage`. Returns what to restart into. `progress` gets the bytes
/// downloaded so far and the total, when known. A build that was rolled
/// back here is refused; another one published under the same tag is installed
/// as usual.
pub async fn install(
    tag: &str,
    appimage: &Path,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf, InstallError> {
    let key = PublicKey::decode(RELEASE_KEY).map_err(|err| InstallError::BrokenKey(err.to_string()))?;
    let client = client()?;
    match install_files(&key, &client, tag, &mut progress).await {
        Ok(Some(launcher)) => return Ok(launcher),
        Ok(None) => tracing::info!(tag, "release has no file manifest for this architecture"),
        // The whole AppImage holds the same build under another digest.
        Err(err @ InstallError::RolledBack(_)) => return Err(err),
        Err(err) => tracing::warn!(tag, error = %err, "file-level update failed, installing the whole AppImage"),
    }
    install_appimage(&key, &client, tag, appimage, progress).await?;
    Ok(appimage.to_owned())
}

/// `None` when the release has no manifest for this architecture, or this
/// decanter has no folder of its own to install into.
async fn install_files(
    key: &PublicKey,
    client: &reqwest::Client,
    tag: &str,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<Option<PathBuf>, InstallError> {
    let Some(root) = managed_dir() else {
        return Ok(None);
    };
    let Some(manifest) = manifest::fetch(client, key, tag).await? else {
        return Ok(None);
    };
    crate::platform::create_private_dir(&root)
        .await
        .map_err(|err| write_error(&root, &err))?;
    let claim = files::Claim::take(&root).await?;
    let base = files::base(&root);
    tracing::info!(tag, root = %root.display(), base = ?base, "installing decanter release file by file");
    let plan = tokio::task::spawn_blocking(move || files::plan(manifest, base.as_deref()))
        .await
        .map_err(|err| InstallError::Io {
            path: root.display().to_string(),
            error: err.to_string(),
        })?;
    let mut total = plan.download();
    let (mut done, mut reported) = (0u64, 0u64);
    progress(0, Some(total));
    let fetch = async |wanted: files::Asset<'_>| {
        let Some(response) = asset(client, tag, wanted.name).await? else {
            return Err(InstallError::Download(format!("the release has no {}", wanted.name)));
        };
        let len = response.content_length().unwrap_or(wanted.limit).min(wanted.limit);
        // Objects were counted at their limit until GitHub says their size.
        let counted = if wanted.is_planned { wanted.limit } else { 0 };
        total = total.saturating_sub(counted).saturating_add(len);
        body(response, wanted.limit, |len| {
            done = done.saturating_add(len);
            if done.saturating_sub(reported) >= PROGRESS_STEP {
                reported = done;
                progress(done, Some(total));
            }
        })
        .await
    };
    let launcher = files::build(plan, &root, &claim, fetch).await?;
    progress(done, Some(done));
    Ok(Some(launcher))
}

/// Downloads release `tag`'s AppImage next to `appimage`, verifies it and
/// renames it over `appimage`. On any failure `appimage` is left as it was
/// and the partial download removed. `progress` gets the bytes written so
/// far and the total, when GitHub sends one.
///
/// Into decanter's own copy, its folder is made private first, and the
/// `version` file goes before the rename and comes back after it, so a copy
/// whose install stopped halfway is never handed over to.
async fn install_appimage(
    key: &PublicKey,
    client: &reqwest::Client,
    tag: &str,
    appimage: &Path,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<(), InstallError> {
    tracing::info!(tag, appimage = %appimage.display(), "installing decanter release");
    let signature = signature(client, tag, &format!("{ASSET}.minisig")).await?;
    let mut verifier = key.verify_stream(&signature).map_err(|err| signature_error(&err))?;
    let Some(mut response) = asset(client, tag, ASSET).await? else {
        return Err(InstallError::MissingAppImage(tag.to_owned()));
    };
    let total = response.content_length();
    if total.is_some_and(|total| total > MAX_APPIMAGE) {
        return Err(InstallError::TooLarge { limit: MAX_APPIMAGE });
    }
    progress(0, total);

    let dir = appimage.parent().unwrap_or(appimage);
    let partial = dir.join(format!(".{ASSET}.{}.part", std::process::id()));
    let managed = managed_path().is_some_and(|managed| managed == appimage);
    if managed {
        crate::platform::create_private_dir(dir)
            .await
            .map_err(|err| write_error(&partial, &err))?;
    }
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    crate::platform::restrict_to_owner(&mut options);
    let file = options
        .open(&partial)
        .await
        .map_err(|err| write_error(&partial, &err))?;

    let written = async {
        let mut writer = tokio::io::BufWriter::with_capacity(1024 * 1024, file);
        let mut done = 0u64;
        let mut reported = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(|err| network_error(&err))? {
            done = done.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
            if done > MAX_APPIMAGE {
                return Err(InstallError::TooLarge { limit: MAX_APPIMAGE });
            }
            verifier.update(&chunk);
            writer
                .write_all(&chunk)
                .await
                .map_err(|err| write_error(&partial, &err))?;
            if done.saturating_sub(reported) >= PROGRESS_STEP {
                reported = done;
                progress(done, total);
            }
        }
        progress(done, total);
        verifier.finalize().map_err(|err| signature_error(&err))?;
        // Only authenticated once the signature verified: a valid signature
        // of an older release must not install as this one.
        let expected = format!("decanter {tag}");
        if signature.trusted_comment() != expected {
            return Err(InstallError::WrongRelease {
                expected,
                found: signature.trusted_comment().to_owned(),
            });
        }
        writer.flush().await.map_err(|err| write_error(&partial, &err))?;
        writer
            .into_inner()
            .sync_all()
            .await
            .map_err(|err| write_error(&partial, &err))?;
        if let Some(executable) = decanter_core::platform::executable_permissions() {
            tokio::fs::set_permissions(&partial, executable)
                .await
                .map_err(|err| write_error(&partial, &err))?;
        }
        if managed {
            forget_version(dir).await?;
        }
        tokio::fs::rename(&partial, appimage)
            .await
            .map_err(|err| write_error(appimage, &err))?;
        tracing::info!(tag, bytes = done, "verified release installed over the AppImage");
        Ok(())
    }
    .await;

    if let Err(err) = &written {
        tracing::warn!(tag, error = %err, "release not installed, the AppImage is unchanged");
        if let Err(remove) = tokio::fs::remove_file(&partial).await {
            tracing::warn!(partial = %partial.display(), error = %remove, "cannot remove the partial download");
        }
        return written;
    }
    if managed && let Err(err) = write_version(dir, tag).await {
        tracing::warn!(tag, error = %err, "release installed in decanter's own copy, but its version isn't recorded");
        return Err(err);
    }
    sync_dir(dir).await;
    written
}

/// A rename only survives a crash once the folder's own entry is on disk.
async fn sync_dir(dir: &Path) {
    match tokio::fs::File::open(dir).await {
        Ok(folder) => {
            if let Err(err) = folder.sync_all().await {
                tracing::warn!(dir = %dir.display(), %err, "cannot sync the folder");
            }
        }
        Err(err) => tracing::warn!(dir = %dir.display(), %err, "cannot open the folder to sync it"),
    }
}

async fn forget_version(dir: &Path) -> Result<(), InstallError> {
    let version = dir.join(VERSION_FILE);
    match tokio::fs::remove_file(&version).await {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(write_error(&version, &err)),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Written aside and renamed into place, so the hand-over never reads half a tag.
async fn write_version(dir: &Path, tag: &str) -> Result<(), InstallError> {
    let version = dir.join(VERSION_FILE);
    let partial = dir.join(format!(".{VERSION_FILE}.{}.part", std::process::id()));
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    crate::platform::restrict_to_owner(&mut options);
    let written = async {
        let mut file = options.open(&partial).await?;
        file.write_all(format!("{tag}\n").as_bytes()).await?;
        file.sync_all().await?;
        tokio::fs::rename(&partial, &version).await
    }
    .await;
    if let Err(err) = written {
        if let Err(remove) = tokio::fs::remove_file(&partial).await
            && remove.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(partial = %partial.display(), error = %remove, "cannot remove the partial version file");
        }
        return Err(write_error(&version, &err));
    }
    Ok(())
}

enum ManagedCopy {
    Absent,
    /// This process runs from it.
    Running,
    Newer {
        copy: PathBuf,
        version: (u64, u64, u64),
    },
    /// Holds a release no newer than this process.
    Stale(PathBuf),
}

/// decanter's own copy, `managed`, measured against the AppImage this
/// process runs from.
fn managed_copy(appimage: &Path, managed: &Path) -> ManagedCopy {
    let copy = match managed.canonicalize() {
        Ok(copy) => copy,
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(managed = %managed.display(), %err, "cannot read decanter's own copy");
            }
            return ManagedCopy::Absent;
        }
    };
    if copy == appimage {
        return ManagedCopy::Running;
    }
    let Some(running) = crate::releases::version(env!("CARGO_PKG_VERSION")) else {
        return ManagedCopy::Absent;
    };
    match managed_version(managed) {
        Some(installed) if installed > running => ManagedCopy::Newer {
            copy,
            version: installed,
        },
        Some(_) => ManagedCopy::Stale(copy),
        None => ManagedCopy::Absent,
    }
}

/// The release decanter's own copy was installed from, only when the copy,
/// its folder and its `version` file are this user's alone: nothing anyone
/// else could have written is ever run. `None` too while an install is
/// between its rename and its `version` file.
fn managed_version(managed: &Path) -> Option<(u64, u64, u64)> {
    let Some(dir) = managed.parent() else {
        return None;
    };
    let version = dir.join(VERSION_FILE);
    let trusted = crate::platform::is_owner_only(dir)
        && crate::platform::is_owner_only(managed)
        && managed.is_file()
        && crate::platform::is_owner_only(&version)
        && version.is_file();
    if !trusted {
        tracing::warn!(managed = %managed.display(), "decanter's own copy isn't this user's alone or has no version, not using it");
        return None;
    }
    let mut text = String::with_capacity(16);
    if let Err(err) = std::fs::File::open(&version).and_then(|file| file.take(MAX_VERSION).read_to_string(&mut text)) {
        tracing::warn!(version = %version.display(), %err, "cannot read the version of decanter's own copy");
        return None;
    }
    let parsed = text.trim().strip_prefix('v').and_then(crate::releases::version);
    if parsed.is_none() {
        tracing::warn!(version = %version.display(), text = text.trim(), "decanter's own copy has no vX.Y.Z version");
    }
    parsed
}

/// The first thing `main` does, before the arguments are parsed (a newer
/// release may take ones this one doesn't): an AppImage runs the newest
/// release decanter installed in its own folder instead, file by file or as
/// its own copy, while that is newer than itself, so the user's own menu
/// entry and the game entries written from this AppImage start the update.
/// Returns only when there's none, or it couldn't start.
///
/// A release installed file by file that ran out of failed starts is rolled back
/// first, and one that never opened its window yet is started on trial.
pub fn hand_over() {
    let (Some(appimage), Some(dir), Some(running)) = (
        running_appimage(),
        managed_dir(),
        crate::releases::version(env!("CARGO_PKG_VERSION")),
    ) else {
        return;
    };
    // Held through the `exec`, so a second decanter starting meanwhile sees this one's trial.
    let state = trial::State::lock(&dir);
    if let Some(state) = &state {
        state.recover();
    }
    let copy = match managed_copy(&appimage, &dir.join(ASSET)) {
        ManagedCopy::Newer { copy, version } => Some((version, copy)),
        ManagedCopy::Absent | ManagedCopy::Running | ManagedCopy::Stale(_) => None,
    };
    let installed = files::newer(&dir, running)
        .filter(|installed| copy.as_ref().is_none_or(|(copy, _)| installed.version >= *copy))
        .filter(|installed| state.as_ref().is_none_or(|state| state.allows(&installed.tag)));
    if let Some(installed) = installed {
        let launcher = installed.launcher;
        tracing::info!(from = %appimage.display(), to = %launcher.display(), "handing over to the release installed file by file");
        if let Some(state) = &state {
            state.begin(&installed.tag);
        }
        // `APPIMAGE` is inherited, so this AppImage stays the one entries start.
        let original = std::env::var_os(ORIGINAL_ENV).map(PathBuf::from);
        // When this fails the trial names this process, which goes on as the
        // AppImage and never opens the release's window, so the next start
        // counts it as failed.
        let err = start(&launcher, original.as_deref());
        tracing::error!(launcher = %launcher.display(), %err, "cannot start the installed release, running this AppImage");
    } else if let Some((_, copy)) = copy {
        tracing::info!(from = %appimage.display(), to = %copy.display(), "handing over to decanter's own newer copy");
        let err = start(&copy, Some(&appimage));
        tracing::error!(appimage = %copy.display(), %err, "cannot start decanter's own copy, running this AppImage");
    }
}

/// Replaces this process with `appimage`, with the same arguments, telling
/// it the AppImage it took over from, if any. Only returns when it couldn't.
fn start(appimage: &Path, original: Option<&Path>) -> std::io::Error {
    let mut command = Command::new(appimage);
    command.args(std::env::args_os().skip(1));
    // The new AppRun sets its own; inheriting ours would stack them.
    decanter_core::strip_launcher_env(&mut command);
    match original {
        Some(original) => command.env(ORIGINAL_ENV, original),
        None => command.env_remove(ORIGINAL_ENV),
    };
    crate::platform::replace_process(&mut command)
}

/// Once the libraries are known, in the window's run: the GOG games'
/// desktop entries start the AppImage this process runs from. Off the
/// original when decanter's own copy took over from it, or off that copy
/// when it's no newer than the AppImage the user opened, and then the copy
/// goes; it stays while any entry still names it.
pub async fn settle() {
    let (Some(appimage), Some(managed)) = (running_appimage(), managed_path()) else {
        return;
    };
    match managed_copy(&appimage, &managed) {
        ManagedCopy::Running => {
            let Some(original) = std::env::var_os(ORIGINAL_ENV)
                .map(PathBuf::from)
                .filter(|original| original.is_absolute() && *original != appimage)
            else {
                return;
            };
            if let Err(err) = crate::taskbar::rebind(original, appimage).await {
                tracing::warn!(%err, "some game entries still start the AppImage decanter took over from");
            }
        }
        ManagedCopy::Stale(copy) => {
            if let Err(err) = crate::taskbar::rebind(copy.clone(), appimage.clone()).await {
                tracing::warn!(%err, "some game entries still start decanter's own older copy, keeping it");
                return;
            }
            // Checked again: another decanter may have installed a newer release there since.
            if matches!(managed_copy(&appimage, &managed), ManagedCopy::Stale(_)) {
                remove_managed(&managed).await;
            }
        }
        ManagedCopy::Absent | ManagedCopy::Newer { .. } => {}
    }
}

/// The `version` file first, so a start in between finds no copy to hand over to.
async fn remove_managed(managed: &Path) {
    let version = managed.with_file_name(VERSION_FILE);
    for path in [version.as_path(), managed] {
        if let Err(err) = tokio::fs::remove_file(path).await {
            tracing::warn!(path = %path.display(), %err, "cannot remove decanter's own older copy");
            return;
        }
    }
    tracing::info!(managed = %managed.display(), "removed decanter's own copy, older than this AppImage");
}

/// Starts `appimage`, or the launcher of a release installed file by file,
/// in place of this process once decanter has gone through its normal
/// shutdown; see [`restart_if_requested`].
pub fn restart_after_quit(appimage: PathBuf) {
    if RESTART.set(appimage).is_err() {
        tracing::debug!("restart already requested");
    }
}

/// The last thing `main` does: replaces this process with the AppImage a
/// restart was asked for, with the same arguments. Returns only when there
/// was none or it couldn't be started.
pub fn restart_if_requested() {
    let Some(appimage) = RESTART.get() else {
        return;
    };
    tracing::info!(appimage = %appimage.display(), "restarting into the updated release");
    let original = running_appimage().filter(|running| appimage.canonicalize().ok().as_ref() != Some(running));
    let root = managed_dir();
    let state = root.as_deref().and_then(|root| {
        let tag = files::launcher_tag(root, appimage)?;
        let state = trial::State::lock(root)?;
        state.begin(&tag);
        Some(state)
    });
    let err = start(appimage, original.as_deref());
    drop(state);
    tracing::error!(appimage = %appimage.display(), %err, "cannot start the updated release");
}

/// Whether release `tag`'s AppImage signature is published, which the owner does by hand some
/// time after the CI made the release (decision #400): `Err(Unsigned)` until then. Only decoded:
/// [`install`] verifies it against what it downloads. Returns its text, which another build
/// published under the same tag never shares.
pub async fn signed(tag: &str) -> Result<String, InstallError> {
    let client = client()?;
    let text = signature_text(&client, tag, &format!("{ASSET}.minisig")).await?;
    Signature::decode(&text)
        .map(|_| text)
        .map_err(|err| signature_error(&err))
}

/// Once the main window is open: the release this process runs from works,
/// so its trial is over and it is the one a later trial goes back to.
pub fn confirm_start() {
    if let Some((root, tag)) = running_release()
        && let Some(state) = trial::State::lock(&root)
    {
        state.confirm(&tag);
    }
}

/// Before a command-line run, which opens no window: its start says nothing
/// about the release, so the trial waits for one that does.
pub fn leave_trial() {
    if let Some((root, tag)) = running_release()
        && let Some(state) = trial::State::lock(&root)
    {
        state.withdraw(&tag);
    }
}

/// decanter's own folder and the release installed there that this process runs.
fn running_release() -> Option<(PathBuf, String)> {
    let root = managed_dir()?;
    let tag = files::running_version(&root).filter(|tag| files::is_tag(tag))?;
    Some((root, tag))
}
