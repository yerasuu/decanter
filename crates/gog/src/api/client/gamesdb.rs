// SPDX-License-Identifier: GPL-3.0-or-later
//! GOG's GamesDB API: public, unauthenticated, and the same catalog data Heroic uses. Not gog
//! 0.5.0's `get_game_details`, which hits `embed.gog.com/account/...` and rate limits
//! hard under the one-call-per-owned-game pattern a full library listing needs.

use decanter_runtime::artwork::https_link;
use serde::Deserialize;

use super::Error;
use super::http::{Call, Host, Sessionless};

const RELEASE: Call = Call {
    name: "GamesDB release",
    refused: &[],
    max_body: 4 << 20,
    has_secrets: false,
};

/// A GOG release, keyed by the same numeric product id the owned games list returns.
#[derive(Deserialize)]
#[non_exhaustive]
pub struct Release {
    pub title: Localized,
    pub summary: Option<Localized>,
    pub icon: Option<Image>,
    pub game: GameDetails,
}

#[derive(Deserialize)]
#[non_exhaustive]
pub struct GameDetails {
    pub cover: Option<Image>,
    pub vertical_cover: Option<Image>,
    pub background: Option<Image>,
    #[serde(default)]
    pub developers: Vec<Company>,
    #[serde(default)]
    pub publishers: Vec<Company>,
    #[serde(default)]
    pub genres: Vec<Genre>,
    pub first_release_date: Option<String>,
    pub aggregated_rating: Option<f64>,
}

#[derive(Deserialize)]
#[non_exhaustive]
pub struct Company {
    pub name: String,
}

#[derive(Deserialize)]
#[non_exhaustive]
pub struct Genre {
    pub name: Localized,
}

/// GamesDB text fields are keyed by locale, with `"*"` as the language-agnostic fallback.
#[derive(Deserialize)]
pub struct Localized {
    #[serde(rename = "*")]
    default: Option<String>,
    #[serde(rename = "en-US")]
    en_us: Option<String>,
}

impl Localized {
    #[inline]
    #[must_use]
    pub fn resolve(&self) -> Option<String> {
        self.en_us.clone().or_else(|| self.default.clone())
    }
}

/// A sized-image reference. `url_format` carries `{formatter}` (a size/crop variant selector) and
/// `{ext}` placeholders; substituting them with nothing and `jpg` yields a valid default-size
/// image URL.
#[derive(Deserialize)]
pub struct Image {
    url_format: String,
}

impl Image {
    /// `None` when what the template makes is no [`image_link`].
    #[inline]
    #[must_use]
    pub fn resolve(&self) -> Option<String> {
        image_link(&self.url_format.replace("{formatter}", "").replace("{ext}", "jpg"))
    }
}

/// An image link from a GOG answer, given the scheme GOG's `//host/...` ones leave out and refused
/// unless it is HTTPS.
pub(super) fn image_link(raw: &str) -> Option<String> {
    let raw = raw.trim();
    let link = match raw.strip_prefix("//") {
        Some(base) => https_link(Some(&format!("https://{base}"))),
        None => https_link(Some(raw)),
    };
    if link.is_none() && !raw.is_empty() {
        tracing::debug!(link = ?raw, "dropping an image link that is not HTTPS");
    }
    link
}

/// Parses GamesDB's `first_release_date` (e.g. `"2012-04-17T00:00:00+0000"`) into unix seconds;
/// `None` on any format surprise rather than failing the whole game, since this is decorative
/// metadata.
#[inline]
#[must_use]
pub fn parse_release_date(date: &str) -> Option<i64> {
    date.parse::<jiff::Timestamp>().ok().map(jiff::Timestamp::as_second)
}

impl Sessionless {
    /// One release's catalog data by GOG product id.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidInput`] for an id that is not positive, [`Error::Unavailable`] for a
    /// product GamesDB does not know (a 404), and the others when it cannot be asked or answers
    /// something unreadable.
    #[inline]
    pub async fn gamesdb_release(&self, id: i64) -> Result<Release, Error> {
        if id <= 0 {
            return Err(Error::InvalidInput { what: "product id" });
        }
        self.get(
            &RELEASE,
            Host::GamesDb,
            &format!("/platforms/gog/external_releases/{id}"),
            &[],
            None,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_template_only_makes_https_links() -> serde_json::Result<()> {
        for (template, expected) in [
            (
                "https://images.gog.com/a{formatter}.{ext}?namespace=gamesdb",
                Some("https://images.gog.com/a.jpg?namespace=gamesdb"),
            ),
            (
                "//images.gog.com/a{formatter}.{ext}",
                Some("https://images.gog.com/a.jpg"),
            ),
            ("file:///home/user/a.{ext}", None),
            ("fi{formatter}le:///etc/passwd", None),
            ("http://images.gog.com/a.jpg", None),
            ("/etc/passwd", None),
            ("", None),
        ] {
            let image: Image = serde_json::from_value(serde_json::json!({ "url_format": template }))?;
            assert_eq!(image.resolve().as_deref(), expected, "{template}");
        }
        Ok(())
    }
}
