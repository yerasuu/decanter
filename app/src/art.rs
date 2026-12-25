//! GOG's cover, icon and background art, fetched once and kept on disk at
//! the size it's drawn at — and a PS dump's own icon, read from the dump
//! the same way through a `file://` URL.
//!
//! The webview build pointed `<img src>` straight at GOG's CDN and let
//! WebKit's HTTP cache deal with it. GPUI's own URI loader keeps nothing
//! between launches, so a 700-game library would re-download every icon on
//! every start; this keeps a copy in the library's `decanter/art` instead
//! and hands GPUI a plain file path.
//!
//! What GPUI holds in memory is the decoded bitmap, so the copy on disk is
//! scaled down to the box it fills on screen first: a 26 px sidebar icon
//! used to decode from a 392×220 source, 30 times the pixels it needed.
//! GPUI's asset cache also never lets go of anything, so decoded images
//! are tracked here and the least recently drawn are dropped once
//! [`DECODED_BUDGET`] is passed. The files on disk are bounded the same way
//! by [`disk`].

mod disk;
mod origin;

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};

use gpui::{
    App, Asset, Global, ImageAssetLoader, ImageCacheError, ImageSource, RenderImage, Resource, SharedString, Size,
    Window,
};
use image::{DynamicImage, ImageFormat, ImageReader, Limits, imageops::FilterType};
use reqwest::redirect;
use tokio::io::AsyncReadExt as _;
use url::Url;

use origin::{Guard, Reach, Resolver};

static TOKIO: OnceLock<tokio::runtime::Handle> = OnceLock::new();
/// `None` when it can't be built: a default client would follow a link or a redirect to plain HTTP,
/// or into the local network.
static CLIENT: LazyLock<Option<ArtClient>> = LazyLock::new(|| {
    ArtClient::new(Reach::Internet)
        .inspect_err(|err| tracing::error!(%err, "could not build the artwork client, no artwork is downloaded"))
        .ok()
});

const MAX_REDIRECTS: usize = 5;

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
}

/// Caps on art, far above any cover or hero, so that a wrong or hostile file can't exhaust memory.
const MAX_ART_BYTES: usize = 32 << 20;
const MAX_ART_SIDE: u32 = 8192;
const MAX_DECODE_ALLOC: u64 = 256 << 20;

/// Decoded bytes kept across every window before the least recently drawn
/// image is dropped. A full screen of shelves plus a detail hero is well
/// under half of this, so nothing on screen is ever the one evicted.
const DECODED_BUDGET: usize = 24 * 1024 * 1024;

/// GPUI loads assets on its own background threads, outside the tokio
/// context `main` enters on the UI thread — so downloads are handed to the
/// runtime explicitly.
pub fn init(handle: tokio::runtime::Handle) {
    let _ = TOKIO.set(handle);
}

fn cache_dir() -> Option<PathBuf> {
    decanter_core::bootstrap::data_dir().map(|dir| dir.join("art"))
}

/// One URL at one on-screen size, in device pixels — the same art drawn
/// in two places (a cover on its shelf and as a detail page's fallback
/// hero) is two files.
#[derive(Clone, PartialEq, Eq, Hash)]
struct ArtKey {
    url: SharedString,
    width: u32,
    height: u32,
}

/// No extension: what's stored may be GOG's WebP as downloaded or a
/// re-encoded JPEG/PNG, and GPUI sniffs the format from the bytes anyway.
fn cache_path(key: &ArtKey) -> Option<PathBuf> {
    cache_dir().map(|dir| {
        dir.join(format!(
            "{:x}-{}x{}",
            md5::compute(key.url.as_bytes()),
            key.width,
            key.height
        ))
    })
}

/// GOG's image CDNs (`images*.gog-statics.com`, and `images.gog.com` for
/// GamesDB's art) serve every image as WebP too, at a half to two thirds
/// of the bytes of the JPEG the APIs link to.
fn webp_variant(url: &str) -> Option<String> {
    if !url.contains(".gog-statics.com/") && !url.starts_with("https://images.gog.com/") {
        return None;
    }
    let (path, query) = url
        .split_once('?')
        .map_or((url, None), |(path, query)| (path, Some(query)));
    let stem = path.strip_suffix(".jpg").or_else(|| path.strip_suffix(".png"));
    stem.map(|stem| match query {
        Some(query) => format!("{stem}.webp?{query}"),
        None => format!("{stem}.webp"),
    })
}

