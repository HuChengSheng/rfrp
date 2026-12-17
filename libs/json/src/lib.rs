//! Decode configuration and Store JSON without collapsing duplicate members.
//! No key or value is copied into the diagnostic, including after templating.
use serde::de::{self, Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Map, Value};
use std::fmt;

const DUPLICATE: &str = "duplicate JSON member";

#[derive(Debug)]
pub struct Error {
    pub line: usize,
    pub column: usize,
    pub duplicate: bool,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = if self.duplicate { DUPLICATE } else { "invalid JSON" };
        write!(f, "{message} at line {}, column {}", self.line, self.column)
    }
}

impl std::error::Error for Error {}

pub fn parse(input: &[u8]) -> Result<Value, Error> {
    serde_json::from_slice::<Unique>(input)
        .map(|item| item.0)
        .map_err(|error| Error {
            line: error.line(),
            column: error.column(),
            duplicate: error.is_data() && error.to_string().starts_with(DUPLICATE),
        })
}

struct Unique(Value);

impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_any(Json).map(Unique)
    }
}

struct Json;

impl<'de> Visitor<'de> for Json {
    type Value = Value;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a JSON value")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut input: M) -> Result<Value, M::Error> {
        let mut object = Map::new();
        while let Some(key) = input.next_key::<String>()? {
            // Keys have already been unescaped. Metadata names remain case sensitive.
            match object.entry(key) {
                serde_json::map::Entry::Occupied(_) => return Err(de::Error::custom(DUPLICATE)),
                serde_json::map::Entry::Vacant(slot) => {
                    slot.insert(input.next_value::<Unique>()?.0);
                }
            }
        }
        Ok(Value::Object(object))
    }

    fn visit_seq<S: SeqAccess<'de>>(self, mut input: S) -> Result<Value, S::Error> {
        let mut items = Vec::new();
        while let Some(item) = input.next_element::<Unique>()? {
            items.push(item.0);
        }
        Ok(Value::Array(items))
    }

    fn visit_unit<E>(self) -> Result<Value, E> { Ok(Value::Null) }
    fn visit_bool<E>(self, v: bool) -> Result<Value, E> { Ok(v.into()) }
    fn visit_i64<E>(self, v: i64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_u64<E>(self, v: u64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_f64<E>(self, v: f64) -> Result<Value, E> { Ok(v.into()) }
    fn visit_str<E>(self, v: &str) -> Result<Value, E> { Ok(v.into()) }
    fn visit_string<E>(self, v: String) -> Result<Value, E> { Ok(v.into()) }
}
