// SPDX-License-Identifier: GPL-3.0-or-later
//! An Epic account's session as the keyring stores it (`SecretKind::EpicSession`), and the calls
//! that check, renew and drop it, by the lifecycle rules of spec section 3.5.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context as _;
use decanter_core::secrets::{self, Secret, SecretKey};
use decanter_runtime::session_lock;
use serde::{Deserialize, Serialize, Serializer};

use crate::error::CallError;
use crate::http;
use crate::token::{self, Grant};

/// The launcher reuses an access token only while more than ten minutes of it remain (spec, 3.5
/// item 2); past that it renews, so a token does not run out in the middle of a long call.
const REUSE_MARGIN_SECS: u64 = 600;

/// Who a stored session belongs to.
#[derive(Debug)]
#[non_exhaustive]
pub struct Account {
    /// Epic's `account_id`, checked by `SecretKey::epic_session`.
    pub account_id: String,
    /// Epic's `displayName`, or the account id when Epic gives none.
    pub display_name: String,
}

/// What Epic says about an account's session.
#[derive(Debug)]
#[non_exhaustive]
pub enum SessionState {
    Valid(Account),
    /// Epic refused the session, refresh token included, or none is stored: only a new browser
    /// login brings it back.
    Closed,
    /// Epic could not be asked (offline, a timeout, a moved endpoint, a 5xx, an unreadable
    /// answer): nothing is known about the session, so nothing about it should change on screen.
    Unreachable(String),
}

/// One account's session, as the keyring holds it serialized with `serde_json`.
///
/// The field names are a storage format: renaming one drops every stored session. The tokens are
/// written as the plain strings Epic issued.
#[derive(Serialize, Deserialize)]
pub(crate) struct Session {
    account_id: String,
    display_name: String,
    #[serde(serialize_with = "expose", deserialize_with = "token::secret")]
    access_token: Secret,
    #[serde(serialize_with = "expose", deserialize_with = "token::secret")]
    refresh_token: Secret,
    /// Unix seconds.
    expires_at: u64,
}

impl Session {
    pub(crate) fn granted(grant: Grant) -> Self {
        Self {
            account_id: grant.account_id,
            display_name: grant.display_name,
            access_token: grant.access_token,
            refresh_token: grant.refresh_token,
            expires_at: unix_now().saturating_add(grant.expires_in),
        }
    }

    pub(crate) fn account(&self) -> Account {
        Account {
            account_id: self.account_id.clone(),
            display_name: self.display_name.clone(),
        }
    }

    pub(crate) const fn access_token(&self) -> &Secret {
        &self.access_token
    }

    fn is_reusable(&self) -> bool {
        self.expires_at > unix_now().saturating_add(REUSE_MARGIN_SECS)
    }

    fn is_same_grant(&self, other: &Self) -> bool {
        self.refresh_token.expose() == other.refresh_token.expose()
    }

    /// The keyring is outside this process: what comes back is checked as what Epic sent was.
    fn is_sound(&self, account_id: &str) -> bool {
        self.account_id == account_id && token::is_token(&self.access_token) && token::is_token(&self.refresh_token)
    }
}

/// Asks Epic whether this account's stored session still works: verify while the access token
/// has time left, a renewal otherwise or when verify fails (spec, 3.5 item 3).
///
/// # Errors
///
/// Only a local problem: the keyring, a stored session that does not parse, the HTTP client.
/// Anything Epic says or fails to say is a [`SessionState`].
#[inline]
pub async fn check_session(account_id: &str) -> anyhow::Result<SessionState> {
    let Some(stored) = load(account_id).await? else {
        tracing::debug!(account_id, "no epic session stored, session closed");
        return Ok(SessionState::Closed);
    };
    let http = http::client()?;
    if stored.is_reusable() {
        match token::verify(&http, &stored.access_token, account_id).await {
            Ok(()) => return Ok(SessionState::Valid(stored.account())),
            Err(err) => tracing::debug!(account_id, error = %err, "epic token verify failed, renewing the session"),
        }
    }
    Ok(match renewed(&http, &stored).await? {
        Live::Ready(session) => SessionState::Valid(session.account()),
        Live::Closed => SessionState::Closed,
        Live::Unreachable(reason) => SessionState::Unreachable(reason),
    })
}

/// A session to call Epic with, or why there is none; [`SessionState`]'s cases with the session
/// itself kept.
pub(crate) enum Live {
    Ready(Session),
    Closed,
    Unreachable(String),
}

