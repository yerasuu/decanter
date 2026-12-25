//! The field a parse error stopped at.
//!
//! `serde_json` says where a parse failed by line and column only; walking the raw JSON up to
//! that point names the field, so a rejection can say which one without a path-tracking
//! deserializer.

use serde::Deserialize;
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde_json::error::Category;

use super::{Rejection, Rule};
use crate::schema::Setting;

/// Every key of [`crate::schema`] but the settings', which [`Setting`] itself lists.
const SCHEMA_KEYS: &[&str] = &[
    "Errno",
    "Sce",
    "action",
    "calls",
    "cause",
    "code",
    "commit",
    "count",
    "date",
    "decanter",
    "driver",
    "errno",
    "failed",
    "failure",
    "fault",
    "fps_mean",
    "fps_min",
    "frames",
    "game",
    "gpu",
    "kind",
    "message",
    "model",
    "module",
    "name",
    "offset",
    "os",
    "os_version",
    "perf",
    "product",
    "profile",
    "psport",
    "samples",
    "sce",
    "schema",
    "settings",
    "side",
    "signal",
    "slots",
    "status",
    "stubs",
    "symbol",
    "system",
    "template",
    "title_id",
    "type",
    "unimplemented",
    "value",
    "vendor",
    "version",
    "worst_frame_ms",
];

enum Level {
    Object { key: Option<String>, expects_key: bool },
    Array { index: usize },
}

pub fn rejection(bytes: &[u8], error: &serde_json::Error) -> Rejection {
    let text = error.to_string();
    let rule = match error.classify() {
        Category::Io | Category::Syntax | Category::Eof => Rule::Syntax,
        Category::Data if text.starts_with("unknown field") => Rule::UnknownField,
        Category::Data if text.starts_with("missing field") => Rule::MissingField,
        Category::Data if text.starts_with("duplicate field") => Rule::DuplicateField,
        Category::Data if text.starts_with("unknown variant") => Rule::UnknownVariant,
        Category::Data => Rule::WrongType,
    };
    let mut path = path_at(bytes, offset(bytes, error.line(), error.column()));
    if rule == Rule::MissingField
        && let Some(name) = text.split('`').nth(1)
    {
        push_key(&mut path, name);
    }
    Rejection::new(path, rule)
}

fn offset(bytes: &[u8], line: usize, column: usize) -> usize {
    let start: usize = bytes
        .split(|&b| b == b'\n')
        .take(line.saturating_sub(1))
        .map(|l| l.len() + 1)
        .sum();
    start + column.saturating_sub(1)
}

fn is_schema_key(key: &str) -> bool {
    SCHEMA_KEYS.contains(&key) || Setting::deserialize(StrDeserializer::<ValueError>::new(key)).is_ok()
}

/// A key that is not one of the schema's own names may be the private part, so it is not echoed.
fn push_key(path: &mut String, key: &str) {
    if !path.is_empty() {
        path.push('.');
    }
    path.push_str(if is_schema_key(key) { key } else { "<key>" });
}

fn path_at(bytes: &[u8], offset: usize) -> String {
    let mut stack: Vec<Level> = Vec::new();
    let mut at = 0;
    while at <= offset && at < bytes.len() {
        match bytes[at] {
            b'{' => stack.push(Level::Object {
                key: None,
                expects_key: true,
            }),
            b'[' => stack.push(Level::Array { index: 0 }),
            b'}' | b']' => {
                stack.pop();
            }
            b',' => match stack.last_mut() {
                Some(Level::Object { expects_key, .. }) => *expects_key = true,
                Some(Level::Array { index }) => *index += 1,
                None => {}
            },
            b':' => {
                if let Some(Level::Object { expects_key, .. }) = stack.last_mut() {
                    *expects_key = false;
                }
            }
            b'"' => {
                let end = string_end(bytes, at + 1);
                if let Some(Level::Object { key, expects_key: true }) = stack.last_mut() {
                    *key = Some(String::from_utf8_lossy(bytes.get(at + 1..end).unwrap_or_default()).into_owned());
                }
                at = end;
            }
            _ => {}
        }
        at += 1;
    }
    let mut path = String::new();
    for level in &stack {
        match level {
            Level::Object { key: Some(key), .. } => push_key(&mut path, key),
            Level::Object { key: None, .. } => {}
            Level::Array { index } => path.push_str(&format!("[{index}]")),
        }
    }
    path
}

