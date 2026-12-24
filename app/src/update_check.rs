//! Looks for decanter's own new releases while it runs, as the active library's `updates_mode`
//! says (docs/concepts/autoupdate-design.md): 30 s after start, then every 6 h. `notify` puts up the shell's
//! notice; `auto` also installs the release where this build can install one, and leaves the
//! restart to the user. This build's own version published again as another build is offered too
//! (decision #1858), and `auto` installs it only over a release decanter installed. A release whose signature the owner hasn't published yet is waited for in
//! silence, and no failure here is ever shown: the check in Ajustes is where errors are read.

use std::collections::HashMap;
use std::time::Duration;

use decanter_core::UpdateMode;
use gpui::{AsyncApp, WeakEntity};

use crate::releases::{self, Polled, Release, ReleaseError, Standing};
use crate::self_update::{self, Availability, InstallError, Over};
use crate::state::{UpdateReady, Updates};

/// Off the start's critical path: the library loads and syncs first.
const FIRST_CHECK: Duration = Duration::from_secs(30);
const EVERY: Duration = Duration::from_hours(6);
/// Cycles skipped at most after failures in a row, so a day offline or behind a rate-limited NAT
/// costs a handful of requests instead of one per cycle.
const MAX_SKIPPED: u32 = 3;

#[derive(Default)]
struct Poll {
    /// The last answer's ETag and the standing it came with, for a `304`.
    etag: Option<(String, Standing)>,
    /// Failed checks in a row.
    failures: u32,
    /// The tag whose signature was last seen published and that signature, so it isn't fetched
    /// again every cycle.
    signed: Option<(String, String)>,
    /// Tags `auto` doesn't install again in this run, since another try would fail the same way,
    /// with the signature that failed: another build published under the tag has another one, so
    /// these are fetched every cycle. They stay announced, and Ajustes can still install them.
    refused: HashMap<String, String>,
    /// The signature last held against the builds on this disk and whether it was an update for
    /// them, so an unchanged release isn't compared every cycle.
    judged: Option<(String, bool)>,
}

impl Poll {
    /// Always for this build's own version, whose signature is all that says it was published again.
    fn needs_signature(&self, tag: &str, over: Over) -> bool {
        over == Over::SameVersion
            || self.refused.contains_key(tag)
            || self.signed.as_ref().is_none_or(|(signed, _)| signed != tag)
    }

    fn sign(&mut self, tag: &str, signature: String) {
        if self.refused.get(tag).is_some_and(|refused| *refused != signature) {
            tracing::info!(tag, "another build was published under a tag refused before, trying it");
            self.refused.remove(tag);
        }
        self.signed = Some((tag.to_owned(), signature));
    }

    fn refuse(&mut self, tag: &str) {
        let signature = self.signed.as_ref().filter(|(signed, _)| signed == tag);
        if let Some((_, signature)) = signature {
            self.refused.insert(tag.to_owned(), signature.clone());
        }
    }
}

/// What a failed signature fetch or install means for the next cycles.
enum Failure {
    /// Not signed yet, or the CI hasn't uploaded it yet: asked again next cycle, with nothing shown.
    Pending,
    /// Backs off like a failed check.
    Network,
    Lasting,
}

fn failure(err: &InstallError) -> Failure {
    match err {
        InstallError::Unsigned(_) | InstallError::MissingAppImage(_) => Failure::Pending,
        InstallError::Offline(_) | InstallError::Download(_) => Failure::Network,
        InstallError::TooLarge { .. }
        | InstallError::MalformedSignature(_)
        | InstallError::WrongKey
        | InstallError::BadSignature
        | InstallError::WrongRelease { .. }
        | InstallError::NoPermission(_)
        | InstallError::DiskFull(_)
        | InstallError::Io { .. }
        | InstallError::BrokenKey(_)
        | InstallError::BadManifest(_)
        | InstallError::RolledBack(_)
        | InstallError::Corrupt { .. } => Failure::Lasting,
    }
}

fn wait(failures: u32) -> Duration {
    EVERY.saturating_mul(failures.min(MAX_SKIPPED).saturating_add(1))
}

