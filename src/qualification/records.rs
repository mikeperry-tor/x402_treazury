//! Decode current qualification evidence without accepting positional structs.
use crate::config_io::ParseError;
use serde::de::{
    DeserializeOwned, Deserializer, Error as _, IntoDeserializer, Visitor,
    value::{MapAccessDeserializer, MapDeserializer, SeqDeserializer},
};
use serde_json::{Error, Value};

pub fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, ParseError> {
    T::deserialize(Records(value)).map_err(|e| ParseError::Json(e.line()))
}

pub fn parse<T: DeserializeOwned>(input: &[u8]) -> Result<T, ParseError> {
    let value: Value = crate::config_io::parse_json(input)?;
    decode(&value)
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
    ) -> Result<V::Value, Error> {
        self.deserialize_map(visitor)
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, _: usize, visitor: V) -> Result<V::Value, Error> {
        if !self.0.is_array() {
            return Err(Error::custom("expected an array"));
        }
        self.deserialize_any(visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        if !self.0.is_object() {
            return Err(Error::custom("expected a named record"));
        }
        self.deserialize_any(visitor)
    }

    // Pass the same decoder to each child. Only the destination type knows
    // whether a JSON array represents an actual list or a misplaced record.
    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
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

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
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
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        name: &'static str,
        variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[test]
    fn enum_payloads_require_named_records() {
        #[derive(Deserialize)]
        struct Row {
            _id: u32,
        }
        #[derive(Deserialize)]
        enum Event {
            Done,
            Named { _row: Row },
            Pair(u32, Row),
            Single(Row),
        }
        assert!(matches!(decode(&json!("Done")), Ok(Event::Done)));
        assert!(matches!(
            decode(&json!({"Pair":[1, {"_id":2}]})),
            Ok(Event::Pair(1, Row { _id: 2 }))
        ));
        assert!(matches!(
            decode(&json!({"Single":{"_id":3}})),
            Ok(Event::Single(Row { _id: 3 }))
        ));
        assert!(decode::<Event>(&json!({"Named":{"_row":{"_id":4}}})).is_ok());
        for invalid in [
            json!({"Named":[{"_id":4}]}),
            json!({"Named":{"_row":[4]}}),
            json!({"Pair":[1,[2]]}),
            json!({"Single":[3]}),
            json!({"Done":null,"Single":{"_id":3}}),
        ] {
            assert!(decode::<Event>(&invalid).is_err());
        }
    }

    #[test]
    fn lists_and_opaque_values_keep_their_shape() {
        #[derive(Deserialize)]
        struct Row {
            value: Value,
        }
        let input = json!([null, {"value":[[true],{"id":u64::MAX}]}]);
        let rows: Vec<Option<Row>> = decode(&input).unwrap();
        assert!(rows[0].is_none());
        assert_eq!(rows[1].as_ref().unwrap().value, input[1]["value"]);
        assert!(decode::<Vec<Option<Row>>>(&json!([null, [["private"]]])).is_err());
    }
}
