use anyhow::{bail, ensure, Result};
use lexical_parse_float::{FromLexicalWithOptions, NumberFormatBuilder, Options};
use serde::{Deserialize, Serialize, Serializer};
use std::{num::NonZeroU8, str::FromStr};

// strconv.ParseFloat accepts decimal and Go hexadecimal floating-point literals,
// with underscores between digits. The spelling is carried in NewProxy unchanged.
const FORMAT: NumberFormatBuilder = NumberFormatBuilder::new()
    .digit_separator(NonZeroU8::new(b'_'))
    .internal_digit_separator(true)
    .no_special(true);
const DECIMAL: u128 = FORMAT.build_strict();
const BINARY: u128 = FORMAT
    .base_prefix(NonZeroU8::new(b'b'))
    .mantissa_radix(2)
    .exponent_base(NonZeroU8::new(2))
    .exponent_radix(NonZeroU8::new(10))
    .required_exponent_notation(true)
    .integer_leading_digit_separator(true)
    .build_strict();
const BINARY_OPTIONS: Options = Options::builder().exponent(b'p').build_strict();

fn parse_hex(number: &str, unsigned: &str) -> Result<f64> {
    // lexical's power-of-two parser requires matching mantissa and exponent
    // bases. Expanding each hex digit to four bits is exact, including for
    // literals longer than f64's significand. Leave final rounding to lexical.
    const NIBBLES: [&str; 16] = [
        "0000", "0001", "0010", "0011", "0100", "0101", "0110", "0111",
        "1000", "1001", "1010", "1011", "1100", "1101", "1110", "1111",
    ];
    let (mantissa, exponent) = unsigned[2..].split_once(['p', 'P'])
        .ok_or_else(|| anyhow::anyhow!("missing hexadecimal bandwidthLimit exponent"))?;
    let mut binary = String::from(&number[..number.len() - unsigned.len()]);
    binary.push_str("0b");
    for ch in mantissa.chars() {
        if let Some(digit) = ch.to_digit(16) {
            binary.push_str(NIBBLES[digit as usize]);
        } else if matches!(ch, '.' | '_') {
            binary.push(ch);
        } else {
            bail!("invalid hexadecimal bandwidthLimit mantissa");
        }
    }
    binary.push('p');
    binary.push_str(exponent);
    f64::from_lexical_with_options::<BINARY>(binary.as_bytes(), &BINARY_OPTIONS)
        .map_err(|_| anyhow::anyhow!("invalid hexadecimal bandwidthLimit quantity"))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(try_from = "Option<String>")]
pub struct BandwidthLimit {
    text: String,
    bytes: u64,
}

impl BandwidthLimit {
    pub fn bytes_per_second(&self) -> u64 {
        self.bytes
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl FromStr for BandwidthLimit {
    type Err = anyhow::Error;

    fn from_str(input: &str) -> Result<Self> {
        let text = input.trim();
        if text.is_empty() {
            return Ok(Self::default());
        }
        let (number, multiplier) = if let Some(n) = text.strip_suffix("KB") {
            (n, 1024.0)
        } else if let Some(n) = text.strip_suffix("MB") {
            (n, 1024.0 * 1024.0)
        } else {
            bail!("bandwidthLimit requires a KB or MB suffix");
        };
        let unsigned = number.strip_prefix(['+', '-']).unwrap_or(number);
        let value = if unsigned.starts_with("0x") || unsigned.starts_with("0X") {
            parse_hex(number, unsigned)?
        } else {
            f64::from_lexical_with_options::<DECIMAL>(number.as_bytes(), &Options::new())
                .map_err(|_| anyhow::anyhow!("invalid bandwidthLimit quantity"))?
        };

        let bytes = value * multiplier;
        // Rust float-to-integer casts saturate. Reject out-of-range quantities
        // explicitly so that a malformed limit cannot silently change policy.
        let upper_bound = (1u64 << 63) as f64;
        ensure!((-upper_bound..upper_bound).contains(&bytes),
                "bandwidthLimit outside the signed 64-bit byte rate range");
        Ok(Self { text: text.into(), bytes: bytes.max(0.0) as u64 })
    }
}

impl TryFrom<Option<String>> for BandwidthLimit {
    type Error = anyhow::Error;
    fn try_from(value: Option<String>) -> Result<Self> {
        value.as_deref().unwrap_or_default().parse()
    }
}

impl Serialize for BandwidthLimit {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", try_from = "Option<String>")]
pub enum BandwidthLimitMode {
    #[default]
    Client,
    Server,
}

impl BandwidthLimitMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Client => "client",
            Self::Server => "server",
        }
    }
}

impl FromStr for BandwidthLimitMode {
    type Err = anyhow::Error;
    fn from_str(value: &str) -> Result<Self> {
        match value {
            "" | "client" => Ok(Self::Client),
            "server" => Ok(Self::Server),
            _ => bail!("bandwidthLimitMode must be client or server"),
        }
    }
}

impl TryFrom<Option<String>> for BandwidthLimitMode {
    type Error = anyhow::Error;
    fn try_from(value: Option<String>) -> Result<Self> {
        value.as_deref().unwrap_or_default().parse()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantities_follow_go_format_and_preserve_the_wire_string() {
        for (text, bytes) in [("", 0), ("0KB", 0), ("-5MB", 0), ("1.KB", 1024),
                              ("  .25MB ", 262144), ("1_0e-1KB", 1024), ("+0X_1.fp3KB", 15872),
                              ("0.0001KB", 0), ("0.0019KB", 1), ("0x.8p-1KB", 256),
                              ("0x1_0.8_0P+0_1KB", 33792), ("0x1p-2000KB", 0),
                              ("0x1.fffffffffffffp52KB", (1u64 << 63) - 1024),
                              ("0x1.00000000000000000000000000000001p0KB", 1024)] {
            let limit: BandwidthLimit = text.parse().unwrap();
            assert_eq!(limit.bytes_per_second(), bytes, "{text}");
            assert_eq!(limit.as_str(), text.trim());
        }
        for bad in ["0", "1kb", "1GB", "1 KB", "1__2KB", "_1KB", "1_.1KB", "0x1KB",
                    "0x__aP0KB", "NaNKB", "+InfMB", "9e99MB", "0x1p43MB", "0x.p0KB",
                    "0x1._0p0KB", "0x1p+_0KB", "0x1p1_KB", "0x1gP0KB", "0x1p0p0KB",
                    "0x1.fffffffffffff8p52KB"] {
            assert!(bad.parse::<BandwidthLimit>().is_err(), "{bad}");
        }
        assert_eq!("".parse::<BandwidthLimitMode>().unwrap(), BandwidthLimitMode::Client);
        assert!("Server".parse::<BandwidthLimitMode>().is_err());
    }
}
