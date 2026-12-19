//! Local, independent policies: one bucket per client service, one per
//! configured gateway port. No remote peer may raise a local cap.
use crate::config::{Field, Hint};
use anyhow::{ensure, Context, Result};
use rfrp_proxy::bandwidth::Limiter;
use serde::Deserialize;
use std::collections::HashMap;

#[derive(Debug)]
pub(crate) struct RestartRequired;

impl std::fmt::Display for RestartRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("restart rfrpc to change bandwidth_limit on an existing service. The active limit is unchanged")
    }
}

impl std::error::Error for RestartRequired {}

#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum Rate {
    Bytes(u64),
    Text(String),
}

impl Rate {
    pub fn build(&self) -> Result<Limiter> {
        let bytes = match self {
            Self::Bytes(bytes) => Some(*bytes),
            Self::Text(s) => {
                let s = s.trim();
                let (digits, suffix) = s.split_at(s.bytes().take_while(u8::is_ascii_digit).count());
                let unit = match suffix.trim() {
                    "B/s" => 1,
                    "KiB/s" => 1024,
                    "MiB/s" => 1024 * 1024,
                    "GiB/s" => 1024 * 1024 * 1024,
                    _ => 0,
                };
                digits.parse::<u64>().ok().and_then(|n| n.checked_mul(unit))
            }
        };
        bytes.and_then(Limiter::new).context(Hint(
            "use a positive integer in bytes per second or an integer with B/s, KiB/s, MiB/s or GiB/s, e.g. '2 MiB/s'. Omit the field for unlimited bandwidth"))
    }
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct PortLimit {
    #[serde(deserialize_with = "crate::config::env::scalar")]
    pub port: u16,
    pub bandwidth_limit: Rate,
}

pub(crate) fn port_buckets(
    limits: &[PortLimit],
    reserved: &[u16],
) -> Result<HashMap<u16, Limiter>> {
    ensure!(limits.len() <= 4096, "at most 4096 port_limits per gateway");
    let mut buckets = HashMap::with_capacity(limits.len());
    for (i, rule) in limits.iter().enumerate() {
        let field = |key: &str| Field(format!("port_limits[{i}].{key}"));
        if rule.port == 0 || reserved.contains(&rule.port) || buckets.contains_key(&rule.port) {
            return Err(anyhow::Error::new(Hint("select a unique nonzero application port separate from control, dashboard and metrics ports")).context(field("port")));
        }
        let bucket = rule
            .bandwidth_limit
            .build()
            .with_context(|| field("bandwidth_limit"))?;
        buckets.insert(rule.port, bucket);
    }
    Ok(buckets)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_precise_byte_rates_and_rejects_ambiguous_or_overflowing_values() {
        for (value, bytes) in [
            ("2 MiB/s", 2097152),
            ("512KiB/s", 524288),
            ("17 B/s", 17),
            ("3 GiB/s", 3221225472),
        ] {
            assert_eq!(
                Rate::Text(value.to_owned())
                    .build()
                    .unwrap()
                    .bytes_per_second(),
                bytes
            );
        }
        for value in [
            "0 B/s",
            "-2 KiB/s",
            "4 MB",
            "2.5 MiB/s",
            "200",
            "2 mbps",
            "1 GiB/s extra",
            "18446744073709551615 GiB/s",
            "限速",
        ] {
            assert!(Rate::Text(value.to_owned()).build().is_err());
        }
        assert!(Rate::Bytes(0).build().is_err());
    }
}
