//! Artwork from the links stores and mod listings give, for the app's own art cache and for what is
//! written into Steam's: one client that only reaches the internet ([`origin`]) and stops at a cap.

mod origin;

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use reqwest::redirect;
use url::Url;

use origin::{Guard, Reach, Resolver};

pub use origin::Refused;

/// Far above any cover or hero, so that a wrong or hostile file can't exhaust memory.
pub const MAX_BYTES: usize = 32 << 20;

const MAX_REDIRECTS: usize = 5;

const MAX_LINK_LEN: usize = 1024;

/// `None` when it can't be built: a default client would follow a link or a redirect to plain HTTP,
/// or into the local network.
static CLIENT: LazyLock<Option<ArtClient>> = LazyLock::new(|| {
    ArtClient::new(Reach::Internet)
        .inspect_err(|err| tracing::error!(%err, "could not build the artwork client, no artwork is downloaded"))
        .ok()
});

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("there is no artwork client to request it with")]
    NoClient,
    #[error("the artwork link {url} does not read: {source}")]
    Link { url: String, source: url::ParseError },
    #[error("refusing {url}: {source}")]
    Refused { url: String, source: Refused },
    #[error("{0}")]
    Request(#[from] reqwest::Error),
    #[error("{url} is larger than {MAX_BYTES} bytes")]
    TooLarge { url: String },
}

/// The file at `url`, a link written by someone else.
///
/// # Errors
/// When `url` is not HTTPS or leads into the local network, redirects included, when the request
/// fails, or when the file outgrows [`MAX_BYTES`].
#[inline]
pub async fn download(url: &str) -> Result<Vec<u8>, Error> {
    match CLIENT.as_ref() {
        Some(client) => client.download(url).await,
        None => Err(Error::NoClient),
    }
}

/// `url` when it may be kept as an artwork link: HTTPS, bounded, with no control characters or
/// spaces. For every link a store's API answers with, because the app reads a `file://` one from
/// this machine: those are only its own.
#[must_use]
#[inline]
pub fn https_link(url: Option<&str>) -> Option<String> {
    let url = url?.trim();
    (url.len() <= MAX_LINK_LEN
        && url.starts_with("https://")
        && !url.chars().any(|c| c.is_control() || c.is_whitespace()))
    .then(|| url.to_owned())
}

struct ArtClient {
    http: reqwest::Client,
    guard: Arc<Guard>,
}

impl ArtClient {
    fn new(reach: Reach) -> reqwest::Result<Self> {
        Self::build(reach, reqwest::Client::builder())
    }

    fn build(reach: Reach, builder: reqwest::ClientBuilder) -> reqwest::Result<Self> {
        let guard = Arc::new(Guard::new(reach));
        let redirects = Arc::clone(&guard);
        let http = builder
            .https_only(reach.is_https_only())
            .dns_resolver(Resolver(Arc::clone(&guard)))
            .redirect(redirect::Policy::custom(move |attempt| {
                if attempt.previous().len() > MAX_REDIRECTS {
                    return attempt.error("too many redirects");
                }
                match redirects.check(attempt.url()) {
                    Ok(()) => attempt.follow(),
                    Err(err) => attempt.error(err),
                }
            }))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .build()?;
        Ok(Self { http, guard })
    }

