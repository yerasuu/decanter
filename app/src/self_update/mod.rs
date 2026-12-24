//! Installs newer releases of the AppImage decanter runs from, once their
//! minisign signature checks out against the key built in from
//! `keys/release.pub` (see build.rs). Releases are signed by hand next to
//! their tag, never by the CI, so a compromised workflow can't ship an
//! update on its own (decision #400). Anywhere else (a nix-shell, `cargo
//! run`, /nix/store) decanter doesn't install itself, and Ajustes only links
//! the release page.
//!
//! The AppImage the user opened is never rewritten: it stays the launcher
//! that starts the newest release in decanter's own folder (decisions #1102,
//! #1797 and #1853), so there is always one that works to go back to.
//!
//! A release with a signed manifest for this architecture is installed file
//! by file (`files`), and only what changed is downloaded; its whole AppImage
//! is the fallback whenever that path can't finish. Either way it is on trial
//! until it opens its window (`trial`): one that keeps failing to is rolled
//! back, and that build isn't installed again.
//!
//! A release published again under the version already running is another build
//! of it, and is offered like a newer one (decision #1858): the running build
//! is held against the published signature or signed manifest, never its number.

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
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;

use self::manifest::Sha256Digest;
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
/// The AppImage the user opened, for the release it hands over to: one that is
/// an AppImage itself finds its own path in `$APPIMAGE`.
const ORIGINAL_ENV: &str = "DECANTER_ORIGINAL_APPIMAGE";

static RESTART: OnceLock<PathBuf> = OnceLock::new();

/// Whether this decanter can install a release of itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Into its own folder, for the AppImage it was opened from to start.
    AppImage,
    /// An AppImage, but this build carries no key to verify a release with.
    NoKey,
    /// Not an AppImage, or there is no folder to keep its releases in.
    Elsewhere,
}

fn in_nix_store(path: &Path) -> bool {
    path.starts_with("/nix/store")
}

/// Decided once per run, and only where the capability table offers it.
pub fn availability() -> Availability {
    static DECIDED: OnceLock<Availability> = OnceLock::new();
    *DECIDED.get_or_init(decide)
}

