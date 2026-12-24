// SPDX-License-Identifier: GPL-3.0-or-later
//! The one HTTP client and the one session every async call shares. Derived from `decanter-gog`'s
//! `session.rs` (status codes read apart, refresh and retry), its `http_client`, and the catalog
//! request of its `mods.rs` (the answer must come from the host asked).

use core::time::Duration;

use reqwest::{Method, RequestBuilder, Response, StatusCode, Url, redirect};
use serde::de::DeserializeOwned;
use tokio::sync::RwLock;

use super::Error;
use decanter_core::secrets::Secret;

use super::auth::{self, Token, duplicate};
use crate::{session, session_lock};

/// Every host this client talks to, so the redirect policy and the URLs come from one list.
#[derive(Clone, Copy)]
pub(super) enum Host {
    Api,
    Auth,
    Catalog,
    Cdn,
    CloudStorage,
    ContentSystem,
    Embed,
    GamesDb,
    Gameplay,
}

impl Host {
    const ALL: [Self; 9] = [
        Self::Api,
        Self::Auth,
        Self::Catalog,
        Self::Cdn,
        Self::CloudStorage,
        Self::ContentSystem,
        Self::Embed,
        Self::GamesDb,
        Self::Gameplay,
    ];

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Api => "api.gog.com",
            Self::Auth => "auth.gog.com",
            Self::Catalog => "catalog.gog.com",
            Self::Cdn => "gog-cdn-fastly.gog.com",
            Self::CloudStorage => "cloudstorage.gog.com",
            Self::ContentSystem => "content-system.gog.com",
            Self::Embed => "embed.gog.com",
            Self::GamesDb => "gamesdb.gog.com",
            Self::Gameplay => "gameplay.gog.com",
        }
    }

    pub(super) fn url(self, path: &str) -> String {
        format!("https://{}{path}", self.name())
    }
}

/// What an authorized call answers when GOG turns the access token down.
pub(super) const SESSION_REFUSED: &[StatusCode] = &[StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN];

/// How long before its expiry a token handed out by [`Client::fresh_token`] is renewed anyway,
/// since the hosts it then goes to never renew it and an install or verify outlasts one request.
const HANDOUT_MARGIN_SECS: u64 = 5 * 60;

/// One kind of request: its name in errors, the statuses that mean GOG refused the credentials,
/// the largest body it may answer with, and whether that body holds credentials, which a parse
/// error could quote.
pub(super) struct Call {
    pub name: &'static str,
    pub refused: &'static [StatusCode],
    pub max_body: usize,
    pub has_secrets: bool,
}

/// An async GOG client holding one account's session.
///
/// GOG rotates the refresh token on use, so a renewed [`Token`] has to replace the stored one at
/// once: a client of a stored session does that itself, and one fresh from a login leaves it to the
/// login, which reads the session back with [`Client::token`].
pub struct Client {
    http: reqwest::Client,
    /// The account whose stored session this is; `None` until a login stores it.
    account_id: Option<String>,
    /// Behind one lock so that callers who find the token expired at the same time refresh it
    /// once: a second refresh would spend a refresh token GOG has already rotated, and GOG reads
    /// that as a revoked session.
    token: RwLock<Token>,
}

impl Client {
    /// A client for `token`, the session stored for `account_id`.
    ///
    /// # Errors
    ///
    /// [`Error::Setup`] when the HTTP client cannot be built.
    #[inline]
    pub fn new(account_id: &str, token: Token) -> Result<Self, Error> {
        Ok(Self {
            http: http_client()?,
            account_id: Some(account_id.to_owned()),
            token: RwLock::new(token),
        })
    }

    /// Trades the one-shot `code` from GOG's login redirect for a new session.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] for a code that cannot be one, [`Error::Rejected`] when GOG
    /// refuses it (codes are single use and short lived: start the login again), and the other
    /// variants when GOG cannot be asked or answers something unreadable.
    #[inline]
    pub async fn from_login_code(code: &str) -> Result<Self, Error> {
        let http = http_client()?;
        let token = auth::exchange_code(&http, code).await?;
        Ok(Self {
            http,
            account_id: None,
            token: RwLock::new(token),
        })
    }

    /// The session as it is now.
    #[inline]
    pub async fn token(&self) -> Token {
        self.token.read().await.clone()
    }

    /// Renews the access token now, whether or not it has expired; a renewal another caller
    /// makes meanwhile counts as this one.
    ///
    /// # Errors
    ///
    /// [`Error::Rejected`] when GOG refuses the refresh token; the others when GOG cannot be
    /// asked or answers something unreadable.
    #[inline]
    pub async fn refresh(&self) -> Result<Token, Error> {
        let seen = duplicate(&self.token.read().await.access_token);
        self.renew(&seen).await?;
        Ok(self.token().await)
    }