/// Read every cycle, so a change in Ajustes or a switch to another library applies at the next one.
fn mode() -> UpdateMode {
    crate::core::db()
        .and_then(|db| db.update_mode().map_err(crate::core::StoreError::Query))
        .inspect_err(|err| tracing::warn!(error = %err, "failed to read updates_mode setting, defaulting to notify"))
        .unwrap_or_default()
}

/// Runs for the app's whole life; returns once [`Updates`] is gone, at quit.
pub async fn watch(updates: WeakEntity<Updates>, cx: &mut AsyncApp) {
    cx.background_executor().timer(FIRST_CHECK).await;
    let mut poll = Poll::default();
    loop {
        let checked = match mode() {
            UpdateMode::Off => {
                tracing::debug!("background release checks are off");
                Ok(())
            }
            mode @ (UpdateMode::Notify | UpdateMode::Auto) => check(mode, &mut poll, &updates, cx).await,
        };
        if checked.is_err() {
            return;
        }
        cx.background_executor().timer(wait(poll.failures)).await;
    }
}

fn backed_off(poll: &mut Poll, what: &str, err: &dyn std::fmt::Display) {
    poll.failures = poll.failures.saturating_add(1);
    tracing::info!(
        what,
        error = %err,
        failures = poll.failures,
        next = ?wait(poll.failures),
        "background release check failed, backing off"
    );
}

async fn check(
    mode: UpdateMode,
    poll: &mut Poll,
    updates: &WeakEntity<Updates>,
    cx: &mut AsyncApp,
) -> anyhow::Result<()> {
    let Some((release, over)) = candidate(poll).await else {
        return Ok(());
    };
    let is_installed = crate::achv_try!(updates.read_with(cx, |updates, _| {
        updates.ready.as_ref().is_some_and(|ready| ready.tag == release.tag)
    }));
    if is_installed || !is_signed(poll, &release.tag, over).await || !is_update(poll, &release.tag, over).await {
        return Ok(());
    }
    crate::achv_try!(updates.update(cx, |updates, cx| {
        if updates.available.as_ref() != Some(&release) {
            tracing::info!(tag = release.tag, ?over, "signed release available");
            updates.available = Some(release.clone());
            updates.is_noticed = true;
            cx.notify();
        }
    }));
    let is_unasked = over == Over::Older || self_update::is_installed_release();
    if mode == UpdateMode::Auto && is_unasked && !poll.refused.contains_key(&release.tag) {
        crate::achv_try!(install(release, poll, updates, cx).await);
    }
    Ok(())
}

/// Only a release newer than this build, or of its very version where this build can tell and install
/// another build of it: never an older one.
async fn candidate(poll: &mut Poll) -> Option<(Release, Over)> {
    let polled = releases::poll_decanter(poll.etag.as_ref().map(|(etag, _)| etag.as_str())).await;
    let standing = match polled {
        Ok(Polled::Unchanged) => poll.etag.as_ref().map(|(_, standing)| standing.clone()),
        Ok(Polled::Answered { standing, etag }) => {
            poll.etag = etag.map(|etag| (etag, standing.clone()));
            Some(standing)
        }
        Err(err @ (ReleaseError::Offline(_) | ReleaseError::RateLimited | ReleaseError::Failed(_))) => {
            backed_off(poll, "latest release", &err);
            return None;
        }
        Err(err @ ReleaseError::Invalid(_)) => {
            poll.failures = poll.failures.saturating_add(1);
            tracing::warn!(error = %err, failures = poll.failures, "background release check got an invalid answer");
            return None;
        }
    };
    poll.failures = 0;
    match standing {
        Some(Standing::Newer(release)) => Some((release, Over::Older)),
        Some(Standing::UpToDate(release) | Standing::Republished(release)) => {
            (self_update::availability() == Availability::AppImage).then_some((release, Over::SameVersion))
        }
        Some(Standing::Ahead(_) | Standing::NoRelease) | None => None,
    }
}

