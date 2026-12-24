//! Whether an account's stored GOG session still works.
//!
//! Asked over the async [`Client`], which reads HTTP status codes apart from
//! the body: a 503 page and a revoked token no longer both reach the caller
//! as "expected value at line 1 column 1". Here they read apart — a session GOG rejected is [`SessionState::Closed`], one that
//! couldn't be asked about is [`SessionState::Unreachable`] — so only the
//! first ever asks the user to log in again.

use anyhow::Context as _;
use decanter_core::secrets::Secret;
use decanter_runtime::session_lock::{self, SessionGuard};

use crate::api::client::{Client, Error, Token};
use crate::auth::Account;

pub enum SessionState {
    Valid(Account),
    /// GOG no longer accepts the session, refresh token included: only a
    /// new browser login brings it back.
    Closed,
    /// GOG couldn't be asked (offline, a timeout, a 5xx): nothing is known
    /// about the session, so nothing about it should change on screen.
    Unreachable(String),
}

/// Asks GOG whether this account's stored session still works, renewing an
/// expired access token on the way.
///
/// # Errors
///
/// Only a local problem: the keyring, or a stored session that no longer
/// parses. Anything GOG says or fails to say is a [`SessionState`].
pub async fn check_session(account_id: &str) -> anyhow::Result<SessionState> {
    checked(account_id, false).await
}

/// [`check_session`], with the access token renewed first whether or not it
/// has expired — for a user asking to renew a session that just failed.
///
/// # Errors
///
/// The same local problems as [`check_session`].
pub async fn renew_session(account_id: &str) -> anyhow::Result<SessionState> {
    checked(account_id, true).await
}

async fn checked(account_id: &str, force_refresh: bool) -> anyhow::Result<SessionState> {
    let answer = crate::achv_try!(
        locked(account_id, async |client| {
            if force_refresh {
                crate::achv_try!(client.refresh().await);
            }
            client.user().await
        })
        .await
    );
    let Some(answer) = answer else {
        tracing::debug!(account_id, "no GOG session stored, session closed");
        return Ok(SessionState::Closed);
    };
    match answer {
        Ok(user) => Ok(SessionState::Valid(Account {
            account_id: user.id,
            display_name: user.username,
        })),
        Err(err) => state_after(account_id, err),
    }
}

/// Only a refusal closes the session: a non-parseable answer says nothing
/// about the credentials, so it reads as GOG not being reachable.
fn state_after(account_id: &str, err: Error) -> anyhow::Result<SessionState> {
    match err {
        Error::Rejected { call, reason } => {
            tracing::info!(account_id, call, reason, "GOG refused the session, session closed");
            Ok(SessionState::Closed)
        }
        Error::Network { .. } | Error::Unavailable { .. } | Error::Malformed { .. } => {
            let reason = format!("{:#}", anyhow::Error::new(err));
            tracing::warn!(account_id, reason, "GOG did not answer the session check");
            Ok(SessionState::Unreachable(reason))
        }
        Error::InvalidInput { .. } | Error::Store { .. } | Error::Setup(_) => Err(anyhow::Error::new(err)),
    }
}

/// Runs `call` against a [`Client`] built from this account's stored session, which stores what it
/// renews, then hands back what `call` returned.
///
/// # Errors
///
/// No session stored, or a local problem: the keyring, a stored session that
/// no longer parses, the HTTP client. What GOG answered is `call`'s to report.
pub(crate) async fn with_client<T>(
    account_id: &str,
    call: impl AsyncFnOnce(&Client) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let answer = crate::achv_try!(locked(account_id, call).await);
    crate::achv_try!(answer.context("no GOG session for this account — log in first"))
}

/// The session for the requests decanter sends itself with its access token
/// (content-system, CDN, cloud storage, remote config), renewed first when
/// its access token is about to expire, so that a refused session is an
/// error here rather than at those hosts. A token still in date is handed
/// out without asking GOG: a session revoked before then shows up at those
/// hosts as their own refusal.
///
/// # Errors
///
/// As [`with_client`], plus GOG refusing a due renewal or not answering it.
pub(crate) async fn live_token(account_id: &str) -> anyhow::Result<Token> {
    with_client(account_id, async |client| {
        client
            .fresh_token()
            .await
            .map_err(|err| failed("GOG session is not valid", err))
    })
    .await
}