async fn get(url: &str) -> anyhow::Result<Vec<u8>> {
    match CLIENT.as_ref() {
        Some(client) => get_with(client, url).await,
        None => Err(anyhow::anyhow!("no artwork client to request {url} with")),
    }
}

async fn get_with(client: &ArtClient, url: &str) -> anyhow::Result<Vec<u8>> {
    let target = Url::parse(url).map_err(|err| anyhow::anyhow!("artwork link {url}: {err}"))?;
    client
        .guard
        .check(&target)
        .map_err(|err| anyhow::anyhow!("refusing {url}: {err}"))?;
    let response = match client.http.get(target).send().await {
        Ok(response) => response,
        Err(err) => return Err(anyhow::anyhow!("requesting {url}: {err}")),
    };
    let mut response = match response.error_for_status() {
        Ok(response) => response,
        Err(err) => return Err(anyhow::anyhow!("fetching {url}: {err}")),
    };
    let mut bytes = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) if bytes.len().saturating_add(chunk.len()) <= MAX_ART_BYTES => {
                bytes.extend_from_slice(&chunk);
            }
            Ok(Some(_)) => return Err(anyhow::anyhow!("{url} is larger than {MAX_ART_BYTES} bytes")),
            Ok(None) => return Ok(bytes),
            Err(err) => return Err(anyhow::anyhow!("reading {url}: {err}")),
        }
    }
}

fn decode(bytes: &[u8]) -> anyhow::Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|err| anyhow::anyhow!("decoding: {err}"))?;
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_ART_SIDE);
    limits.max_image_height = Some(MAX_ART_SIDE);
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    reader.decode().map_err(|err| anyhow::anyhow!("decoding: {err}"))
}

/// Scales `bytes` down until it just covers `width`×`height` — GPUI draws
/// art with `ObjectFit::Cover`, so the shorter side is the one that has to
/// fill the box. Art that's already no bigger is kept byte for byte.
fn fit(bytes: Vec<u8>, width: u32, height: u32) -> anyhow::Result<Vec<u8>> {
    let image = crate::achv_try!(decode(&bytes));
    let scale = f64::max(
        f64::from(width) / f64::from(image.width()),
        f64::from(height) / f64::from(image.height()),
    );
    if scale >= 1. {
        return Ok(bytes);
    }
    let resized = image.resize_exact(
        (f64::from(image.width()) * scale).ceil() as u32,
        (f64::from(image.height()) * scale).ceil() as u32,
        FilterType::Triangle,
    );
    let mut encoded = Cursor::new(Vec::new());
    // JPEG has no alpha channel; the odd transparent icon stays PNG.
    let written = if resized.color().has_alpha() {
        resized.write_to(&mut encoded, ImageFormat::Png)
    } else {
        DynamicImage::ImageRgb8(resized.into_rgb8())
            .write_with_encoder(image::codecs::jpeg::JpegEncoder::new_with_quality(&mut encoded, 85))
    };
    match written {
        Ok(()) => Ok(encoded.into_inner()),
        Err(err) => Err(anyhow::anyhow!("re-encoding: {err}")),
    }
}

async fn download(key: ArtKey, path: PathBuf) -> anyhow::Result<()> {
    let bytes = crate::achv_try!(read(&key.url).await);
    crate::achv_try!(store(&key, &path, bytes).await);
    Ok(())
}

pub fn file_url(path: &Path) -> String {
    format!("file://{}", path.display())
}

async fn read(url: &str) -> anyhow::Result<Vec<u8>> {
    match url.strip_prefix("file://") {
        Some(local) => read_file(local)
            .await
            .map_err(|err| anyhow::anyhow!("reading {local}: {err}")),
        None => fetch(url).await,
    }
}

async fn read_file(path: &str) -> std::io::Result<Vec<u8>> {
    let cap = u64::try_from(MAX_ART_BYTES).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    tokio::fs::File::open(path)
        .await?
        .take(cap.saturating_add(1))
        .read_to_end(&mut bytes)
        .await?;
    if bytes.len() > MAX_ART_BYTES {
        return Err(std::io::Error::other(format!("larger than {MAX_ART_BYTES} bytes")));
    }
    Ok(bytes)
}

/// Square side a game's task bar icon is stored at, at most: what a
/// desktop draws icons at, with room for a large panel at double scale.
const DESKTOP_ICON: u32 = 256;

