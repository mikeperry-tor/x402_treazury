//! Validate untrusted JSON before any map or floating-point conversion.
//! Raw consumers keep the original tokens, including opaque SDK metadata.
use serde::{
    Deserialize,
    de::{
        DeserializeOwned, Deserializer, Error as _, IntoDeserializer, Visitor,
        value::{MapAccessDeserializer, MapDeserializer, SeqDeserializer},
    },
};
use serde_json::{Error, Number, Result, Value, value::RawValue};
use std::{borrow::Cow, collections::BTreeSet};

/// Framing alone gives no authority to project fields or numbers.
pub(crate) fn frame(bytes: &[u8]) -> Result<&RawValue> {
    framed_decode(bytes)
}

/// Decode a borrowed container of `&RawValue` frames whose elements are each
/// validated individually via `strict_json` afterward (used for best-effort
/// recovery of damaged multi-record manifests).
pub(crate) fn framed_decode<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T> {
    serde_json::from_slice(bytes)
}

/// Parse exact, unambiguous JSON directly into `Value` without an extra tree
/// copy (for large untyped documents such as OpenAPI specs).
pub(crate) fn value(bytes: &[u8]) -> Result<Value> {
    Document::parse(bytes, Numbers::Exact)?.decode()
}

pub(crate) fn value_str(text: &str) -> Result<Value> {
    value(text.as_bytes())
}

/// Decode an already-parsed `Value` while rejecting positional JSON arrays for
/// structs and struct variants. Note that serde's `#[serde(flatten)]` and
/// `#[serde(untagged)]` buffer subtrees through `Content`, which bypasses
/// `Records`; internally tagged enums should use `decode_internally_tagged`.
pub(crate) fn decode_value<T: DeserializeOwned>(value: &Value) -> Result<T> {
    T::deserialize(Records(value))
}

pub(crate) fn from_slice<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    let parsed = value(bytes)?;
    decode_value(&parsed)
}

pub(crate) fn from_str<T: DeserializeOwned>(text: &str) -> Result<T> {
    from_slice(text.as_bytes())
}

/// Decode an internally tagged enum by rewriting `{ tag: "variant", ...fields }`
/// into externally tagged `{ "variant": { ...fields } }` and decoding through
/// `Records`, avoiding serde's `Content` buffer and shadow structs.
pub fn decode_internally_tagged<'de, D, T>(
    deserializer: D,
    tag: &'static str,
) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let mut fields = serde_json::Map::<String, Value>::deserialize(deserializer)?;
    let variant = fields
        .remove(tag)
        .ok_or_else(|| serde::de::Error::missing_field(tag))?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| serde::de::Error::custom(format!("{tag} must be a string")))?;
    let mut tagged = serde_json::Map::with_capacity(1);
    tagged.insert(variant, Value::Object(fields));
    decode_value(&Value::Object(tagged)).map_err(serde::de::Error::custom)
}

struct Records<'a>(&'a Value);

impl<'de> IntoDeserializer<'de, Error> for Records<'de> {
    type Deserializer = Self;
    fn into_deserializer(self) -> Self {
        self
    }
}