/// [`with_client`] for callers that read GOG's answer themselves; `None` when
/// no session is stored.
///
/// GOG rotates the refresh token on use, so no two callers may spend the same
/// one: the client holds the account's [`session_lock`]
/// for each renewal, from reading the stored session until the renewed one
/// replaces it. `call` itself runs without it, since a long pass (the order
/// history, the library listing) would otherwise keep a game launch waiting
/// for its session.
async fn locked<T>(account_id: &str, call: impl AsyncFnOnce(&Client) -> T) -> anyhow::Result<Option<T>> {
    let Some(token) = crate::achv_try!(stored(account_id).await) else {
        tracing::debug!(account_id, "no GOG session stored for this account");
        return Ok(None);
    };
    let client = crate::achv_try!(Client::new(account_id, token).context("building the GOG HTTP client"));

    match client.fresh_token().await {
        Ok(_) => {}
        // The renewed session is lost with it, so `call` could only be refused with the spent one.
        Err(err @ Error::Store { .. }) => return Err(anyhow::Error::new(err)),
        // A refusal here is reported by `call`'s own request, which meets the same stored session.
        Err(err) => {
            tracing::debug!(account_id, error = %err, "GOG session renewal at the start of a call failed");
        }
    }
    Ok(Some(call(&client).await))
}

/// Held from reading the stored session until its renewal is stored.
pub(crate) async fn hold(account_id: &str) -> SessionGuard {
    session_lock::hold("gog", account_id).await
}

pub(crate) async fn stored(account_id: &str) -> anyhow::Result<Option<Token>> {
    let Some(stored) = crate::achv_try!(crate::read_session(account_id).await) else {
        return Ok(None);
    };
    // serde_json quotes the offending value in its message, and here that value is part of a
    // stored session: only where it failed is kept.
    serde_json::from_str(stored.expose()).map(Some).map_err(|err| {
        anyhow::anyhow!(
            "stored GOG session is corrupt: {:?} error at line {} column {}",
            err.classify(),
            err.line(),
            err.column()
        )
    })
}

/// Only with the account's [`session_lock`] held.
pub(crate) async fn store(account_id: &str, token: &Token) -> anyhow::Result<()> {
    let session = Secret::from(crate::achv_try!(
        serde_json::to_string(token).context("serializing the GOG session")
    ));
    crate::write_session(account_id, session).await
}

/// One message with the whole cause chain, since callers show only the
/// outermost one.
pub(crate) fn failed(what: &str, err: Error) -> anyhow::Error {
    anyhow::anyhow!("{what}: {:#}", anyhow::Error::new(err))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::api::client::fake;

    async fn logged_in(account_id: &str, is_expired: bool) -> anyhow::Result<()> {
        decanter_core::secrets::use_memory();
        store(account_id, &fake::log_in(account_id, is_expired)).await
    }

    async fn stored_refresh_token(account_id: &str) -> anyhow::Result<Option<String>> {
        let token = stored(account_id).await?;
        Ok(token.map(|token| token.refresh_token.expose().to_owned()))
    }

    #[tokio::test]
    async fn two_calls_renewing_midway_are_both_accepted() -> anyhow::Result<()> {
        logged_in("101", false).await?;
        let renew = || with_client("101", async |client| Ok(client.refresh().await.map(drop)?));
        let (first, second) = tokio::join!(renew(), renew());
        first?;
        second?;
        Ok(())
    }

    #[tokio::test]
    async fn a_renewal_midway_is_stored_before_the_call_ends() -> anyhow::Result<()> {
        logged_in("102", false).await?;
        let stored = with_client("102", async |client| {
            client.refresh().await?;
            stored_refresh_token("102").await
        })
        .await?;
        assert_eq!(stored.as_deref(), Some("fake-102-1"));
        Ok(())
    }

    #[tokio::test]
    async fn a_logout_during_a_renewal_is_not_undone_by_it() -> anyhow::Result<()> {
        logged_in("103", true).await?;
        let log_out = async {
            tokio::time::sleep(Duration::from_millis(30)).await;
            crate::log_out("103").await
        };
        let (_, logged_out) = tokio::join!(live_token("103"), log_out);
        logged_out?;
        assert_eq!(stored_refresh_token("103").await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn a_call_outliving_a_logout_cannot_renew() -> anyhow::Result<()> {
        logged_in("104", false).await?;
        let renewed = with_client("104", async |client| {
            crate::log_out("104").await?;
            Ok(client.refresh().await.map(drop))
        })
        .await?;
        assert!(matches!(renewed, Err(Error::Rejected { .. })));
        assert_eq!(stored_refresh_token("104").await?, None);
        Ok(())
    }
}