    async fn download(&self, url: &str) -> Result<Vec<u8>, Error> {
        let target = Url::parse(url).map_err(|source| Error::Link {
            url: url.to_owned(),
            source,
        })?;
        self.guard.check(&target).map_err(|source| Error::Refused {
            url: url.to_owned(),
            source,
        })?;
        let mut response = self.http.get(target).send().await?.error_for_status()?;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if chunk.len() > MAX_BYTES.saturating_sub(bytes.len()) {
                return Err(Error::TooLarge { url: url.to_owned() });
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

    #[tokio::test]
    async fn plain_http_art_is_never_requested() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}/art", listener.local_addr()?);
        assert!(download(&url).await.is_err());
        let accepted = listener.accept();
        assert!(accepted.is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock));
        Ok(())
    }

    #[tokio::test]
    async fn an_oversized_download_is_cut_off() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/art", listener.local_addr()?);
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let _ = stream.read(&mut [0; 1024])?;
            stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")?;
            stream.write_all(&vec![0; MAX_BYTES + 1])
        });
        let read = ArtClient::new(Reach::TestServer)?.download(&url).await;
        assert!(matches!(read, Err(Error::TooLarge { .. })), "{:?}", read.err());
        // The client may hang up before the last byte, which the server sees as a failed write.
        drop(server.join());
        Ok(())
    }

    /// Answers one connection with `response`, returning its port and what was asked.
    fn serve_once(response: String) -> std::io::Result<(u16, std::thread::JoinHandle<std::io::Result<String>>)> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept()?;
            let mut request = [0; 1024];
            let read = stream.read(&mut request)?;
            stream.write_all(response.as_bytes())?;
            Ok(String::from_utf8_lossy(request.get(..read).unwrap_or_default()).into_owned())
        });
        Ok((port, server))
    }

    #[tokio::test]
    async fn a_redirect_into_the_local_network_is_not_followed() -> Result<()> {
        let inside = std::net::TcpListener::bind("127.0.0.1:0")?;
        inside.set_nonblocking(true)?;
        let port = inside.local_addr()?.port();
        for host in ["localhost", "127.0.0.2", "[::ffff:127.0.0.1]", "2130706434"] {
            let (outside, server) = serve_once(format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{host}:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ))?;
            let client = ArtClient::new(Reach::TestServer)?;
            let Err(err) = client.download(&format!("http://127.0.0.1:{outside}/art")).await else {
                return Err(format!("{host} was followed").into());
            };
            assert!(matches!(err, Error::Request(_)), "{err:?}");
            drop(server.join());
            let accepted = inside.accept();
            assert!(
                accepted.is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock),
                "{host} was reached"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_proxy_on_this_machine_still_works() -> Result<()> {
        let (port, server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nart".to_owned())?;
        let proxied = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://localhost:{port}"))?);
        let client = ArtClient::build(Reach::TestServer, proxied)?;
        assert_eq!(client.download("http://images.gog.com/art").await?, b"art");
        let request = server.join().map_err(|_| "the proxy panicked")??;
        assert!(request.starts_with("GET http://images.gog.com/art"), "{request}");
        assert!(client.download("http://localhost/art").await.is_err());
        Ok(())
    }

    /// Needs the resolver in the client: nothing in the link itself is local.
    #[tokio::test]
    async fn a_public_name_pointing_at_this_machine_is_not_connected_to() -> Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let client = ArtClient::new(Reach::TestServer)?;
        client.guard.add_target("localhost".to_owned());
        let url = format!("http://localhost:{}/art", listener.local_addr()?.port());
        assert!(client.http.get(url).send().await.is_err());
        let accepted = listener.accept();
        assert!(accepted.is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock));
        Ok(())
    }

    #[test]
    fn only_https_links_are_kept() {
        let link = "https://images.gog.com/a.jpg?namespace=gamesdb";
        assert_eq!(https_link(Some(&format!(" {link}\n"))).as_deref(), Some(link));
        let long = format!("https://images.gog.com/{}", "a".repeat(MAX_LINK_LEN));
        for refused in [
            "",
            "file:///etc/passwd",
            "FILE:///etc/passwd",
            "http://images.gog.com/a.jpg",
            "data:image/png;base64,AA==",
            "/etc/passwd",
            "//images.gog.com/a.jpg",
            "https://images.gog.com/a b.jpg",
            "https://images.gog.com/a\0.jpg",
            &long,
        ] {
            assert_eq!(https_link(Some(refused)), None, "{refused}");
        }
        assert_eq!(https_link(None), None);
    }
}
