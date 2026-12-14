//! What the user adds to one game's launch: environment variables and program arguments, each
//! typed on one line the way Steam's launch options are (`NAME=value "NAME=two words"`).
//!
//! The text is checked where it is saved ([`parse_env`], [`split`]) and parsed again at launch,
//! so a row edited outside the app that no longer parses is skipped in the log instead of
//! starting the game with half of it.

/// Prefix of the variables decanter itself passes to a game (decanter-hook's product and log).
const RESERVED_PREFIX: &str = "DECANTER_";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum LaunchOptionsError {
    #[error("unclosed {0} quote")]
    UnclosedQuote(char),
    #[error("a backslash with nothing after it")]
    TrailingBackslash,
    #[error("{0:?} is not NAME=value")]
    NotAssignment(String),
    #[error("{0:?} is not a valid variable name")]
    InvalidName(String),
    #[error("{0} is set by decanter itself")]
    Reserved(String),
}

/// Splits `text` into words as a shell would, without running one: whitespace separates, single
/// quotes keep everything, double quotes keep everything but `\"` and `\\`, and a backslash
/// outside quotes escapes the next character. No expansion of any kind.
pub fn split(text: &str) -> Result<Vec<String>, LaunchOptionsError> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        match ch {
            quote @ ('\'' | '"') => {
                in_word = true;
                loop {
                    match chars.next() {
                        None => return Err(LaunchOptionsError::UnclosedQuote(quote)),
                        Some(end) if end == quote => break,
                        Some('\\') if quote == '"' => match chars.next() {
                            Some(escaped @ ('"' | '\\')) => word.push(escaped),
                            Some(other) => {
                                word.push('\\');
                                word.push(other);
                            }
                            None => return Err(LaunchOptionsError::UnclosedQuote(quote)),
                        },
                        Some(inside) => word.push(inside),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.push(chars.next().ok_or(LaunchOptionsError::TrailingBackslash)?);
            }
            space if space.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            other => {
                in_word = true;
                word.push(other);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    Ok(words)
}

/// `NAME=value` words. A name is what POSIX allows in one (letters, digits and `_`, not starting
/// with a digit), and `DECANTER_*` is refused since decanter-hook reads those.
pub fn parse_env(text: &str) -> Result<Vec<(String, String)>, LaunchOptionsError> {
    split(text)?
        .into_iter()
        .map(|word| {
            let (name, value) = word
                .split_once('=')
                .ok_or_else(|| LaunchOptionsError::NotAssignment(word.clone()))?;
            let valid = !name.is_empty()
                && !name.starts_with(|ch: char| ch.is_ascii_digit())
                && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
            if !valid {
                return Err(LaunchOptionsError::InvalidName(name.to_owned()));
            }
            if name.starts_with(RESERVED_PREFIX) {
                return Err(LaunchOptionsError::Reserved(name.to_owned()));
            }
            Ok((name.to_owned(), value.to_owned()))
        })
        .collect()
}