/// Writes `url`'s art to `dest` as a PNG, scaled down to
/// [`DESKTOP_ICON`] when bigger: a desktop entry's icon has to be a format
/// every desktop reads, which GOG's JPEG and WEBP art isn't.
pub async fn save_png(url: &str, dest: &Path) -> anyhow::Result<()> {
    let bytes = crate::achv_try!(read(url).await);
    let png = tokio::task::spawn_blocking(move || {
        let image = decode(&bytes)?;
        let image = if image.width() > DESKTOP_ICON || image.height() > DESKTOP_ICON {
            image.thumbnail(DESKTOP_ICON, DESKTOP_ICON)
        } else {
            image
        };
        let mut encoded = Cursor::new(Vec::new());
        image
            .write_to(&mut encoded, ImageFormat::Png)
            .map_err(|err| anyhow::anyhow!("encoding: {err}"))?;
        anyhow::Ok(encoded.into_inner())
    });
    let png = match png.await {
        Ok(Ok(png)) => png,
        Ok(Err(err)) => return Err(anyhow::anyhow!("{url}: {err}")),
        Err(err) => return Err(anyhow::anyhow!("converting {url}: {err}")),
    };
    if let Some(dir) = dest.parent() {
        crate::achv_try!(tokio::fs::create_dir_all(dir).await);
    }
    let partial = dest.with_extension("part");
    crate::achv_try!(tokio::fs::write(&partial, &png).await);
    crate::achv_try!(tokio::fs::rename(&partial, dest).await);
    Ok(())
}

async fn fetch(url: &str) -> anyhow::Result<Vec<u8>> {
    let bytes = match webp_variant(url) {
        Some(webp) => match get(&webp).await {
            Ok(bytes) => bytes,
            Err(err) => {
                tracing::debug!(url, %err, "no webp variant, fetching the original");
                crate::achv_try!(get(url).await)
            }
        },
        None => crate::achv_try!(get(url).await),
    };
    Ok(bytes)
}

async fn store(key: &ArtKey, path: &Path, bytes: Vec<u8>) -> anyhow::Result<()> {
    // Decoding and resampling is CPU work; the runtime only has two
    // workers, and they're for I/O.
    let (width, height) = (key.width, key.height);
    let fitted = match tokio::task::spawn_blocking(move || fit(bytes, width, height)).await {
        Ok(Ok(fitted)) => fitted,
        Ok(Err(err)) => return Err(anyhow::anyhow!("{}: {err}", key.url)),
        Err(err) => return Err(anyhow::anyhow!("scaling {}: {err}", key.url)),
    };
    if let Some(dir) = path.parent()
        && let Err(err) = tokio::fs::create_dir_all(dir).await
    {
        return Err(anyhow::anyhow!("creating the art cache: {err}"));
    }
    // Written aside and renamed into place, so a half-written file never
    // passes for a cached one after a crash.
    let partial = path.with_extension("part");
    if let Err(err) = tokio::fs::write(&partial, &fitted).await {
        return Err(anyhow::anyhow!("writing {}: {err}", partial.display()));
    }
    if let Err(err) = tokio::fs::rename(&partial, path).await {
        return Err(anyhow::anyhow!("moving {} into place: {err}", path.display()));
    }
    if let Some(dir) = path.parent() {
        disk::stored(dir, fitted.len());
    }
    Ok(())
}

enum CachedArt {}

impl Asset for CachedArt {
    type Source = ArtKey;
    type Output = Result<Arc<Path>, Arc<anyhow::Error>>;

    fn load(key: Self::Source, _: &mut App) -> impl Future<Output = Self::Output> + Send + 'static {
        async move {
            let Some(path) = cache_path(&key) else {
                return Err(Arc::new(anyhow::anyhow!("no library to keep artwork in")));
            };
            if path.is_file() {
                return Ok(Arc::from(path));
            }
            let Some(tokio) = TOKIO.get() else {
                return Err(Arc::new(anyhow::anyhow!("art cache used before init")));
            };
            let url = key.url.clone();
            match tokio.spawn(download(key, path.clone())).await {
                Ok(Ok(())) => Ok(Arc::from(path)),
                Ok(Err(err)) => {
                    tracing::debug!(%url, %err, "could not fetch artwork");
                    Err(Arc::new(err))
                }
                Err(err) => Err(Arc::new(anyhow::anyhow!("artwork download task failed: {err}"))),
            }
        }
    }
}

/// Every decoded image [`source`] has handed out, by when it was last
/// drawn — the eviction GPUI's asset cache doesn't do on its own.
#[derive(Default)]
struct Decoded {
    images: HashMap<Arc<Path>, (Arc<RenderImage>, Instant)>,
    bytes: usize,
    eviction_scheduled: bool,
}