/// The account's session with more than the reuse margin left on its access token, renewed first
/// when it has less. Epic is not asked to verify a token that has the time: the call it is wanted
/// for answers that as well.
pub(crate) async fn live(account_id: &str) -> anyhow::Result<Live> {
    let Some(stored) = load(account_id).await? else {
        tracing::debug!(account_id, "no epic session stored, session closed");
        return Ok(Live::Closed);
    };
    if stored.is_reusable() {
        return Ok(Live::Ready(stored));
    }
    renewed(&http::client()?, &stored).await
}

/// One renewal after Epic refused `refused`'s access token on a call, which the token can do
/// before its time when Epic ends it early (spec, 13.4). The caller retries once with what this
/// gives, never in a loop.
pub(crate) async fn renew_refused(refused: &Session) -> anyhow::Result<Live> {
    renewed(&http::client()?, refused).await
}

/// Drops the stored session, once a renewal in progress has ended, since it would otherwise store
/// the session again. Epic is not asked to end it: the launcher never does, and decanter
/// calls no endpoint the launcher does not (analysis, D1).
///
/// # Errors
///
/// The keyring failing to drop the session.
#[inline]
pub async fn log_out(account_id: &str) -> anyhow::Result<()> {
    let _guard = session_lock::hold("epic", account_id).await;
    clear(account_id).await?;
    tracing::info!(account_id, "logged out of epic account");
    Ok(())
}

/// Stores `fresh` as its account's session, whatever was stored before: a new login is what the
/// user asked for.
pub(crate) async fn replace(fresh: &Session) -> anyhow::Result<()> {
    let _guard = session_lock::hold("epic", &fresh.account_id).await;
    store(fresh).await
}

/// Renews the session `started` was read as, under the account's lock so that only one renewal
/// spends a refresh token at a time, in this process or another: Epic may rotate the token on every
/// renewal (spec, 3.5 item 5 and 3.6), and the one that came second would take the refusal for a
/// closed session and drop it. The lock is held across the token call alone,
/// which the client's time limit bounds.
async fn renewed(http: &reqwest::Client, started: &Session) -> anyhow::Result<Live> {
    let account_id = started.account_id.as_str();
    let _guard = session_lock::hold("epic", account_id).await;
    let Some(current) = load(account_id).await? else {
        return Ok(Live::Closed);
    };
    if !current.is_same_grant(started) && current.is_reusable() {
        tracing::debug!(account_id, "another caller renewed the epic session meanwhile");
        return Ok(Live::Ready(current));
    }
    let failure = match token::refresh(http, &current.refresh_token).await {
        Ok(grant) if grant.account_id == account_id => {
            let renewed = Session::granted(grant);
            swap(&current, &renewed).await?;
            return Ok(Live::Ready(renewed));
        }
        Ok(_) => CallError::Malformed {
            call: "token refresh",
            reason: "the renewed session belongs to another account".to_owned(),
        },
        Err(err) => err,
    };
    match failure {
        CallError::Revoked { .. } | CallError::ActionRequired { .. } => {
            tracing::info!(account_id, error = %failure, "epic refused the session, session closed");
            // The spent session is of no use any more, and a login from the browser replaces it
            // (spec, 3.5 item 4).
            if load(account_id)
                .await?
                .is_some_and(|stored| stored.is_same_grant(&current))
            {
                clear(account_id).await?;
            }
            Ok(Live::Closed)
        }
        CallError::TimedOut { .. }
        | CallError::Unreachable { .. }
        | CallError::Moved { .. }
        | CallError::Unavailable { .. }
        | CallError::Malformed { .. } => {
            let reason = reason(failure);
            tracing::warn!(account_id, reason, "epic did not answer the token refresh");
            Ok(Live::Unreachable(reason))
        }
        CallError::Setup(_) => Err(anyhow::Error::new(failure)),
    }
}

/// Stores `renewed` only if the keyring still holds the session it was renewed from: a caller
/// that gave up waiting for another process's lock goes on without it, and must not replace the
/// newer session that process stored.
async fn swap(current: &Session, renewed: &Session) -> anyhow::Result<()> {
    let account_id = current.account_id.as_str();
    if load(account_id)
        .await?
        .is_some_and(|stored| stored.is_same_grant(current))
    {
        store(renewed).await?;
        tracing::info!(account_id, "stored the renewed epic session");
    } else {
        tracing::debug!(account_id, "another caller stored a newer epic session, keeping it");
    }
    Ok(())
}

/// One message with the whole cause chain, since callers show only the outermost one.
pub(crate) fn failed(what: &str, err: CallError) -> anyhow::Error {
    anyhow::anyhow!("{what}: {}", reason(err))
}

