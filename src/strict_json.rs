//! Validate untrusted JSON before any map or floating-point conversion.
//! Raw consumers keep the original tokens, including opaque SDK metadata.
use serde::{Deserialize, de::Error as _};
use serde_json::{Error, Number, Result, Value, value::RawValue};
use std::{borrow::Cow, collections::BTreeSet};

/// Framing alone gives no authority to project fields or numbers.
pub(crate) fn frame(bytes: &[u8]) -> Result<&RawValue> {
    serde_json::from_slice(bytes)
}

pub(crate) fn from_slice<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    let document = Document::parse(bytes, Numbers::Exact)?;
    document.decode()
}

pub(crate) fn from_str<'a, T: Deserialize<'a>>(text: &'a str) -> Result<T> {
    from_slice(text.as_bytes())
}

/// Check a complete MCP message before rmcp converts arguments to maps.
pub fn validate_mcp_message(bytes: &[u8]) -> Result<()> {
    Document::parse(bytes, Numbers::Exact).map(drop)
}

/// Plain text is allowed only when the entire input fails JSON framing.
/// After framing, a rejected field or value invalidates the evidence.
pub fn provider_json(text: &str) -> Result<Option<Value>> {
    let document = match Document::parse(text.as_bytes(), Numbers::Exact) {
        Ok(document) => document,
        Err(error) if error.is_syntax() || error.is_eof() => return Ok(None),
        Err(error) => return Err(error),
    };
    document.decode().map(Some)
}

/// For consumers decoding opaque subtrees as RawValue instead of Value.
pub(crate) fn raw<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    Document::parse(bytes, Numbers::Raw)?.decode()
}

#[derive(Clone, Copy)]
enum Numbers {
    Exact,
    Raw,
    Challenge,
}

impl Numbers {
    fn check(
        self,
        token: &str,
        text: &str,
        pos: usize,
        projection: &mut Option<Vec<u8>>,
    ) -> Result<()> {
        if matches!(self, Self::Raw) || exact_number(token) {
            return Ok(());
        }
        if matches!(self, Self::Exact) {
            return Err(Error::custom("JSON number cannot be represented exactly"));
        }
        // A non-integer placeholder cannot satisfy a version or timeout
        // check. The SDK signs bounded terms. The final v2 payload restores
        // the original selected offer.
        let view = projection.get_or_insert_with(|| text.as_bytes().to_vec());
        view[pos..pos + token.len()].fill(b' ');
        view[pos..pos + 3].copy_from_slice(b"0.0");
        Ok(())
    }
}

fn validate_string<'a>(
    keys: Option<&mut BTreeSet<Cow<'a, str>>>,
    token: &'a str,
    rest: &str,
) -> Result<()> {
    if rest.trim_ascii_start().starts_with(':') {
        return insert_key(keys, token);
    }
    // RawValue skips Unicode validation in escaped string values.
    if token.contains('\\') {
        serde_json::from_str::<String>(token)?;
    }
    Ok(())
}

fn insert_key<'a>(keys: Option<&mut BTreeSet<Cow<'a, str>>>, token: &'a str) -> Result<()> {
    let key = match serde_json::from_str::<&str>(token) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(serde_json::from_str::<String>(token)?),
    };
    if key == "$serde_json::private::RawValue" || !keys.is_some_and(|keys| keys.insert(key)) {
        return Err(Error::custom("ambiguous JSON field"));
    }
    Ok(())
}

struct Document<'a> {
    original: &'a RawValue,
    projection: Option<Vec<u8>>,
}

impl<'a> Document<'a> {
    fn decode<T: Deserialize<'a>>(&self) -> Result<T> {
        serde_json::from_str(self.original.get())
    }

    fn parse(bytes: &'a [u8], numbers: Numbers) -> Result<Self> {
        let original = frame(bytes)?;
        // Once framing succeeds, a malformed key or scalar is an ambiguous
        // document. Only a framing error can denote a non-JSON wrapper.
        Self::validate(original, numbers).map_err(|error| {
            if error.is_data() {
                error
            } else {
                Error::custom("invalid JSON token")
            }
        })
    }

    fn validate(original: &'a RawValue, numbers: Numbers) -> Result<Self> {
        // RawValue has already checked the grammar. Scan iteratively so a
        // nested raw child cannot reset serde's recursion guard at each level.
        let text = original.get();
        let mut projection = None;
        let mut objects = Vec::<BTreeSet<Cow<'_, str>>>::new();
        // RawValue skips serde_json's recursion check. Match the pinned
        // decoder's 128-level budget before allocating per-object key sets.
        let mut remaining_depth = 128_u8;
        let mut pos = 0;
        while pos < text.len() {
            match text.as_bytes()[pos] {
                byte @ (b'{' | b'[') => {
                    remaining_depth -= 1;
                    if remaining_depth == 0 {
                        return Err(Error::custom("JSON decoder depth exceeded"));
                    }
                    if byte == b'{' {
                        objects.push(BTreeSet::new());
                    }
                }
                byte @ (b'}' | b']') => {
                    remaining_depth += 1;
                    if byte == b'}' {
                        objects.pop();
                    }
                }
                b'"' | b'-' | b'0'..=b'9' => {
                    let token = serde_json::Deserializer::from_str(&text[pos..])
                        .into_iter::<&RawValue>()
                        .next()
                        .ok_or_else(|| Error::custom("missing JSON token"))??
                        .get();
                    let end = pos + token.len();
                    if token.starts_with('"') {
                        validate_string(objects.last_mut(), token, &text[end..])?;
                    } else {
                        numbers.check(token, text, pos, &mut projection)?;
                    }
                    pos = end;
                    continue;
                }
                _ => {}
            }
            pos += 1;
        }
        Ok(Self {
            original,
            projection,
        })
    }
}