impl<'de> Deserializer<'de> for Records<'de> {
    type Error = Error;

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        _: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_map(visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value> {
        if !self.0.is_array() {
            return Err(Error::custom("expected an array"));
        }
        self.deserialize_any(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        if !self.0.is_object() {
            return Err(Error::custom("expected a named record"));
        }
        self.deserialize_any(visitor)
    }

    // Pass the same decoder to each child. Only the destination type knows
    // whether a JSON array represents a list or a misplaced record.
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.0 {
            Value::Object(map) => MapDeserializer::new(
                map.iter()
                    .map(|(key, value)| (key.as_str(), Records(value))),
            )
            .deserialize_any(visitor),
            Value::Array(list) => {
                SeqDeserializer::new(list.iter().map(Records)).deserialize_any(visitor)
            }
            scalar => scalar.deserialize_any(visitor),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        if self.0.is_null() {
            visitor.visit_none()
        } else {
            visitor.visit_some(self)
        }
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        let Value::Object(map) = self.0 else {
            return self.0.deserialize_enum(name, variants, visitor);
        };
        if map.len() != 1 {
            return Err(Error::custom("expected one enum variant"));
        }
        let entries = map
            .iter()
            .map(|(key, value)| (key.as_str(), Records(value)));
        visitor.visit_enum(MapAccessDeserializer::new(MapDeserializer::new(entries)))
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple_struct identifier ignored_any
    }
}

/// Check a complete MCP message before rmcp converts arguments to maps.
pub fn validate_mcp_message(bytes: &[u8]) -> Result<()> {
    Document::parse(bytes, Numbers::Exact).map(drop)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpStdioFrame {
    Valid,
    AmbiguousRequest,
    AmbiguousNotification,
    InvalidSyntax,
}

/// Classify a complete stdio MCP JSON line without leaking rejected content.
/// Distinguishes ambiguous notifications (top-level object with `method` and no
/// `id`) so stdio transport drops them instead of forging an unsolicited error.
pub fn classify_mcp_stdio(bytes: &[u8]) -> McpStdioFrame {
    match Document::parse(bytes, Numbers::Exact) {
        Ok(_) => McpStdioFrame::Valid,
        Err(error) if error.is_data() => match frame(bytes) {
            Ok(raw) if is_top_level_notification(raw.get()) => McpStdioFrame::AmbiguousNotification,
            _ => McpStdioFrame::AmbiguousRequest,
        },
        Err(_) => McpStdioFrame::InvalidSyntax,
    }
}

fn decode_json_key(token: &str) -> Option<Cow<'_, str>> {
    match serde_json::from_str::<&str>(token) {
        Ok(s) => Some(Cow::Borrowed(s)),
        Err(_) => serde_json::from_str::<String>(token).ok().map(Cow::Owned),
    }
}

fn is_top_level_notification(text: &str) -> bool {
    let bytes = text.as_bytes();
    if bytes.first() != Some(&b'{') {
        return false;
    }
    let mut depth = 0usize;
    let mut pos = 0usize;
    let mut has_method = false;
    while pos < bytes.len() {
        match bytes[pos] {
            b'{' | b'[' => depth += 1,
            b'}' | b']' => depth = depth.saturating_sub(1),
            b'"' => {
                let Some(Ok(token)) = serde_json::Deserializer::from_str(&text[pos..])
                    .into_iter::<&RawValue>()
                    .next()
                else {
                    return false;
                };
                let token = token.get();
                let end = pos + token.len();
                if depth == 1 && text[end..].trim_ascii_start().starts_with(':') {
                    let Some(key) = decode_json_key(token) else {
                        return false;
                    };
                    if key == "id" {
                        return false;
                    }
                    has_method |= key == "method";
                }
                pos = end;
                continue;
            }
            _ => {}
        }
        pos += 1;
    }
    has_method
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
            exact_extensions = value_str(raw.get()).is_ok();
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

    #[test]
    fn named_records_reject_positional_structs_and_internally_tagged_arrays() {
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(deny_unknown_fields)]
        struct Row {
            id: u32,
        }
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(rename_all = "snake_case", deny_unknown_fields)]
        enum Wire {
            Empty {},
            WithRow { row: Row },
        }
        #[derive(Debug, PartialEq)]
        struct Tagged(Wire);
        impl<'de> Deserialize<'de> for Tagged {
            fn deserialize<D: Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                decode_internally_tagged(deserializer, "kind").map(Self)
            }
        }

        assert_eq!(from_str::<Row>(r#"{"id":7}"#).unwrap(), Row { id: 7 });
        assert!(from_str::<Row>("[7]").is_err());
        assert_eq!(
            from_str::<Tagged>(r#"{"kind":"empty"}"#).unwrap(),
            Tagged(Wire::Empty {})
        );
        assert_eq!(
            from_str::<Tagged>(r#"{"kind":"with_row","row":{"id":9}}"#).unwrap(),
            Tagged(Wire::WithRow { row: Row { id: 9 } })
        );
        for invalid in [
            r#"{"kind":"empty","extra":1}"#,
            r#"{"kind":"with_row","row":[9]}"#,
            r#"["empty"]"#,
            r#"{}"#,
            r#"{"kind":1}"#,
            r#"{"kind":null}"#,
            r#"{"kind":"unknown"}"#,
        ] {
            assert!(from_str::<Tagged>(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn records_enforces_named_payloads_across_enums_options_and_values() {
        #[derive(Debug, Deserialize, PartialEq)]
        struct Row {
            id: u32,
        }
        #[derive(Debug, Deserialize, PartialEq)]
        enum Event {
            Done,
            Named { row: Row },
            Pair(u32, Row),
            Single(Row),
        }
        assert_eq!(from_str::<Event>(r#""Done""#).unwrap(), Event::Done);
        assert_eq!(
            from_str::<Event>(r#"{"Pair":[1,{"id":2}]}"#).unwrap(),
            Event::Pair(1, Row { id: 2 })
        );
        assert_eq!(
            from_str::<Event>(r#"{"Single":{"id":3}}"#).unwrap(),
            Event::Single(Row { id: 3 })
        );
        assert_eq!(
            from_str::<Event>(r#"{"Named":{"row":{"id":4}}}"#).unwrap(),
            Event::Named { row: Row { id: 4 } }
        );
        for invalid in [
            r#"{"Named":[{"id":4}]}"#,
            r#"{"Named":{"row":[4]}}"#,
            r#"{"Pair":[1,[2]]}"#,
            r#"{"Single":[3]}"#,
            r#"{"Done":null,"Single":{"id":3}}"#,
        ] {
            assert!(from_str::<Event>(invalid).is_err(), "{invalid}");
        }

        #[derive(Deserialize)]
        struct Boxed {
            value: Value,
        }
        let raw_json = r#"[null,{"value":[[true],{"id":18446744073709551615}]}]"#;
        let parsed = value(raw_json.as_bytes()).unwrap();
        let rows: Vec<Option<Boxed>> = decode_value(&parsed).unwrap();
        assert!(rows[0].is_none());
        assert_eq!(rows[1].as_ref().unwrap().value, parsed[1]["value"]);
        assert!(from_str::<Vec<Option<Boxed>>>(r#"[null,[["private"]]]"#).is_err());
    }

    #[test]
    fn classify_mcp_stdio_separates_notifications_requests_and_syntax() {
        assert_eq!(
            classify_mcp_stdio(br#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
            McpStdioFrame::Valid
        );
        assert_eq!(
            classify_mcp_stdio(br#"{"jsonrpc":"2.0","id":2,"params":{"a":1,"a":2}}"#),
            McpStdioFrame::AmbiguousRequest
        );
        assert_eq!(
            classify_mcp_stdio(
                br#"{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"a":1,"a":2}}"#
            ),
            McpStdioFrame::AmbiguousNotification
        );
        assert_eq!(
            classify_mcp_stdio(
                br#"{"jsonrpc":"2.0","\u0069d":2,"method":"ping","params":{"a":1,"a":2}}"#
            ),
            McpStdioFrame::AmbiguousRequest
        );
        assert_eq!(
            classify_mcp_stdio(b"{not json"),
            McpStdioFrame::InvalidSyntax
        );
    }
}