    /// The session with an access token that outlasts [`HANDOUT_MARGIN_SECS`], renewed first
    /// when it does not, without asking GOG anything else: for a token handed to [`Sessionless`]
    /// calls, which never renew it.
    ///
    /// # Errors
    ///
    /// Only when a renewal is due: [`Error::Rejected`] when GOG refuses the refresh token; the
    /// others when GOG cannot be asked or answers something unreadable.
    #[inline]
    pub async fn fresh_token(&self) -> Result<Token, Error> {
        let seen = {
            let token = self.token.read().await;
            if !token.expires_within(HANDOUT_MARGIN_SECS) {
                return Ok(token.clone());
            }
            duplicate(&token.access_token)
        };
        self.renew(&seen).await?;
        Ok(self.token().await)
    }

    /// An access token that has not expired, renewed first when it has; `true` when it was
    /// renewed during this call, by this caller or another.
    async fn access_token(&self) -> Result<(Secret, bool), Error> {
        let seen = {
            let token = self.token.read().await;
            if !token.is_expired() {
                return Ok((duplicate(&token.access_token), false));
            }
            duplicate(&token.access_token)
        };
        Ok((self.renew(&seen).await?, true))
    }

    /// Replaces the session whose access token was `seen`, unless another caller already did
    /// while this one waited for the lock. Every renewal goes through here.
    async fn renew(&self, seen: &Secret) -> Result<Secret, Error> {
        let mut token = self.token.write().await;
        if token.access_token.expose() == seen.expose() {
            *token = match &self.account_id {
                Some(account_id) => self.renew_stored(account_id, seen).await?,
                None => self.spend(&token).await?,
            };
        }
        Ok(duplicate(&token.access_token))
    }

    /// Renews the session stored for `account_id` and stores the outcome, all under the account's
    /// [`session_lock`]: another client of it, in this process or not, may have renewed it since this
    /// one read it, and its session is then used rather than spending a refresh token GOG no longer
    /// takes. A session logged out meanwhile stays so.
    async fn renew_stored(&self, account_id: &str, seen: &Secret) -> Result<Token, Error> {
        let _guard = session_lock::hold(account_id).await;
        let failed = |err: anyhow::Error| Error::Store {
            reason: format!("{err:#}"),
        };
        let Some(stored) = session::stored(account_id).await.map_err(failed)? else {
            return Err(Error::Rejected {
                call: "token refresh",
                reason: "the account was logged out".to_owned(),
            });
        };
        if stored.access_token.expose() != seen.expose() && !stored.expires_within(HANDOUT_MARGIN_SECS) {
            tracing::debug!(account_id, "another caller renewed the GOG session, using it");
            return Ok(stored);
        }
        let renewed = self.spend(&stored).await?;
        session::store(account_id, &renewed).await.map_err(failed)?;
        tracing::info!(account_id, "stored the renewed GOG session");
        Ok(renewed)
    }

    /// The session GOG gives for `token`'s refresh token, held to the account it replaces: the
    /// session store would otherwise file another account's tokens under this account's id.
    async fn spend(&self, token: &Token) -> Result<Token, Error> {
        let renewed = auth::refresh(&self.http, &token.refresh_token).await?;
        if renewed.user_id != token.user_id {
            return Err(Error::Rejected {
                call: "token refresh",
                reason: "renewed session belongs to another account".to_owned(),
            });
        }
        Ok(renewed)
    }

    /// Sends an authorized GET and hands the body to `accept`. A rejection with an access token
    /// GOG revoked before its expiry is worth one refresh and one more try, unless that token
    /// was itself just renewed.
    pub(super) async fn get<T, U>(
        &self,
        call: &Call,
        host: Host,
        path: &str,
        query: &[(&str, &str)],
        accept: impl Fn(T) -> Result<U, Error>,
    ) -> Result<U, Error>
    where
        T: DeserializeOwned,
    {
        let (access_token, renewed) = self.access_token().await?;
        let request = |bearer: &str| {
            self.http
                .get(host.url(path))
                .query(query)
                .bearer_auth(bearer)
                .header("CSRF", "csrf=true")
        };
        match send(request(access_token.expose()), call).await.and_then(&accept) {
            Err(Error::Rejected { .. }) if !renewed => {
                let fresh = self.renew(&access_token).await?;
                send(request(fresh.expose()), call).await.and_then(accept)
            }
            answer => answer,
        }
    }
}

/// A client with no session of its own.
///
/// It serves GOG's public endpoints and the content-system calls, which bear an access token the
/// caller took from a [`Client`] beforehand so that a long install or verify does not hold the
/// account's session. The token is sent as it is: a rejection is the caller's to renew.
pub struct Sessionless {
    http: reqwest::Client,
}