fn string_end(bytes: &[u8], mut at: usize) -> usize {
    while let Some(&b) = bytes.get(at) {
        match b {
            b'\\' => at += 2,
            b'"' => return at,
            _ => at += 1,
        }
    }
    bytes.len()
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::schema::{
        Action, Build, Call, CallCode, Calls, Cause, DecanterReport, Failure, FailureKind, Fault, FaultSide, Frame,
        Game, Gpu, GpuVendor, Message, Os, Perf, Product, PsportReport, SCHEMA, Slot, System,
    };
    use crate::validate::validate;

    fn first_rejection(json: &str) -> Option<(String, Rule)> {
        let rejected = validate(json.as_bytes()).err()?;
        rejected.into_iter().next().map(|r| (r.path, r.rule))
    }

    #[test]
    fn an_unknown_key_is_never_echoed() {
        assert_eq!(
            first_rejection(r#"{"schema":2,"product":"psport","JohnSmith":1}"#),
            Some(("<key>".to_owned(), Rule::UnknownField))
        );
        assert_eq!(
            first_rejection(r#"{"schema":2,"product":"psport","settings":{"john_smith":"on"}}"#),
            Some(("settings.<key>".to_owned(), Rule::UnknownVariant))
        );
    }

    #[test]
    fn a_schema_key_still_names_the_field() {
        assert_eq!(
            first_rejection(r#"{"schema":2,"product":"psport","settings":{"hdr":1}}"#),
            Some(("settings.hdr".to_owned(), Rule::WrongType))
        );
        assert_eq!(
            first_rejection(r#"{"schema":2,"product":"psport","system":{}}"#),
            Some(("system.os".to_owned(), Rule::MissingField))
        );
    }

    fn collect_keys(value: &Value, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                for (key, inner) in map {
                    out.push(key.clone());
                    collect_keys(inner, out);
                }
            }
            Value::Array(list) => list.iter().for_each(|inner| collect_keys(inner, out)),
            _ => {}
        }
    }

    /// Struct literals without `..`, so a field added to the schema does not compile here until it is
    /// given a value, and then fails until [`SCHEMA_KEYS`] lists it.
    #[test]
    fn the_key_list_covers_the_schema() -> serde_json::Result<()> {
        let build = || Build {
            version: Some("1.2.3".to_owned()),
            commit: Some("abcdef0".to_owned()),
        };
        let system = || System {
            os: Os::Linux,
            os_version: Some(String::new()),
            gpu: Some(Gpu {
                vendor: GpuVendor::Amd,
                model: String::new(),
                driver: Some(String::new()),
            }),
        };
        let failure = || Failure {
            kind: FailureKind::Crash,
            message: Some(Message {
                template: String::new(),
                slots: vec![Slot::Number(1)],
                cause: Some(Cause {
                    template: String::new(),
                    slots: vec![Slot::Number(1)],
                }),
            }),
            count: 1,
        };
        let call = |code| {
            vec![Call {
                name: String::new(),
                count: 1,
                code: Some(code),
            }]
        };
        let decanter = DecanterReport {
            schema: SCHEMA,
            product: Product::Decanter,
            date: String::new(),
            decanter: build(),
            system: system(),
            action: Action::Other,
            failure: failure(),
        };
        let psport = PsportReport {
            schema: SCHEMA,
            product: Product::Psport,
            date: String::new(),
            decanter: build(),
            psport: build(),
            system: system(),
            game: Game {
                title_id: String::new(),
                name: Some(String::new()),
                version: Some(String::new()),
                profile: true,
            },
            settings: [(Setting::Hdr, String::new())].into(),
            failure: failure(),
            calls: Some(Calls {
                unimplemented: call(CallCode::Sce(1)),
                stubs: call(CallCode::Errno(1)),
                failed: call(CallCode::Sce(1)),
                status: call(CallCode::Sce(1)),
            }),
            fault: Some(Fault {
                side: FaultSide::Host,
                signal: 11,
                frames: vec![Frame {
                    module: Some(String::new()),
                    offset: 1,
                    symbol: Some(String::new()),
                }],
            }),
            perf: Some(Perf {
                samples: 1,
                fps_mean: 1.0,
                fps_min: 1.0,
                worst_frame_ms: 1.0,
            }),
        };
        let mut keys = Vec::new();
        collect_keys(&serde_json::to_value(decanter)?, &mut keys);
        collect_keys(&serde_json::to_value(psport)?, &mut keys);
        keys.retain(|key| !is_schema_key(key));
        assert!(keys.is_empty(), "missing from SCHEMA_KEYS: {keys:?}");
        Ok(())
    }
}