impl Global for Decoded {}

/// Art drawn this recently is never evicted, however far over budget:
/// everything on screen is redrawn every frame, so this keeps it all, and
/// a screen that needs more than the budget just runs over it for a while
/// rather than dropping and reloading its own images in a loop.
const IN_VIEW: Duration = Duration::from_millis(500);

/// How many decoded images are kept and their bytes, for the memory log.
pub fn decoded_stats(cx: &App) -> (usize, usize) {
    cx.try_global::<Decoded>()
        .map_or((0, 0), |decoded| (decoded.images.len(), decoded.bytes))
}

fn decoded_bytes(image: &RenderImage) -> usize {
    (0..image.frame_count())
        .map(|frame| image.as_bytes(frame).map_or(0, <[u8]>::len))
        .sum()
}

fn remember(path: &Arc<Path>, image: &Arc<RenderImage>, window: &mut Window, cx: &mut App) {
    let decoded = cx.default_global::<Decoded>();
    let now = Instant::now();
    if let Some((_, drawn)) = decoded.images.get_mut(path) {
        *drawn = now;
        return;
    }
    decoded.bytes = decoded.bytes.saturating_add(decoded_bytes(image));
    decoded.images.insert(Arc::clone(path), (Arc::clone(image), now));
    if let Some(tokio) = TOKIO.get() {
        let path = Arc::clone(path);
        drop(tokio.spawn_blocking(move || disk::touch(&path)));
    }
    // Deferred to the next frame: images later in this one haven't been
    // marked drawn yet, and would look like the oldest.
    if decoded.bytes > DECODED_BUDGET && !decoded.eviction_scheduled {
        decoded.eviction_scheduled = true;
        window.on_next_frame(evict);
    }
}

fn evict(window: &mut Window, cx: &mut App) {
    let decoded = cx.default_global::<Decoded>();
    decoded.eviction_scheduled = false;
    let mut evicted = Vec::new();
    while decoded.bytes > DECODED_BUDGET {
        let Some(oldest) = decoded
            .images
            .iter()
            .filter(|(_, (_, drawn))| drawn.elapsed() >= IN_VIEW)
            .min_by_key(|(_, (_, drawn))| *drawn)
            .map(|(candidate, _)| Arc::clone(candidate))
        else {
            break;
        };
        if let Some((image, _)) = decoded.images.remove(&oldest) {
            decoded.bytes = decoded.bytes.saturating_sub(decoded_bytes(&image));
            evicted.push((oldest, image));
        }
    }
    for (path, image) in evicted {
        cx.remove_asset::<ImageAssetLoader>(&Resource::Path(path));
        cx.drop_image(image, Some(window));
    }
}

