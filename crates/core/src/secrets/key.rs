use core::fmt;

use super::{Secret, StoreError};
use crate::catalog::Storefront;

/// A GOG account id written in decimal never needs more digits than this.
const ACCOUNT_ID_MAX_LEN: usize = 20;
/// Amazon publishes no format for the `user_id` its device registration answers with, so the cap
/// is generous and only the characters a keyring entry name can carry safely pass.
const AMAZON_ID_MAX_LEN: usize = 128;
/// Epic's account ids are 32 hex digits as far as anyone has seen (UNVERIFIED), so the cap leaves
/// room and only the characters a keyring entry name can carry safely pass.
const EPIC_ID_MAX_LEN: usize = 64;
const NPID_LEN: core::ops::RangeInclusive<usize> = 3..=16;
/// psport refuses longer shadNet secrets, and so does the launch environment they travel in.
const SHADNET_MAX_LEN: usize = 1024;
const API_KEY_MAX_LEN: usize = 1024;
/// A serialized GOG `Token`, Amazon or Epic session is a few hundred bytes to a few kilobytes;
/// anything near this is not one.
const SESSION_MAX_LEN: usize = 16 << 10;

/// What a secret is, for logs and errors: never its value.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum SecretKind {
    AmazonSession,
    EpicSession,
    GogSession,
    ModioKey,
    NexusKey,
    ShadnetPassword,
    ShadnetToken,
    SteamGridDbKey,
}

impl fmt::Display for SecretKind {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::GogSession => "GOG session",
            Self::AmazonSession => "Amazon session",
            Self::EpicSession => "Epic session",
            Self::ModioKey => "mod.io API key",
            Self::NexusKey => "Nexus Mods API key",
            Self::ShadnetPassword => "shadNet password",
            Self::ShadnetToken => "shadNet token",
            Self::SteamGridDbKey => "SteamGridDB key",
        })
    }
}

/// A secret of a shadNet account, filed apart from the NPID that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShadnetSecret {
    Password,
    Token,
}