/// Where this build stands against the latest release, for the check in Ajustes. A release of its own
/// version that can't be told from it reads as up to date, as its number says.
pub async fn standing() -> Result<Standing, ReleaseError> {
    let standing = crate::achv_try!(releases::decanter().await);
    let Standing::UpToDate(release) = standing else {
        return Ok(standing);
    };
    if self_update::availability() != Availability::AppImage {
        return Ok(Standing::UpToDate(release));
    }
    let compared = match self_update::signed(&release.tag).await {
        Ok(signature) => self_update::is_update(&release.tag, &signature, Over::SameVersion).await,
        Err(err) => Err(err),
    };
    Ok(match compared {
        Ok(true) => Standing::Republished(release),
        Ok(false) => Standing::UpToDate(release),
        Err(err) => {
            tracing::warn!(tag = release.tag, error = %err, "could not tell whether this version was published again");
            Standing::UpToDate(release)
        }
    })
}

async fn is_update(poll: &mut Poll, tag: &str, over: Over) -> bool {
    let Some((_, signature)) = poll.signed.clone().filter(|(signed, _)| signed == tag) else {
        return false;
    };
    if let Some((judged, is_update)) = &poll.judged
        && *judged == signature
    {
        return *is_update;
    }
    let err = match self_update::is_update(tag, &signature, over).await {
        Ok(is_update) => {
            if !is_update {
                tracing::info!(
                    tag,
                    ?over,
                    "the release is the running build or one rolled back here, not offering it"
                );
            }
            poll.judged = Some((signature, is_update));
            return is_update;
        }
        Err(err) => err,
    };
    match failure(&err) {
        Failure::Pending => tracing::info!(tag, "release is pending its signature"),
        Failure::Network => backed_off(poll, "release manifest", &err),
        Failure::Lasting => tracing::warn!(tag, error = %err, "release can't be told from this build, not offering it"),
    }
    false
}

async fn is_signed(poll: &mut Poll, tag: &str, over: Over) -> bool {
    if !poll.needs_signature(tag, over) {
        return true;
    }
    let err = match self_update::signed(tag).await {
        Ok(signature) => {
            poll.sign(tag, signature);
            return true;
        }
        Err(err) => err,
    };
    match failure(&err) {
        Failure::Pending => tracing::info!(tag, "newer release is pending its signature"),
        Failure::Network => backed_off(poll, "release signature", &err),
        Failure::Lasting => {
            tracing::warn!(tag, error = %err, "newer release's signature is unusable, not announcing it");
        }
    }
    false
}

async fn install(
    release: Release,
    poll: &mut Poll,
    updates: &WeakEntity<Updates>,
    cx: &mut AsyncApp,
) -> anyhow::Result<()> {
    if self_update::availability() != Availability::AppImage {
        return Ok(());
    }
    let is_free = crate::achv_try!(updates.update(cx, |updates, cx| {
        let is_free = !updates.is_installing;
        updates.is_installing = true;
        cx.notify();
        is_free
    }));
    if !is_free {
        tracing::debug!(tag = release.tag, "an install is already running");
        return Ok(());
    }
    tracing::info!(tag = release.tag, "installing the newer release in the background");
    let restart = match self_update::install(&release.tag, |_, _| {}).await {
        Ok(restart) => Some(restart),
        Err(err) => {
            match failure(&err) {
                Failure::Pending => tracing::info!(tag = release.tag, "newer release is pending its signature"),
                Failure::Network => backed_off(poll, "release download", &err),
                Failure::Lasting => {
                    tracing::warn!(tag = release.tag, error = %err, "background install failed, not retrying it in this run");
                    poll.refuse(&release.tag);
                }
            }
            None
        }
    };
    crate::achv_try!(updates.update(cx, |updates, cx| {
        updates.is_installing = false;
        if let Some(restart) = restart {
            updates.ready = Some(UpdateReady {
                tag: release.tag,
                restart,
            });
            updates.is_noticed = true;
        }
        cx.notify();
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_tag_is_tried_again_only_with_another_build() {
        let mut poll = Poll::default();
        poll.sign("v9.0.0", "first".to_owned());
        assert!(!poll.needs_signature("v9.0.0", Over::Older));
        assert!(poll.needs_signature("v9.0.0", Over::SameVersion));
        poll.refuse("v9.0.0");
        assert!(poll.needs_signature("v9.0.0", Over::Older));

        poll.sign("v9.0.0", "first".to_owned());
        assert!(poll.refused.contains_key("v9.0.0"));

        poll.sign("v9.0.0", "second".to_owned());
        assert!(!poll.refused.contains_key("v9.0.0"));
    }
}