fn is_missing(err: &ImageCacheError) -> bool {
    matches!(err, ImageCacheError::Io(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// An image source for a remote artwork URL, stored and decoded at `size`
/// (logical pixels — the box the image is laid out in); the view
/// re-renders once it has arrived. Pair with `img(..).with_fallback(..)`
/// for the placeholder.
pub fn source(url: &str, size: Size<f32>) -> ImageSource {
    let url = SharedString::from(url.to_owned());
    ImageSource::Custom(Arc::new(move |window: &mut Window, cx: &mut App| {
        let scale = window.scale_factor();
        let key = ArtKey {
            url: url.clone(),
            width: (size.width * scale).ceil() as u32,
            height: (size.height * scale).ceil() as u32,
        };
        match window.use_asset::<CachedArt>(&key, cx)? {
            Ok(path) => {
                let loaded = window.use_asset::<ImageAssetLoader>(&Resource::Path(Arc::clone(&path)), cx);
                match &loaded {
                    Some(Ok(image)) => remember(&path, image, window, cx),
                    // Dropped from disk since this session first drew it: GPUI would keep the failure
                    // until the next start, so both assets are forgotten and it's downloaded again.
                    Some(Err(err)) if is_missing(err) => {
                        cx.remove_asset::<ImageAssetLoader>(&Resource::Path(path));
                        cx.remove_asset::<CachedArt>(&key);
                        drop(window.use_asset::<CachedArt>(&key, cx));
                        return None;
                    }
                    Some(Err(_)) | None => {}
                }
                loaded
            }
            Err(err) => Some(Err(ImageCacheError::Other(err))),
        }
    }))
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    #[test]
    fn art_wider_than_the_cap_is_not_decoded() -> anyhow::Result<()> {
        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_luma8(MAX_ART_SIDE + 1, 1).write_to(&mut png, ImageFormat::Png)?;
        assert!(fit(png.into_inner(), 1, 1).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn an_oversized_local_file_is_refused() -> anyhow::Result<()> {
        let path = std::env::temp_dir().join(format!("decanter-art-{}", std::process::id()));
        std::fs::File::create(&path)?.set_len(u64::try_from(MAX_ART_BYTES)? + 1)?;
        let read = read(&file_url(&path)).await;
        std::fs::remove_file(&path)?;
        assert!(read.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn storing_art_trims_a_cache_over_its_budget() -> anyhow::Result<()> {
        let dir = std::env::temp_dir().join(format!("decanter-art-store-{}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let old = dir.join(format!("{:x}-1600x400", md5::compute("old")));
        let file = std::fs::File::create(&old)?;
        // Sparse: it takes no room on disk.
        file.set_len(2 << 30)?;
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)?;
        drop(file);

        let mut png = Cursor::new(Vec::new());
        DynamicImage::new_luma8(4, 4).write_to(&mut png, ImageFormat::Png)?;
        let key = ArtKey {
            url: "https://images.gog.com/new.png".into(),
            width: 4,
            height: 4,
        };
        let new = dir.join(format!("{:x}-4x4", md5::compute(key.url.as_bytes())));
        store(&key, &new, png.into_inner()).await?;
        for _ in 0..500 {
            if !old.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let (is_old_kept, is_new_kept) = (old.exists(), new.exists());
        std::fs::remove_dir_all(&dir)?;
        assert!(!is_old_kept && is_new_kept);
        Ok(())
    }

    #[test]
    fn only_a_missing_file_is_downloaded_again() {
        let io = |kind: std::io::ErrorKind| ImageCacheError::from(std::io::Error::from(kind));
        assert!(is_missing(&io(std::io::ErrorKind::NotFound)));
        assert!(!is_missing(&io(std::io::ErrorKind::PermissionDenied)));
        assert!(!is_missing(&ImageCacheError::Asset("broken".into())));
    }

    #[tokio::test]
    async fn plain_http_art_is_never_requested() -> anyhow::Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        listener.set_nonblocking(true)?;
        let url = format!("http://{}/art", listener.local_addr()?);
        assert!(get(&url).await.is_err());
        let accepted = listener.accept();
        assert!(accepted.is_err_and(|err| err.kind() == std::io::ErrorKind::WouldBlock));
        Ok(())
    }

    #[tokio::test]
    async fn an_oversized_download_is_cut_off() -> anyhow::Result<()> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/art", listener.local_addr()?);
        let server = std::thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            let _ = stream.read(&mut [0; 1024])?;
            stream.write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n")?;
            stream.write_all(&vec![0; MAX_ART_BYTES + 1])
        });
        assert!(get_with(&ArtClient::new(Reach::TestServer)?, &url).await.is_err());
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
    async fn a_redirect_into_the_local_network_is_not_followed() -> anyhow::Result<()> {
        let inside = std::net::TcpListener::bind("127.0.0.1:0")?;
        inside.set_nonblocking(true)?;
        let port = inside.local_addr()?.port();
        for host in ["localhost", "127.0.0.2", "[::ffff:127.0.0.1]", "2130706434"] {
            let (outside, server) = serve_once(format!(
                "HTTP/1.1 302 Found\r\nLocation: http://{host}:{port}/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            ))?;
            let client = ArtClient::new(Reach::TestServer)?;
            let Err(err) = get_with(&client, &format!("http://127.0.0.1:{outside}/art")).await else {
                anyhow::bail!("{host} was followed");
            };
            assert!(format!("{err:?}").contains("requesting"), "{err:?}");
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
    async fn a_proxy_on_this_machine_still_works() -> anyhow::Result<()> {
        let (port, server) =
            serve_once("HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nart".to_owned())?;
        let proxied = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://localhost:{port}"))?);
        let client = ArtClient::build(Reach::TestServer, proxied)?;
        assert_eq!(get_with(&client, "http://images.gog.com/art").await?, b"art");
        let request = server.join().map_err(|_| anyhow::anyhow!("the proxy panicked"))??;
        assert!(request.starts_with("GET http://images.gog.com/art"), "{request}");
        assert!(get_with(&client, "http://localhost/art").await.is_err());
        Ok(())
    }

    /// Needs the resolver in the client: nothing in the link itself is local.
    #[tokio::test]
    async fn a_public_name_pointing_at_this_machine_is_not_connected_to() -> anyhow::Result<()> {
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
}
