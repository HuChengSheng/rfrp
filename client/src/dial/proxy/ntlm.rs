//! The frp v0.72.0 proxy dialect wraps NTLMv2 messages in Negotiate headers.
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use hyper::header::{HeaderMap, HeaderValue, PROXY_AUTHENTICATE};
use ntlmclient::{Credentials, Flags, Message, NegotiateMessage, TargetInfoType};
use zeroize::{Zeroize, Zeroizing};

fn header(message: Message) -> Result<HeaderValue> {
    let bytes = Zeroizing::new(message.to_bytes().context("encoding NTLM proxy message")?);
    let encoded = Zeroizing::new(format!("Negotiate {}", STANDARD.encode(bytes.as_slice())));
    Ok(HeaderValue::from_str(&encoded)?)
}

pub(super) fn negotiate() -> Result<HeaderValue> {
    header(Message::Negotiate(NegotiateMessage {
        flags: Flags::NEGOTIATE_UNICODE
            | Flags::REQUEST_TARGET
            | Flags::NEGOTIATE_NTLM
            | Flags::NEGOTIATE_NTLM2_KEY
            | Flags::NEGOTIATE_TARGET_INFO
            | Flags::NEGOTIATE_128BIT
            | Flags::NEGOTIATE_56BIT,
        supplied_domain: String::new(),
        supplied_workstation: String::new(),
        os_version: Default::default(),
    }))
}

pub(super) fn authenticate(headers: &HeaderMap, user: &[u8], password: &[u8]) -> Result<HeaderValue> {
    let token = headers.get(PROXY_AUTHENTICATE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Negotiate "))
        .filter(|token| !token.is_empty() && token.len() <= 32 * 1024)
        .context("expected NTLM proxy challenge")?;
    let bytes = STANDARD.decode(token).context("invalid NTLM proxy challenge encoding")?;
    ensure!(bytes.starts_with(b"NTLMSSP\0\x02\0\0\0"), "invalid NTLM proxy challenge type");
    let Message::Challenge(challenge) = Message::try_from(bytes.as_slice())
        .map_err(|_| anyhow::anyhow!("invalid NTLM proxy challenge"))? else {
        bail!("invalid NTLM proxy challenge type");
    };
    ensure!(challenge.flags.contains(Flags::NEGOTIATE_UNICODE)
        && !challenge.flags.intersects(Flags::NEGOTIATE_LANMAN_KEY | Flags::NEGOTIATE_KEY_EXCHANGE),
        "unsupported NTLM proxy challenge flags");
    let mut target_info = Vec::new();
    let mut timestamp = None;
    for entry in &challenge.target_information {
        if entry.entry_type == TargetInfoType::Timestamp {
            let value = entry.data.as_slice().try_into().context("invalid NTLM proxy timestamp")?;
            timestamp = Some(i64::from_le_bytes(value));
        }
        target_info.extend(entry.to_bytes());
    }
    let account = std::str::from_utf8(user).context("invalid NTLM proxy account encoding")?;
    let (domain, username) = account.split_once('\\').unwrap_or(("", account));
    ensure!(!username.is_empty() || !password.is_empty(), "empty NTLM proxy credentials");
    let mut credentials = Credentials {
        username: username.to_owned(),
        domain: domain.to_owned(),
        password: std::str::from_utf8(password).context("invalid NTLM proxy password encoding")?.to_owned(),
    };
    let mut response = ntlmclient::respond_challenge_ntlm_v2(
        challenge.challenge, &target_info, timestamp.unwrap_or_else(ntlmclient::get_ntlm_time), &credentials,
    );
    credentials.password.zeroize();
    // No key exchange was negotiated. Never serialize the library's local session key.
    response.session_key.zeroize();
    header(response.to_message(&credentials, "", challenge.flags))
}
