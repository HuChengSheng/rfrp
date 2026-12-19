//! Explicit scalar references only. No interpolation, template execution or
//! second parse of environment values as configuration.
use serde::{de::Error, Deserialize, Deserializer};
use std::str::FromStr;

pub(crate) fn read(name: &str) -> Result<String, &'static str> {
    if name.is_empty()
        || name.len() > 128
        || name.as_bytes()[0].is_ascii_digit()
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err("invalid environment variable name. Use letters, digits and underscores, starting with a letter or underscore");
    }
    let value = std::env::var(name)
        .map_err(|_| "environment variable is unset or not UTF-8. Set it in the service process")?;
    if value.is_empty() || value.len() > 4096 || value.chars().any(char::is_control) {
        return Err(
            "environment variable must be a nonempty single-line value of at most 4096 bytes",
        );
    }
    Ok(value)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Reference {
    env: String,
}

impl Reference {
    pub(super) fn parse<T: FromStr, E: Error>(&self) -> Result<T, E> {
        read(&self.env)
            .map_err(E::custom)?
            .parse()
            .map_err(|_| E::custom("environment variable has the wrong type for this field"))
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Input<T> {
    Env(Reference),
    Literal(T),
}

pub(crate) fn scalar<'de, T, D>(d: D) -> Result<T, D::Error>
where
    T: Deserialize<'de> + FromStr,
    D: Deserializer<'de>,
{
    match Input::deserialize(d)? {
        Input::Env(reference) => reference.parse(),
        Input::Literal(value) => Ok(value),
    }
}

pub(super) fn address<'de, T: FromStr, D: Deserializer<'de>>(d: D) -> Result<T, D::Error> {
    match Input::<String>::deserialize(d)? {
        Input::Env(reference) => reference.parse(),
        Input::Literal(value) => value
            .parse()
            .map_err(|_| D::Error::custom("invalid socket address")),
    }
}

pub(super) fn optional<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    match Option::<Input<String>>::deserialize(d)? {
        Some(Input::Env(reference)) => reference.parse().map(Some),
        Some(Input::Literal(value)) => Ok(Some(value)),
        None => Ok(None),
    }
}
