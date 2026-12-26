//! Decode current qualification evidence without accepting positional structs.
use crate::config_io::{self, ParseError};
use serde::de::DeserializeOwned;
use serde_json::Value;

pub fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, ParseError> {
    config_io::decode_json(value)
}

pub fn parse<T: DeserializeOwned>(input: &[u8]) -> Result<T, ParseError> {
    config_io::parse_json(input)
}