impl Sessionless {
    /// # Errors
    ///
    /// [`Error::Setup`] when the HTTP client cannot be built.
    #[inline]
    pub fn new() -> Result<Self, Error> {
        Ok(Self { http: http_client()? })
    }

    /// Sends a GET to `host` and reads its 2xx body as `T`.
    pub(super) async fn get<T>(
        &self,
        call: &Call,
        host: Host,
        path: &str,
        query: &[(&str, &str)],
        bearer: Option<&str>,
    ) -> Result<T, Error>
    where
        T: DeserializeOwned,
    {
        let body = self
            .get_bytes(call, &host.url(path), host.name(), query, bearer)
            .await?;
        parse(call, &body)
    }

    /// Sends a GET to `url`, whose host must be `host`, and returns its 2xx body. A redirect may
    /// only stay on that host, so that an answer from elsewhere is never read as this one's.
    pub(super) async fn get_bytes(
        &self,
        call: &Call,
        url: &str,
        host: &str,
        query: &[(&str, &str)],
        bearer: Option<&str>,
    ) -> Result<Vec<u8>, Error> {
        let mut request = self.http.get(url);
        // A URL that already carries its query keeps it byte for byte.
        if !query.is_empty() {
            request = request.query(query);
        }
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        let response = self.answer(call, request, host).await?;
        read(response, call).await
    }

    /// A request of any method to `url`, to be sent through [`Sessionless::answer`].
    pub(super) fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.http.request(method, url)
    }

    /// Sends `request` and keeps its 2xx answer, which must come from `host`.
    pub(super) async fn answer(&self, call: &Call, request: RequestBuilder, host: &str) -> Result<Response, Error> {
        let response = receive(request, call).await?;
        if response.url().host_str() != Some(host) {
            return Err(Error::Malformed {
                call: call.name,
                reason: "answered from another host".to_owned(),
            });
        }
        Ok(response)
    }
}

/// reqwest's own default has no timeout, so an answer GOG stalls on would hang the caller
/// forever; every call here is a small JSON round trip, so one flat timeout covers the whole
/// request. Redirects stay on GOG's hosts over HTTPS, since the bearer token rides along.
fn http_client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .https_only(true)
        .redirect(redirect::Policy::custom(|attempt| {
            let is_gog = attempt.url().scheme() == "https"
                && attempt
                    .url()
                    .host_str()
                    .is_some_and(|host| Host::ALL.iter().any(|known| known.name() == host));
            if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else if is_gog {
                attempt.follow()
            } else {
                attempt.error("redirected off GOG")
            }
        }))
        .build()
        .map_err(Error::Setup)
}

/// Sends `request` and reads a 2xx body of at most `call.max_body` bytes as `T`.
pub(super) async fn send<T>(request: RequestBuilder, call: &Call) -> Result<T, Error>
where
    T: DeserializeOwned,
{
    let response = receive(request, call).await?;
    parse(call, &read(response, call).await?)
}

/// Sends `request` and keeps the answer when its status is a success.
async fn receive(request: RequestBuilder, call: &Call) -> Result<Response, Error> {
    let response = request.send().await.map_err(|err| Error::network(call.name, err))?;
    let status = response.status();
    if call.refused.contains(&status) {
        return Err(Error::Rejected {
            call: call.name,
            reason: format!("HTTP {}", status.as_u16()),
        });
    }
    if !status.is_success() {
        return Err(Error::Unavailable {
            call: call.name,
            status: status.as_u16(),
        });
    }
    Ok(response)
}

/// The body of `response`, refused once it grows past `call.max_body` bytes.
pub(super) async fn read(mut response: Response, call: &Call) -> Result<Vec<u8>, Error> {
    let too_large = || Error::Malformed {
        call: call.name,
        reason: format!("body larger than {} bytes", call.max_body),
    };
    let declared = response
        .content_length()
        .and_then(|length| usize::try_from(length).ok());
    if declared.is_some_and(|length| length > call.max_body) {
        return Err(too_large());
    }
    let mut body = Vec::with_capacity(declared.unwrap_or_default());
    while let Some(chunk) = response.chunk().await.map_err(|err| Error::network(call.name, err))? {
        if body.len().saturating_add(chunk.len()) > call.max_body {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

/// Reads `body` as `T`, quoting none of it when `call.has_secrets`.
pub(super) fn parse<T>(call: &Call, body: &[u8]) -> Result<T, Error>
where
    T: DeserializeOwned,
{
    serde_json::from_slice(body).map_err(|err| Error::Malformed {
        call: call.name,
        reason: if call.has_secrets {
            format!("not the expected JSON at line {}, column {}", err.line(), err.column())
        } else {
            err.to_string()
        },
    })
}