impl ShadnetSecret {
    const fn name(self) -> &'static str {
        match self {
            Self::Password => "password",
            Self::Token => "token",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Name {
    AmazonSession(String),
    EpicSession(String),
    GogSession(String),
    Nexus,
    Shadnet(String, ShadnetSecret),
    SteamGridDb,
    Modio,
}

/// Where one secret is filed.
///
/// Its parts are checked once, here, since they become the name of an entry in the OS keyring;
/// the names are the ones decanter has always used, so nothing stored earlier is lost.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretKey(Name);

impl SecretKey {
    pub const STEAMGRIDDB: Self = Self(Name::SteamGridDb);
    /// The user's own mod.io API key: decanter ships none (decision #1629).
    pub const MODIO: Self = Self(Name::Modio);
    /// The user's own personal Nexus Mods API key: decanter ships none (decision #1629).
    pub const NEXUS: Self = Self(Name::Nexus);

    /// # Errors
    ///
    /// [`StoreError::InvalidKey`] unless `account_id` is 1 to 128 ASCII letters, digits, `.`, `-`
    /// or `_`: the id names a keyring entry, where a `/` would split it.
    #[inline]
    pub fn amazon_session(account_id: &str) -> Result<Self, StoreError> {
        let is_id = (1..=AMAZON_ID_MAX_LEN).contains(&account_id.len())
            && account_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'));
        if is_id {
            Ok(Self(Name::AmazonSession(account_id.to_owned())))
        } else {
            Err(StoreError::InvalidKey {
                kind: SecretKind::AmazonSession,
            })
        }
    }

    /// # Errors
    ///
    /// [`StoreError::InvalidKey`] unless `account_id` is 1 to 64 ASCII letters, digits, `-` or
    /// `_`: the id names a keyring entry, where a `/` would split it.
    #[inline]
    pub fn epic_session(account_id: &str) -> Result<Self, StoreError> {
        let is_id = (1..=EPIC_ID_MAX_LEN).contains(&account_id.len())
            && account_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
        if is_id {
            Ok(Self(Name::EpicSession(account_id.to_owned())))
        } else {
            Err(StoreError::InvalidKey {
                kind: SecretKind::EpicSession,
            })
        }
    }

    /// # Errors
    ///
    /// [`StoreError::InvalidKey`] unless `account_id` is GOG's decimal account id.
    #[inline]
    pub fn gog_session(account_id: &str) -> Result<Self, StoreError> {
        let is_id = (1..=ACCOUNT_ID_MAX_LEN).contains(&account_id.len())
            && account_id.bytes().all(|byte| byte.is_ascii_digit());
        if is_id {
            Ok(Self(Name::GogSession(account_id.to_owned())))
        } else {
            Err(StoreError::InvalidKey {
                kind: SecretKind::GogSession,
            })
        }
    }

    /// # Errors
    ///
    /// [`StoreError::InvalidKey`] unless `npid` is 3 to 16 ASCII letters, digits, `-` or `_`,
    /// the rule psport's launcher and `bbport::online::check_npid` apply.
    #[inline]
    pub fn shadnet(npid: &str, secret: ShadnetSecret) -> Result<Self, StoreError> {
        let is_npid = NPID_LEN.contains(&npid.len())
            && npid
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
        if is_npid {
            Ok(Self(Name::Shadnet(npid.to_owned(), secret)))
        } else {
            Err(StoreError::InvalidKey {
                kind: Self::shadnet_kind(secret),
            })
        }
    }

    const fn shadnet_kind(secret: ShadnetSecret) -> SecretKind {
        match secret {
            ShadnetSecret::Password => SecretKind::ShadnetPassword,
            ShadnetSecret::Token => SecretKind::ShadnetToken,
        }
    }

    #[inline]
    #[must_use]
    pub const fn kind(&self) -> SecretKind {
        match &self.0 {
            Name::GogSession(_) => SecretKind::GogSession,
            Name::AmazonSession(_) => SecretKind::AmazonSession,
            Name::EpicSession(_) => SecretKind::EpicSession,
            Name::Shadnet(_, secret) => Self::shadnet_kind(*secret),
            Name::SteamGridDb => SecretKind::SteamGridDbKey,
            Name::Modio => SecretKind::ModioKey,
            Name::Nexus => SecretKind::NexusKey,
        }
    }

    /// The account id or NPID the secret belongs to: identifiers, fit for a log.
    #[inline]
    #[must_use]
    pub fn subject(&self) -> Option<&str> {
        match &self.0 {
            Name::GogSession(id) | Name::AmazonSession(id) | Name::EpicSession(id) => Some(id),
            Name::Shadnet(npid, _) => Some(npid),
            Name::SteamGridDb | Name::Modio | Name::Nexus => None,
        }
    }

    /// The entry's name under decanter's service in the keyring.
    pub(super) fn entry(&self) -> String {
        match &self.0 {
            Name::GogSession(id) => format!("{id}/{}", Storefront::Gog.as_str_name()),
            Name::AmazonSession(id) => format!("{id}/{}", Storefront::AmazonGames.as_str_name()),
            Name::EpicSession(id) => format!("{id}/{}", Storefront::EpicGames.as_str_name()),
            Name::Shadnet(npid, secret) => format!("shadnet/{npid}/{}", secret.name()),
            Name::SteamGridDb => "steamgriddb/api_key".to_owned(),
            Name::Modio => "modio/api_key".to_owned(),
            Name::Nexus => "nexusmods/api_key".to_owned(),
        }
    }

    /// The key an entry name stands for, the inverse of [`SecretKey::entry`]; the old
    /// `SteamGridDB` name too. `None` for a name nothing here writes.
    pub(super) fn from_entry(entry: &str) -> Option<Self> {
        let parts: Vec<&str> = entry.split('/').collect();
        match parts.as_slice() {
            ["steamgriddb", "api_key"] => Some(Self::STEAMGRIDDB),
            ["modio", "api_key"] => Some(Self::MODIO),
            ["nexusmods", "api_key"] => Some(Self::NEXUS),
            ["steamgriddb", legacy] if *legacy == Storefront::Unspecified.as_str_name() => Some(Self::STEAMGRIDDB),
            ["shadnet", npid, "password"] => Self::shadnet(npid, ShadnetSecret::Password).ok(),
            ["shadnet", npid, "token"] => Self::shadnet(npid, ShadnetSecret::Token).ok(),
            [id, storefront] if *storefront == Storefront::Gog.as_str_name() => Self::gog_session(id).ok(),
            [id, storefront] if *storefront == Storefront::AmazonGames.as_str_name() => Self::amazon_session(id).ok(),
            [id, storefront] if *storefront == Storefront::EpicGames.as_str_name() => Self::epic_session(id).ok(),
            _ => None,
        }
    }

    /// The name this secret was filed under before it had its own: the `SteamGridDB` key went
    /// through the storefront-session API as if it were a session of an unknown storefront.
    pub(super) fn legacy_entry(&self) -> Option<String> {
        match &self.0 {
            Name::SteamGridDb => Some(format!("steamgriddb/{}", Storefront::Unspecified.as_str_name())),
            Name::GogSession(_)
            | Name::AmazonSession(_)
            | Name::EpicSession(_)
            | Name::Shadnet(..)
            | Name::Modio
            | Name::Nexus => None,
        }
    }

    /// Refuses what the stores would take but nothing that reads it back could use.
    pub(super) fn check(&self, secret: &Secret) -> Result<(), StoreError> {
        let max = match &self.0 {
            Name::GogSession(_) | Name::AmazonSession(_) | Name::EpicSession(_) => SESSION_MAX_LEN,
            Name::Shadnet(..) => SHADNET_MAX_LEN,
            Name::SteamGridDb | Name::Modio | Name::Nexus => API_KEY_MAX_LEN,
        };
        let value = secret.expose();
        if value.len() > max {
            return Err(StoreError::TooLarge {
                kind: self.kind(),
                reason: format!("over {max} bytes"),
            });
        }
        if value.contains('\0') {
            return Err(StoreError::Refused {
                kind: self.kind(),
                reason: "holds a NUL character".to_owned(),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_key_comes_back_from_its_entry_name() -> Result<(), StoreError> {
        for key in [
            SecretKey::gog_session("46899977096215655")?,
            SecretKey::amazon_session("amzn1.account.A-b_c")?,
            SecretKey::epic_session("0123456789abcdef0123456789abcdef")?,
            SecretKey::shadnet("Player_1-a", ShadnetSecret::Password)?,
            SecretKey::shadnet("Player_1-a", ShadnetSecret::Token)?,
            SecretKey::STEAMGRIDDB,
            SecretKey::MODIO,
            SecretKey::NEXUS,
        ] {
            assert_eq!(SecretKey::from_entry(&key.entry()).as_ref(), Some(&key), "{key:?}");
            if let Some(legacy) = key.legacy_entry() {
                assert_eq!(SecretKey::from_entry(&legacy), Some(key));
            }
        }
        Ok(())
    }

    #[test]
    fn ids_that_would_split_or_forge_an_entry_name_are_refused() {
        for bad in ["", "a/b", "../a", "a\\b", "a b", "a\0", "a\n", "ñ"] {
            assert!(SecretKey::gog_session(bad).is_err(), "{bad:?}");
            assert!(SecretKey::amazon_session(bad).is_err(), "{bad:?}");
            assert!(SecretKey::epic_session(bad).is_err(), "{bad:?}");
            assert!(SecretKey::shadnet(bad, ShadnetSecret::Token).is_err(), "{bad:?}");
        }
        assert!(SecretKey::gog_session(&"1".repeat(ACCOUNT_ID_MAX_LEN + 1)).is_err());
        assert!(SecretKey::amazon_session(&"a".repeat(AMAZON_ID_MAX_LEN + 1)).is_err());
        assert!(SecretKey::epic_session(&"a".repeat(EPIC_ID_MAX_LEN + 1)).is_err());
        assert!(SecretKey::shadnet("ab", ShadnetSecret::Token).is_err());
    }

    #[test]
    fn a_name_nothing_writes_stands_for_no_key() {
        let gog = Storefront::Gog.as_str_name();
        let forged = [
            String::new(),
            "/".to_owned(),
            "steamgriddb".to_owned(),
            "modio/api_key/more".to_owned(),
            "shadnet/../password".to_owned(),
            "shadnet/player/other".to_owned(),
            format!("/{gog}"),
            format!("letters/{gog}"),
            format!("1/2/{gog}"),
            "1/STOREFRONT_UNKNOWN".to_owned(),
        ];
        for name in forged {
            assert_eq!(SecretKey::from_entry(&name), None, "{name:?}");
        }
    }
}
