//! Discard rejected input and parser causes before callers add context.
pub use crate::strict_json::decode_internally_tagged;
use serde::{Deserialize, de::DeserializeOwned};
use std::{collections::BTreeMap, io, path::Path};

#[derive(Debug)]
pub enum ParseError {
    Toml(&'static str, Option<usize>),
    Environment(&'static str, Option<usize>),
    EnvironmentIo(io::ErrorKind),
    Json(usize),
    Uuid,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Toml(kind, offset) => {
                write!(f, "TOML {kind}")?;
                if let Some(offset) = offset {
                    write!(f, " at byte offset {offset}")?;
                }
                Ok(())
            }
            Self::Environment(kind, index) => {
                write!(f, "invalid {kind}")?;
                if let Some(index) = index {
                    write!(f, " at index {index}")?;
                }
                Ok(())
            }
            Self::EnvironmentIo(kind) => write!(f, "cannot read environment file ({kind})"),
            Self::Json(0) => f.write_str("invalid JSON"),
            Self::Json(line) => write!(f, "invalid JSON at line {line}"),
            Self::Uuid => f.write_str("invalid treasury UUID"),
        }
    }
}
impl std::error::Error for ParseError {}

pub(crate) fn toml_error(parse: &toml::de::Error) -> ParseError {
    let kind = match parse.message() {
        message if message.starts_with("unknown field") => "unknown field",
        message if message.ends_with("expected a boolean") => "expected a boolean",
        crate::network::INVALID_SOCKS_ENDPOINT => crate::network::INVALID_SOCKS_ENDPOINT,
        _ => "invalid syntax or value",
    };
    ParseError::Toml(kind, parse.span().map(|span| span.start))
}

pub fn parse_toml<'de, T: Deserialize<'de>>(input: &'de str) -> Result<T, ParseError> {
    toml::from_str(input).map_err(|e| toml_error(&e))
}

pub fn decode_toml<T: DeserializeOwned>(value: toml::Value) -> Result<T, ParseError> {
    value.try_into().map_err(|e| toml_error(&e))
}

pub fn parse_json<T: DeserializeOwned>(input: &[u8]) -> Result<T, ParseError> {
    crate::strict_json::from_slice(input).map_err(|e| ParseError::Json(e.line()))
}

pub fn decode_json<T: DeserializeOwned>(value: &serde_json::Value) -> Result<T, ParseError> {
    crate::strict_json::decode_value(value).map_err(|e| ParseError::Json(e.line()))
}

pub fn treasury_id(text: &str) -> Result<uuid::Uuid, ParseError> {
    uuid::Uuid::parse_str(text).map_err(|_| ParseError::Uuid)
}

pub(crate) fn env_name(name: &str) -> Result<&str, ParseError> {
    let mut bytes = name.bytes();
    if matches!(bytes.next(), Some(b'A'..=b'Z' | b'a'..=b'z' | b'_'))
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        Ok(name)
    } else {
        Err(ParseError::Environment("environment reference", None))
    }
}

/// Legacy lookups may accept other spellings. Only display portable names.
pub(crate) fn diagnostic_env_name(name: &str) -> &str {
    env_name(name).unwrap_or("<invalid name>")
}

pub fn environment() -> Result<BTreeMap<String, String>, ParseError> {
    let unicode = |s: std::ffi::OsString| {
        s.into_string()
            .map_err(|_| ParseError::Environment("environment encoding", None))
    };
    std::env::vars_os()
        .map(|(name, value)| Ok((unicode(name)?, unicode(value)?)))
        .collect()
}

fn env_error(error: dotenvy::Error) -> ParseError {
    match error {
        dotenvy::Error::LineParse(_, index) => {
            ParseError::Environment("environment file entry", Some(index))
        }
        dotenvy::Error::Io(io) => ParseError::EnvironmentIo(io.kind()),
        _ => ParseError::Environment("environment file", None),
    }
}
pub fn parse_env_file(path: &Path) -> Result<BTreeMap<String, String>, ParseError> {
    dotenvy::from_path_iter(path)
        .map_err(env_error)?
        .map(|entry| entry.map_err(env_error))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejected_values_are_absent_before_context_or_terminal_rendering() {
        let raw = r#"mode = "PRIVATE_VALUE""#;
        let table = parse_toml::<toml::Value>(raw).unwrap();
        let parsed = serde_json::json!({"mode":"PRIVATE_VALUE"});
        for error in [
            parse_toml::<crate::network::NetworkPolicy>(raw).unwrap_err(),
            decode_toml::<crate::network::NetworkPolicy>(table).unwrap_err(),
            decode_json::<crate::network::NetworkPolicy>(&parsed).unwrap_err(),
            parse_json::<crate::network::NetworkPolicy>(&serde_json::to_vec(&parsed).unwrap())
                .unwrap_err(),
            treasury_id("PRIVATE_VALUE").unwrap_err(),
        ] {
            let wrapped = anyhow::Error::new(error).context("configuration");
            assert!(!format!("{wrapped:#} {wrapped:?}").contains("PRIVATE_VALUE"));
            assert_eq!(wrapped.chain().count(), 2);
        }
    }

    #[test]
    fn environment_file_drops_rejected_line_and_parser_cause() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), "TOKEN=PRIVATE_VALUE broken\n").unwrap();
        let error = parse_env_file(file.path()).unwrap_err();
        assert!(matches!(error, ParseError::Environment(_, Some(_))));
        assert!(!format!("{error:?} {error}").contains("PRIVATE_VALUE"));

        let missing = file.path().with_file_name("missing-PRIVATE_SECRET.env");
        let io_error = parse_env_file(&missing).unwrap_err();
        assert!(matches!(
            io_error,
            ParseError::EnvironmentIo(io::ErrorKind::NotFound)
        ));
        assert!(!format!("{io_error:?} {io_error}").contains("PRIVATE_SECRET"));
    }

    #[test]
    fn json_decoders_reject_positional_records_and_toml_tagged_unknown_fields() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Pair {
            _a: u32,
            _b: u32,
        }
        assert!(parse_json::<Pair>(b"[1, 2]").is_err());
        assert!(decode_json::<Pair>(&serde_json::json!([1, 2])).is_err());

        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(rename_all = "snake_case", deny_unknown_fields)]
        enum Kind {
            Alpha { count: u32 },
        }
        #[derive(Debug, PartialEq)]
        struct Entry(Kind);
        impl<'de> Deserialize<'de> for Entry {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                decode_internally_tagged(deserializer, "kind").map(Self)
            }
        }
        assert_eq!(
            parse_toml::<Entry>("kind = \"alpha\"\ncount = 3\n").unwrap(),
            Entry(Kind::Alpha { count: 3 })
        );
        let err = parse_toml::<Entry>("kind = \"alpha\"\nextra = \"PRIVATE_VALUE\"\n").unwrap_err();
        assert!(
            matches!(err, ParseError::Toml("unknown field", _)),
            "{err:?}"
        );
        assert!(!format!("{err:?} {err}").contains("PRIVATE_VALUE"));
    }
}