/// The AppImage the user opened, as `$APPIMAGE` has it, also in a release
/// installed as a whole AppImage: that one's runtime names the copy in
/// decanter's own folder, which goes with a later update, so nothing outside
/// may start it.
pub fn opened_path() -> Option<PathBuf> {
    let named = |key| {
        std::env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let versions = managed_dir().map(|root| files::versions_dir(&root));
    opened_from(named("APPIMAGE")?, named(ORIGINAL_ENV), versions.as_deref())
}

fn opened_from(appimage: PathBuf, original: Option<PathBuf>, versions: Option<&Path>) -> Option<PathBuf> {
    let is_installed = |path: &Path| {
        let (Some(versions), Ok(path)) = (versions.and_then(|dir| dir.canonicalize().ok()), path.canonicalize()) else {
            return false;
        };
        path.starts_with(versions)
    };
    if !is_installed(&appimage) {
        return Some(appimage);
    }
    original
        .filter(|original| original.is_absolute() && original.is_file() && !is_installed(original))
        .or(Some(appimage))
}

/// [`opened_path`], canonical. `$APPIMAGE` is set by the AppImage runtime, but
/// anything can set it: it only counts when it names an existing file outside
/// the nix store, where the capability table offers self-update.
fn running_appimage() -> Option<PathBuf> {
    if !decanter_core::platform::support(Feature::SelfUpdate).is_offered() {
        return None;
    }
    let appimage = opened_path()?;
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

/// decanter's own folder, for the releases it installs. Outside the library on
/// purpose (docs/data-in-library.md): it has to start before any library is
/// known.
fn managed_dir() -> Option<PathBuf> {
    if !decanter_core::platform::support(Feature::SelfUpdate).is_offered() {
        return None;
    }
    dirs::data_dir().map(|dir| dir.join(MANAGED_DIR))
}

/// The one copy an older decanter kept its releases in when the AppImage's
/// folder wasn't writable. No longer written, and still started while it is the
/// newest.
fn managed_path() -> Option<PathBuf> {
    managed_dir().map(|dir| dir.join(ASSET))
}

fn decide() -> Availability {
    if running_appimage().is_none() || managed_dir().is_none() {
        return Availability::Elsewhere;
    }
    if RELEASE_KEY.is_empty() {
        tracing::info!("this build carries no release key, updates can't be verified");
        return Availability::NoKey;
    }
    Availability::AppImage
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

/// Installs release `tag` into decanter's own folder: file by file when it has
/// a signed manifest for this architecture, else, or when that fails before the
/// new release is switched to, as its whole AppImage. Returns what to restart
/// into. `progress` gets the bytes downloaded so far and the total, when known.
/// A build that was rolled back here is refused; another one published under
/// the same tag is installed as usual.
pub async fn install(tag: &str, mut progress: impl FnMut(u64, Option<u64>)) -> Result<PathBuf, InstallError> {
    let Some(root) = managed_dir() else {
        return Err(InstallError::Io {
            path: MANAGED_DIR.to_owned(),
            error: String::from("this user has no data folder"),
        });
    };
    let key = PublicKey::decode(RELEASE_KEY).map_err(|err| InstallError::BrokenKey(err.to_string()))?;
    let client = client()?;
    let by_files = match install_files(&key, &client, tag, &root, &mut progress).await {
        Ok(Some(launcher)) => Some(launcher),
        Ok(None) => {
            tracing::info!(tag, "release has no file manifest for this architecture");
            None
        }
        // The whole AppImage holds the same build under another digest.
        Err(err @ InstallError::RolledBack(_)) => return Err(err),
        Err(err) => {
            tracing::warn!(tag, error = %err, "file-level update failed, installing the whole AppImage");
            None
        }
    };
    let launcher = match by_files {
        Some(launcher) => launcher,
        None => install_appimage(&key, &client, tag, &root, progress).await?,
    };
    if is_running_version(tag)
        && let Some(opened) = running_appimage()
        && let Err(err) = files::take_over(&root, tag, &opened)
    {
        tracing::warn!(tag, %err, "cannot record that the release replaces this AppImage, it will start its own build again");
    }
    Ok(launcher)
}

fn is_running_version(tag: &str) -> bool {
    tag.strip_prefix('v') == Some(env!("CARGO_PKG_VERSION"))
}

/// A build of decanter on this disk, to be held against the one published under its tag.
enum Held {
    /// The version folder of a release installed file by file.
    Files(PathBuf),
    AppImage(PathBuf),
}

/// The build kept as `versions/<tag>`.
fn installed_build(root: &Path, tag: &str) -> Option<Held> {
    let version = files::version_dir(root, tag);
    let launcher = version.join(manifest::LAUNCHER);
    if version.join("usr").is_dir() {
        Some(Held::Files(version))
    } else {
        launcher.is_file().then_some(Held::AppImage(launcher))
    }
}

/// Whether `held` is the build published under `tag`, whose AppImage `signature` signs. A build
/// installed by files counts as the published one when the release has no manifest to tell.
async fn is_published(held: Held, key: &PublicKey, tag: &str, signature: &str) -> Result<bool, InstallError> {
    let worker_error = |err: tokio::task::JoinError| InstallError::Io {
        path: String::from("update worker"),
        error: err.to_string(),
    };
    match held {
        Held::Files(version) => {
            let Some(manifest) = manifest::fetch(&client()?, key, tag).await? else {
                return Ok(true);
            };
            tokio::task::spawn_blocking(move || files::is_build(&version, manifest))
                .await
                .map_err(worker_error)
        }
        Held::AppImage(path) => {
            let signature = Signature::decode(signature).map_err(|err| signature_error(&err))?;
            let (key, tag) = (key.clone(), tag.to_owned());
            tokio::task::spawn_blocking(move || is_signed_by(&key, &signature, &tag, &path))
                .await
                .map_err(worker_error)?
        }
    }
}

/// Whether `signature` is of the file at `path`, as release `tag`; blocking.
fn is_signed_by(key: &PublicKey, signature: &Signature, tag: &str, path: &Path) -> Result<bool, InstallError> {
    let mut verifier = key.verify_stream(signature).map_err(|err| signature_error(&err))?;
    let mut file = std::fs::File::open(path).map_err(|err| write_error(path, &err))?;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(|err| write_error(path, &err))?;
        let Some(chunk) = buffer.get(..read).filter(|chunk| !chunk.is_empty()) else {
            break;
        };
        verifier.update(chunk);
    }
    match verifier.finalize() {
        Ok(()) => check_release(signature, tag).map(|()| true),
        Err(minisign_verify::Error::InvalidSignature) => Ok(false),
        Err(err) => Err(signature_error(&err)),
    }
}

/// Which build a published release would take the place of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// One of an older version.
    Older,
    /// One of the release's own version, so only another build of it is an update.
    SameVersion,
}

/// Whether release `tag`, whose published AppImage signature is `signature` ([`signed`]), is an update
/// for this decanter: not when it is the very build that runs, nor one that was rolled back here.
/// Nothing is trusted by this answer, since [`install`] verifies all it downloads.
pub async fn is_update(tag: &str, signature: &str, over: Over) -> Result<bool, InstallError> {
    let Some(root) = managed_dir() else {
        return Ok(over == Over::Older);
    };
    let running = match over {
        Over::Older => None,
        Over::SameVersion => match running_build(&root) {
            Some(running) => Some(running),
            None => return Ok(false),
        },
    };
    let key = PublicKey::decode(RELEASE_KEY).map_err(|err| InstallError::BrokenKey(err.to_string()))?;
    is_update_over(running, &root, &key, tag, signature).await
}

async fn is_update_over(
    running: Option<Held>,
    root: &Path,
    key: &PublicKey,
    tag: &str,
    signature: &str,
) -> Result<bool, InstallError> {
    if let Some(running) = running
        && is_published(running, key, tag, signature).await?
    {
        return Ok(false);
    }
    let is_bad = files::build_of(root, tag).is_some_and(|build| trial::is_bad(root, build));
    let vetoed = if is_bad { installed_build(root, tag) } else { None };
    Ok(match vetoed {
        Some(vetoed) => !is_published(vetoed, key, tag, signature).await?,
        None => true,
    })
}

fn running_build(root: &Path) -> Option<Held> {
    match running_release() {
        Some((_, tag)) => installed_build(root, &tag),
        None => running_appimage().map(Held::AppImage),
    }
}

/// Whether this process is a release decanter installed. Any other AppImage of a release's version may
/// be one its user built, which nothing should replace unasked.
pub fn is_installed_release() -> bool {
    running_release().is_some()
}

/// `None` when the release has no manifest for this architecture.
async fn install_files(
    key: &PublicKey,
    client: &reqwest::Client,
    tag: &str,
    root: &Path,
    progress: &mut impl FnMut(u64, Option<u64>),
) -> Result<Option<PathBuf>, InstallError> {
    let Some(manifest) = manifest::fetch(client, key, tag).await? else {
        return Ok(None);
    };
    crate::platform::create_private_dir(root)
        .await
        .map_err(|err| write_error(root, &err))?;
    let claim = files::Claim::take(root).await?;
    let base = files::base(root);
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
    let launcher = files::build(plan, root, &claim, fetch).await?;
    progress(done, Some(done));
    Ok(Some(launcher))
}

/// Downloads release `tag`'s AppImage, verifies it and installs it as the
/// launcher of its version folder. On any failure what was installed is left as
/// it was and the partial download removed. `progress` gets the bytes written
/// so far and the total, when GitHub sends one.
async fn install_appimage(
    key: &PublicKey,
    client: &reqwest::Client,
    tag: &str,
    root: &Path,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf, InstallError> {
    tracing::info!(tag, root = %root.display(), "installing decanter release as a whole AppImage");
    crate::platform::create_private_dir(root)
        .await
        .map_err(|err| write_error(root, &err))?;
    let claim = files::Claim::take(root).await?;
    let signature = signature(client, tag, &format!("{ASSET}.minisig")).await?;
    let Some(mut response) = asset(client, tag, ASSET).await? else {
        return Err(InstallError::MissingAppImage(tag.to_owned()));
    };
    let total = response.content_length();
    if total.is_some_and(|total| total > MAX_APPIMAGE) {
        return Err(InstallError::TooLarge { limit: MAX_APPIMAGE });
    }
    progress(0, total);
    let next = async || response.chunk().await.map_err(|err| network_error(&err));
    files::install_tree(root, tag, None, &claim, async |staging| {
        let out = staging.join(manifest::LAUNCHER);
        store_appimage(key, &signature, tag, &out, next, |done| progress(done, total)).await
    })
    .await
}

/// Writes the AppImage `next` yields to `out`, executable, and returns its
/// sha256 once it is signed as release `tag`.
async fn store_appimage<C: AsRef<[u8]>>(
    key: &PublicKey,
    signature: &Signature,
    tag: &str,
    out: &Path,
    mut next: impl AsyncFnMut() -> Result<Option<C>, InstallError>,
    mut progress: impl FnMut(u64),
) -> Result<Sha256Digest, InstallError> {
    let mut verifier = key.verify_stream(signature).map_err(|err| signature_error(&err))?;
    let mut hasher = Sha256::new();
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true);
    crate::platform::restrict_to_owner(&mut options);
    let file = options.open(out).await.map_err(|err| write_error(out, &err))?;
    let mut writer = tokio::io::BufWriter::with_capacity(1024 * 1024, file);
    let (mut done, mut reported) = (0u64, 0u64);
    while let Some(chunk) = next().await? {
        let chunk = chunk.as_ref();
        done = done.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if done > MAX_APPIMAGE {
            return Err(InstallError::TooLarge { limit: MAX_APPIMAGE });
        }
        verifier.update(chunk);
        hasher.update(chunk);
        writer.write_all(chunk).await.map_err(|err| write_error(out, &err))?;
        if done.saturating_sub(reported) >= PROGRESS_STEP {
            reported = done;
            progress(done);
        }
    }
    progress(done);
    verifier.finalize().map_err(|err| signature_error(&err))?;
    check_release(signature, tag)?;
    writer.flush().await.map_err(|err| write_error(out, &err))?;
    writer
        .into_inner()
        .sync_all()
        .await
        .map_err(|err| write_error(out, &err))?;
    if let Some(executable) = decanter_core::platform::executable_permissions() {
        tokio::fs::set_permissions(out, executable)
            .await
            .map_err(|err| write_error(out, &err))?;
    }
    tracing::info!(tag, bytes = done, "release AppImage verified");
    Ok(Sha256Digest::new(hasher.finalize().into()))
}

/// Only once `signature` verified, which is what authenticates its comment: a
/// valid signature of an older release must not pass as this one's.
fn check_release(signature: &Signature, tag: &str) -> Result<(), InstallError> {
    let expected = format!("decanter {tag}");
    if signature.trusted_comment() == expected {
        return Ok(());
    }
    Err(InstallError::WrongRelease {
        expected,
        found: signature.trusted_comment().to_owned(),
    })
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
/// else could have written is ever run. `None` too when an install was left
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
/// release decanter installed in its own folder instead, while that is newer
/// than itself or another build installed over it, so the user's own menu entry and the game entries written from
/// this AppImage start the update. Returns only when there's none, or it
/// couldn't start.
///
/// A release that ran out of failed starts is rolled back first, and one that
/// never opened its window yet is started on trial.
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
    let installed = files::newer(&dir, running, &appimage)
        .filter(|installed| copy.as_ref().is_none_or(|(copy, _)| installed.version >= *copy))
        .filter(|installed| state.as_ref().is_none_or(|state| state.allows(&installed.tag)));
    if let Some(installed) = installed {
        let launcher = installed.launcher;
        tracing::info!(from = %appimage.display(), to = %launcher.display(), "handing over to the installed release");
        if let Some(state) = &state {
            state.begin(&installed.tag);
        }
        // When this fails the trial names this process, which goes on as the
        // AppImage and never opens the release's window, so the next start
        // counts it as failed.
        let err = start(&launcher, opened_path().as_deref());
        tracing::error!(launcher = %launcher.display(), %err, "cannot start the installed release, running this AppImage");
    } else if let Some((_, copy)) = copy {
        tracing::info!(from = %appimage.display(), to = %copy.display(), "handing over to decanter's own newer copy");
        let err = start(&copy, Some(&appimage));
        tracing::error!(appimage = %copy.display(), %err, "cannot start decanter's own copy, running this AppImage");
    }
}

/// Replaces this process with `launcher`, with the same arguments, telling it
/// the AppImage the user `opened`, which stays the one the games' entries start.
/// Only returns when it couldn't.
fn start(launcher: &Path, opened: Option<&Path>) -> std::io::Error {
    let mut command = Command::new(launcher);
    command.args(std::env::args_os().skip(1));
    // The new AppRun sets its own; inheriting ours would stack them.
    decanter_core::strip_launcher_env(&mut command);
    if let Some(opened) = opened {
        // Both: only a whole AppImage's runtime sets `APPIMAGE` again, to itself.
        command.env("APPIMAGE", opened).env(ORIGINAL_ENV, opened);
    }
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

/// Starts `launcher`, of an installed release, in place of this process once
/// decanter has gone through its normal shutdown; see [`restart_if_requested`].
pub fn restart_after_quit(launcher: PathBuf) {
    if RESTART.set(launcher).is_err() {
        tracing::debug!("restart already requested");
    }
}

/// The last thing `main` does: replaces this process with the release a
/// restart was asked for, with the same arguments. Returns only when there
/// was none or it couldn't be started.
pub fn restart_if_requested() {
    let Some(launcher) = RESTART.get() else {
        return;
    };
    tracing::info!(launcher = %launcher.display(), "restarting into the updated release");
    let root = managed_dir();
    let state = root.as_deref().and_then(|root| {
        let tag = files::launcher_tag(root, launcher)?;
        let state = trial::State::lock(root)?;
        state.begin(&tag);
        Some(state)
    });
    let err = start(launcher, opened_path().as_deref());
    drop(state);
    tracing::error!(launcher = %launcher.display(), %err, "cannot start the updated release");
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

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    const TAG: &str = "v9.0.0";
    /// Made for these tests only; its secret half is gone.
    const KEY: &str = "RWQrw9xcmSdiG7ZMfwQ6RA7rIoGTFoZ80KzEgJXVqdy7Ys4HQHoPwdda";
    const FIRST: &str = "untrusted comment: signature from minisign secret key\n\
        RUQrw9xcmSdiG+XoHSzU/buQGTQcD66hMTemQQNJfxwDnvo6LUTWyxN+rprDknCTsbYFFE8sMNxreu29uu+nKDK5FBrwd2MvQw8=\n\
        trusted comment: decanter v9.0.0\n\
        tI6r0XAnSAkUYo6TEuX8ja9ClHtJQ1GMC/pgCYkIeW2RjqZeuQsFtsjiQqSmpIpzB5AP+xe1JamiLEmWUij0Bw==\n";
    const SECOND: &str = "untrusted comment: signature from minisign secret key\n\
        RUQrw9xcmSdiG80gZUH9dUIlyW/WGDBGyIb8LrTte6Ues2qRa38dBuoYcSbjGVSjFbGstUh0XHQTYhobfgHYmK/Zrw43p11SzAE=\n\
        trusted comment: decanter v9.0.0\n\
        uAqMR/amCVzWgq1H89wpLf0dAKLNlobnE+xh78IvEGAqcC66hWuwRAHJaQ4ECP2kRFttL35nGNeLxtHmLNLRBw==\n";

    async fn install_whole(root: &Path, tag: &str, content: &[u8], signature: &str) -> Result<PathBuf, InstallError> {
        let key = PublicKey::from_base64(KEY).map_err(|err| signature_error(&err))?;
        let signature = Signature::decode(signature).map_err(|err| signature_error(&err))?;
        let claim = files::Claim::take(root).await?;
        let mut chunks = content.chunks(4);
        let next = async || Ok(chunks.next());
        files::install_tree(root, tag, None, &claim, async |staging| {
            let out = staging.join(manifest::LAUNCHER);
            store_appimage(&key, &signature, tag, &out, next, |_| {}).await
        })
        .await
    }

    #[tokio::test]
    async fn a_whole_appimage_is_verified_and_rolls_back_like_any_release() -> Result<(), InstallError> {
        let root = std::env::temp_dir().join(format!("decanter-whole-{}", std::process::id()));
        crate::platform::create_private_dir(&root)
            .await
            .map_err(|err| write_error(&root, &err))?;
        let tampered = install_whole(&root, TAG, b"tampered", FIRST).await;
        let renamed = install_whole(&root, "v9.0.1", b"first build", FIRST).await;
        let refused = files::newer(&root, (0, 0, 1), Path::new("")).is_none();
        let installed = install_whole(&root, TAG, b"first build", FIRST).await;
        let launcher = files::newer(&root, (0, 0, 1), Path::new("")).map(|release| release.launcher);
        for _ in 0..3 {
            trial::fail_start(&root, TAG);
        }
        let rolled_back = files::current_tag(&root);
        let same = install_whole(&root, TAG, b"first build", FIRST).await;
        let again = install_whole(&root, TAG, b"second build", SECOND).await;
        let content = again.as_ref().ok().and_then(|launcher| std::fs::read(launcher).ok());
        std::fs::remove_dir_all(&root).map_err(|err| write_error(&root, &err))?;

        assert!(matches!(tampered, Err(InstallError::BadSignature)));
        assert!(matches!(renamed, Err(InstallError::WrongRelease { .. })));
        assert!(refused);
        assert_eq!(Some(installed?), launcher);
        assert_eq!(rolled_back, None);
        assert!(matches!(same, Err(InstallError::RolledBack(_))));
        assert_eq!(content.as_deref(), Some(b"second build".as_slice()));
        Ok(())
    }

    #[tokio::test]
    async fn another_build_of_the_running_version_is_offered_once_and_never_after_a_veto() -> Result<(), InstallError> {
        const RUNNING: (u64, u64, u64) = (9, 0, 0);
        let root = std::env::temp_dir().join(format!("decanter-republished-{}", std::process::id()));
        crate::platform::create_private_dir(&root)
            .await
            .map_err(|err| write_error(&root, &err))?;
        let key = PublicKey::from_base64(KEY).map_err(|err| signature_error(&err))?;
        let opened = root.join("Decanter.AppImage");
        let write = |content: &[u8]| std::fs::write(&opened, content).map_err(|err| write_error(&opened, &err));
        let offered = async |running: &Path, signature: &str| {
            is_update_over(Some(Held::AppImage(running.to_owned())), &root, &key, TAG, signature).await
        };
        write(b"first build")?;

        let same = offered(&opened, FIRST).await?;
        let regenerated = offered(&opened, SECOND).await?;
        let launcher = install_whole(&root, TAG, b"second build", SECOND).await?;
        let before = files::newer(&root, RUNNING, &opened).is_some();
        files::take_over(&root, TAG, &opened).map_err(|err| write_error(&root, &err))?;
        let started = files::newer(&root, RUNNING, &opened).map(|release| release.launcher);
        let after_installing = offered(&launcher, SECOND).await?;
        for _ in 0..3 {
            trial::fail_start(&root, TAG);
        }
        let rolled_back = files::newer(&root, RUNNING, &opened).is_none();
        let vetoed = offered(&opened, SECOND).await?;
        let vetoed_as_newer = is_update_over(None, &root, &key, TAG, SECOND).await?;
        let another = is_update_over(None, &root, &key, TAG, FIRST).await?;
        install_whole(&root, TAG, b"first build", FIRST).await?;
        files::take_over(&root, TAG, &opened).map_err(|err| write_error(&root, &err))?;
        write(b"downloaded again by hand")?;
        let kept = files::newer(&root, RUNNING, &opened).is_none();
        std::fs::remove_dir_all(&root).map_err(|err| write_error(&root, &err))?;

        assert!(!same);
        assert!(regenerated);
        assert!(!before);
        assert_eq!(started, Some(launcher));
        assert!(!after_installing);
        assert!(rolled_back);
        assert!(!vetoed);
        assert!(!vetoed_as_newer);
        assert!(another);
        assert!(kept);
        Ok(())
    }

    #[test]
    fn a_whole_release_is_opened_from_the_appimage_that_started_it() -> std::io::Result<()> {
        let base = std::env::temp_dir().join(format!("decanter-opened-{}", std::process::id()));
        let (versions, opened) = (base.join("versions"), base.join("Decanter.AppImage"));
        let installed = versions.join(TAG).join(manifest::LAUNCHER);
        std::fs::create_dir_all(versions.join(TAG))?;
        std::fs::write(&installed, b"")?;
        std::fs::write(&opened, b"")?;
        let from = |appimage: &Path, original: Option<&Path>| {
            opened_from(appimage.to_owned(), original.map(Path::to_owned), Some(&versions))
        };
        let answers = [
            from(&installed, Some(&opened)),
            from(&opened, Some(&base.join("stale"))),
            from(&installed, Some(&base.join("gone"))),
        ];
        std::fs::remove_dir_all(&base)?;

        assert_eq!(answers, [Some(opened.clone()), Some(opened), Some(installed)]);
        Ok(())
    }
}
