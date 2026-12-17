//! frpc uses a Go duration for its per-request management deadline.
use anyhow::{ensure, Context, Result};
use std::time::Duration;

const EXPECTED: &str = "--api-timeout requires a duration such as 750ms, 2s or 1m30s";

fn digits(input: &mut &str) -> usize {
    let len = input
        .as_bytes()
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .count();
    *input = &input[len..];
    len
}

pub(super) fn parse(mut input: &str) -> Result<Duration> {
    let negative = input.starts_with('-');
    if negative || input.starts_with('+') {
        input = &input[1..];
    }
    ensure!(!input.is_empty(), EXPECTED);
    if input == "0" {
        return Ok(Duration::ZERO);
    }
    let mut total = 0_u64;
    let limit = i64::MAX as u64 + u64::from(negative);
    while !input.is_empty() {
        let number = input;
        let count = digits(&mut input);
        let whole = if count == 0 {
            0
        } else {
            number[..count].parse::<u64>().ok().context(EXPECTED)?
        };
        let mut fraction = 0_u64;
        let mut scale = 1.0_f64;
        if let Some(rest) = input.strip_prefix('.') {
            input = rest;
            let places = digits(&mut input);
            ensure!(count + places != 0, EXPECTED);
            // Match Go's fractional precision and sub-nanosecond truncation.
            for digit in rest[..places].bytes() {
                let Some(next) = fraction
                    .checked_mul(10)
                    .and_then(|n| n.checked_add(u64::from(digit - b'0')))
                    .filter(|n| *n <= 1 << 63)
                else {
                    break;
                };
                fraction = next;
                scale *= 10.0;
            }
        } else {
            ensure!(count != 0, EXPECTED);
        }
        let end = input
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(input.len());
        let unit = match &input[..end] {
            "ns" => 1,
            "us" | "µs" | "μs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => anyhow::bail!(EXPECTED),
        };
        input = &input[end..];
        let sub = (fraction as f64 * (unit as f64 / scale)) as u64;
        total = whole
            .checked_mul(unit)
            .and_then(|n| n.checked_add(sub))
            .and_then(|n| n.checked_add(total))
            .filter(|n| *n <= limit)
            .context(EXPECTED)?;
    }
    // Zero and negative durations produce an already-expired context in frpc.
    Ok(if negative {
        Duration::ZERO
    } else {
        Duration::from_nanos(total)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_timeout_components_precision_and_boundaries() {
        for (input, nanos) in [
            ("0", 0),
            ("-0", 0),
            ("+0", 0),
            ("-1.2s", 0),
            ("+2h3m4s.5ms7us8µs9μs1ns", 7_384_000_524_001),
            ("1.s", 1_000_000_000),
            ("0.9ns.9ns", 0),
            ("2562047h47m16.854775807s", i64::MAX as u64),
            ("-9223372036854775808ns", 0),
        ] {
            assert_eq!(
                parse(input).unwrap(),
                Duration::from_nanos(nanos),
                "{input}"
            );
        }
        for input in [
            "",
            "-",
            "1",
            "s",
            ".s",
            "1.2.3s",
            "1d",
            "2s+",
            "2s 3ms",
            "1e3s",
            "1S",
            "9223372036854775808ns",
            "-9223372036854775809ns",
            "2562047h47m16.854775808s",
            "18446744073709551616000000m",
            "1s2",
        ] {
            assert!(parse(input).is_err(), "{input}");
        }
    }
}