pub(crate) fn reason(err: CallError) -> String {
    format!("{:#}", anyhow::Error::new(err))
}

/// The account's stored session, read in `spawn_blocking` since the keyring is a blocking D-Bus
/// round trip.
async fn load(account_id: &str) -> anyhow::Result<Option<Session>> {
    let key = SecretKey::epic_session(account_id)?;
    let found = tokio::task::spawn_blocking(move || secrets::store().get(&key))
        .await
        .context("session-read worker task panicked")?
        .context("reading the Epic session from the keyring")?;
    let Some(stored) = found else {
        tracing::debug!(account_id, "no epic session stored for this account");
        return Ok(None);
    };
    // serde_json quotes the offending value in its message, and here that value is part of a
    // stored session: only where it failed is kept.
    let session: Session = serde_json::from_str(stored.expose()).map_err(|err| {
        anyhow::anyhow!(
            "stored Epic session is corrupt: {:?} error at line {} column {}",
            err.classify(),
            err.line(),
            err.column()
        )
    })?;
    anyhow::ensure!(
        session.is_sound(account_id),
        "stored Epic session is corrupt: a field fails its check"
    );
    Ok(Some(session))
}

async fn store(session: &Session) -> anyhow::Result<()> {
    let key = SecretKey::epic_session(&session.account_id)?;
    let serialized = Secret::from(serde_json::to_string(session).context("serializing the Epic session")?);
    tokio::task::spawn_blocking(move || secrets::store().put(&key, &serialized))
        .await
        .context("session-write worker task panicked")?
        .context("writing the Epic session to the keyring")?;
    tracing::debug!(account_id = %session.account_id, "wrote epic session to keyring");
    Ok(())
}

async fn clear(account_id: &str) -> anyhow::Result<()> {
    let key = SecretKey::epic_session(account_id)?;
    tokio::task::spawn_blocking(move || secrets::store().delete(&key))
        .await
        .context("session-clear worker task panicked")?
        .context("clearing the Epic session from the keyring")?;
    tracing::debug!(account_id, "cleared epic session from keyring");
    Ok(())
}

fn expose<S>(secret: &Secret, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    serializer.serialize_str(secret.expose())
}

/// A clock set before 1970 reads as 1970, which only makes a token look expired and costs one
/// renewal.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::time::Duration;

    use super::*;

    fn session(account_id: &str, refresh_token: &str, expires_in: u64) -> Session {
        Session::granted(Grant {
            account_id: account_id.to_owned(),
            display_name: "Player".to_owned(),
            access_token: Secret::from("access".to_owned()),
            refresh_token: Secret::from(refresh_token.to_owned()),
            expires_in,
        })
    }

    /// The account's lock as another decanter process holds it: a second open of the file conflicts
    /// with this process's own. `None` where the system has no folder for it.
    fn held_elsewhere(account_id: &str) -> anyhow::Result<Option<File>> {
        let Some(dir) = decanter_core::platform::lock_dir() else {
            return Ok(None);
        };
        let file = File::create(dir.join(format!("decanter-epic-{account_id}.lock")))?;
        file.try_lock()?;
        Ok(Some(file))
    }

    #[tokio::test]
    async fn a_session_another_process_is_renewing_is_not_lost() -> anyhow::Result<()> {
        secrets::use_memory();
        let Some(lock) = held_elsewhere("renewing")? else {
            return Ok(());
        };
        store(&session("renewing", token::SPENT, 1)).await?;
        let other_process = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            swap(
                &session("renewing", token::SPENT, 1),
                &session("renewing", "rotated", 3600),
            )
            .await?;
            drop(lock);
            anyhow::Ok(())
        };
        let (found, stored) = tokio::join!(live("renewing"), other_process);
        stored?;
        assert!(matches!(found?, Live::Ready(_)), "the session was taken for closed");
        let kept = load("renewing").await?;
        assert!(kept.is_some_and(|kept| kept.refresh_token.expose() == "rotated"));
        Ok(())
    }

    #[tokio::test]
    async fn a_logout_is_not_undone_by_a_renewal_of_another_process() -> anyhow::Result<()> {
        secrets::use_memory();
        let Some(lock) = held_elsewhere("leaving")? else {
            return Ok(());
        };
        store(&session("leaving", "old", 1)).await?;
        let other_process = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            store(&session("leaving", "rotated", 3600)).await?;
            drop(lock);
            anyhow::Ok(())
        };
        let (logged_out, stored) = tokio::join!(log_out("leaving"), other_process);
        logged_out?;
        stored?;
        assert!(load("leaving").await?.is_none());
        Ok(())
    }
}
