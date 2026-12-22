//! frp wraps raw NTLMv2 tokens in Negotiate headers, without an SPNEGO layer.
use anyhow::{ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::header::{HeaderMap, HeaderValue, PROXY_AUTHENTICATE};
use negotiate_auth::{Entropy, Handshake, Identity, Scheme};
use rand::{rngs::OsRng, RngCore};
use std::time::{SystemTime, UNIX_EPOCH};
use zeroize::Zeroizing;

fn header(raw: String) -> Result<HeaderValue> {
    let raw = Zeroizing::new(raw);
    let token = raw
        .strip_prefix("NTLM ")
        .context("invalid NTLM proxy message")?;
    let value = Zeroizing::new(format!("Negotiate {token}"));
    let mut header = HeaderValue::from_str(&value)?;
    header.set_sensitive(true);
    Ok(header)
}

pub(super) fn start(user: &[u8], password: &[u8]) -> Result<(HeaderValue, Handshake)> {
    let account = std::str::from_utf8(user).context("invalid NTLM proxy account encoding")?;
    let (domain, username) = account.split_once('\\').unwrap_or(("", account));
    let password = std::str::from_utf8(password).context("invalid NTLM proxy password encoding")?;
    ensure!(
        !username.is_empty() || !password.is_empty(),
        "empty NTLM proxy credentials"
    );
    let mut nonce = [0; 8];
    OsRng
        .try_fill_bytes(&mut nonce)
        .context("NTLM proxy entropy unavailable")?;
    let clock = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let mut exchange = Handshake::new(
        Scheme::Ntlm,
        Identity::with_domain(domain, username, password),
        Entropy::from_unix_time(nonce, clock),
    );
    let initial = exchange
        .initial()
        .map_err(|_| anyhow::anyhow!("NTLM proxy negotiation failed"))?;
    Ok((header(initial)?, exchange))
}

pub(super) fn authenticate(headers: &HeaderMap, mut exchange: Handshake) -> Result<HeaderValue> {
    let token = headers
        .get(PROXY_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Negotiate "))
        .filter(|token| !token.is_empty() && token.len() <= 32 * 1024)
        .context("expected NTLM proxy challenge")?;
    let bytes = STANDARD
        .decode(token)
        .context("invalid NTLM proxy challenge encoding")?;
    validate_challenge(&bytes)?;
    let response = exchange
        .advance(&format!("NTLM {token}"))
        .map_err(|_| anyhow::anyhow!("invalid NTLM proxy challenge"))?;
    header(response)
}

// Keep the proxy's strict flags and timestamp policy. The general HTTP
// authentication library otherwise treats malformed timestamps as absent.
fn validate_challenge(bytes: &[u8]) -> Result<()> {
    const UNICODE: u32 = 1;
    const LM_KEY: u32 = 0x80;
    const KEY_EXCHANGE: u32 = 0x4000_0000;
    const TARGET_INFO: u32 = 0x0080_0000;
    ensure!(
        bytes.starts_with(b"NTLMSSP\0\x02\0\0\0") && bytes.len() >= 32,
        "invalid NTLM proxy challenge type"
    );
    let flags = u32::from_le_bytes(bytes[20..24].try_into()?);
    ensure!(
        flags & UNICODE != 0 && flags & (LM_KEY | KEY_EXCHANGE) == 0,
        "unsupported NTLM proxy challenge flags"
    );
    if flags & TARGET_INFO == 0 {
        return Ok(());
    }
    let desc = bytes
        .get(40..48)
        .context("missing NTLM target information")?;
    let length = usize::from(u16::from_le_bytes(desc[..2].try_into()?));
    let offset = usize::try_from(u32::from_le_bytes(desc[4..].try_into()?))?;
    let mut pairs = bytes
        .get(offset..)
        .and_then(|b| b.get(..length))
        .context("invalid NTLM target information")?;
    loop {
        let head = pairs.get(..4).context("missing NTLM target terminator")?;
        let tag = u16::from_le_bytes(head[..2].try_into()?);
        let size = usize::from(u16::from_le_bytes(head[2..].try_into()?));
        if tag == 0 {
            ensure!(size == 0, "invalid NTLM target terminator");
            return Ok(());
        }
        ensure!(tag != 7 || size == 8, "invalid NTLM proxy timestamp");
        pairs = pairs
            .get(4 + size..)
            .context("truncated NTLM target information")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_challenge_policy_is_preserved() {
        let mut challenge = [0u8; 56];
        challenge[..12].copy_from_slice(b"NTLMSSP\0\x02\0\0\0");
        for flags in [0u32, 0x81, 0x4000_0001] {
            challenge[20..24].copy_from_slice(&flags.to_le_bytes());
            assert!(validate_challenge(&challenge).is_err());
        }
        challenge[20..24].copy_from_slice(&0x0080_0001u32.to_le_bytes());
        challenge[40] = 8;
        challenge[44] = 48;
        challenge[48] = 7;
        challenge[50] = 4;
        assert!(validate_challenge(&challenge)
            .unwrap_err()
            .to_string()
            .contains("timestamp"));
        challenge[48] = 0;
        challenge[50] = 0;
        assert!(validate_challenge(&challenge).is_ok());
        challenge[44..48].fill(255);
        assert!(validate_challenge(&challenge).is_err());
    }
}