/// Only v2 supports opaque annotations beyond the numeric range of Value.
/// The projection never supplies signed bytes or the journaled offer.
pub(crate) struct Challenge {
    pub view: Value,
    pub offers: Vec<Box<RawValue>>,
    pub exact_extensions: bool,
}
pub(crate) fn challenge(bytes: &[u8]) -> Result<Challenge> {
    let document = Document::parse(bytes, Numbers::Challenge)?;
    let value: Value = match &document.projection {
        None => document.decode(),
        Some(view) => serde_json::from_slice(view),
    }
    .map_err(|_| Error::custom("invalid challenge document"))?;
    if document.projection.is_some() && (value["x402Version"] != 2 || !value["accepts"].is_array())
    {
        return Err(Error::custom("ambiguous challenge number"));
    }
    #[derive(Deserialize)]
    struct Original {
        accepts: Vec<Box<RawValue>>,
        extensions: Option<Box<RawValue>>,
    }
    let mut exact_extensions = true;
    let offers = if value["accepts"].is_array() {
        let original = document.decode::<Original>()?;
        if document.projection.is_some()
            && let Some(raw) = original.extensions
        {
            exact_extensions = from_str::<Value>(raw.get()).is_ok();
        }
        original.accepts
    } else {
        Vec::new()
    };
    Ok(Challenge {
        view: value,
        offers,
        exact_extensions,
    })
}

fn exact_number(token: &str) -> bool {
    let Ok(number) = serde_json::from_str::<Number>(token) else {
        return false;
    };
    if !number.is_f64() {
        return true;
    }
    if !token.contains(['.', 'e', 'E']) {
        return token == "-0";
    }
    // Compare decimal values, allowing equivalent exponent and trailing-zero
    // spellings without ever using floating-point equality.
    let Some(input) = decimal(token) else {
        return false;
    };
    decimal(&number.to_string()).is_some_and(|output| input == output)
}

fn decimal(token: &str) -> Option<(bool, String, i64)> {
    let (mantissa, exponent) = token.split_once(['e', 'E']).unwrap_or((token, "0"));
    let (whole, fraction) = mantissa
        .trim_start_matches('-')
        .split_once('.')
        .unwrap_or((mantissa.trim_start_matches('-'), ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_matches('0');
    if significant.is_empty() {
        return Some((false, String::new(), 0));
    }
    let trailing = digits.len() - digits.trim_end_matches('0').len();
    let scale = exponent
        .parse::<i64>()
        .ok()?
        .checked_sub(fraction.len() as i64)?
        .checked_add(trailing as i64)?;
    Some((token.starts_with('-'), significant.to_owned(), scale))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_nested_ambiguous_keys_before_map_decoding() {
        for text in [
            r#"{"x":[{"a":1,"\u0061":2}]}"#,
            r#"{"x":{"$serde_json::private::RawValue":"{}"}}"#,
        ] {
            assert!(from_str::<Value>(text).is_err());
            assert!(raw::<&RawValue>(text.as_bytes()).is_err());
        }
        assert!(from_str::<Value>(r#"[{"a":1},{"a":2}]"#).is_ok());
    }

    #[test]
    fn raw_numbers_survive_while_lossy_policy_reads_fail() {
        for token in [
            "18446744073709551617",
            "-9223372036854775809",
            "1e400",
            "3000.00000000000000001",
            "1e-400",
        ] {
            assert!(from_str::<Value>(token).is_err());
            assert_eq!(raw::<&RawValue>(token.as_bytes()).unwrap().get(), token);
        }
        for token in [
            "0.000010213635939124969",
            "18446744073709551615",
            "-0",
            "3000.0",
            "3.00e3",
            "1.25e-7",
        ] {
            assert!(from_str::<Value>(token).is_ok(), "{token}");
        }
    }
}
