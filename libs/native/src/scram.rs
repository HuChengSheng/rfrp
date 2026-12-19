//! Native SCRAM framing. TLS mode requires SCRAM-SHA-256-PLUS on each channel.
use anyhow::{anyhow, ensure, Result};
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
    Engine,
};
use mercurio_scram::{ClientFirst, ScramClient, StoredCredentials};
use std::sync::OnceLock;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::Semaphore;

const MAX_MESSAGE: usize = 1024;
const MIN_ITERATIONS: u32 = 4096;
const MAX_ITERATIONS: u32 = 262144;
pub(crate) const TOKEN: u8 = 1;
static CPU_SLOTS: Semaphore = Semaphore::const_new(4);
static DECOY_SECRET: OnceLock<[u8; 32]> = OnceLock::new();

// SCRAM applies SASLprep to passwords. Account tokens are opaque UTF-8
// bytes, so use a reversible ASCII representation for this method only.
pub(crate) fn token_password(secret: &str) -> zeroize::Zeroizing<String> {
    zeroize::Zeroizing::new(URL_SAFE_NO_PAD.encode(secret.as_bytes()))
}

#[derive(PartialEq, Eq)]
pub struct Verifier {
    pub iterations: u32,
    pub salt: Vec<u8>,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
}

impl Verifier {
    pub(crate) fn token(secret: &str) -> Result<Self> {
        ensure!(
            !secret.is_empty(),
            "resolve the token source before starting the gateway"
        );
        let creds = StoredCredentials::generate(&token_password(secret), MIN_ITERATIONS)?;
        Ok(Self {
            salt: creds.salt,
            iterations: creds.iterations,
            stored_key: creds.stored_key,
            server_key: creds.server_key,
        })
    }

    pub fn validate(&self) -> Result<()> {
        validate_cost(self.iterations, &self.salt)
    }

    fn credentials(&self) -> StoredCredentials {
        StoredCredentials {
            iterations: self.iterations,
            salt: self.salt.clone(),
            stored_key: self.stored_key,
            server_key: self.server_key,
        }
    }
}

pub fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn validate_cost(iterations: u32, salt: &[u8]) -> Result<()> {
    ensure!(
        (MIN_ITERATIONS..=MAX_ITERATIONS).contains(&iterations),
        "unsupported SCRAM iteration count"
    );
    ensure!(
        (12..=64).contains(&salt.len()),
        "unsupported SCRAM salt length"
    );
    Ok(())
}

fn validate_challenge(message: &[u8]) -> Result<()> {
    let text = std::str::from_utf8(message)?;
    let mut fields = text.split(',');
    let nonce = fields
        .next()
        .and_then(|f| f.strip_prefix("r="))
        .ok_or_else(|| anyhow!("SCRAM nonce missing"))?;
    ensure!(
        (16..=256).contains(&nonce.len()),
        "invalid SCRAM nonce length"
    );
    let salt = fields
        .next()
        .and_then(|f| f.strip_prefix("s="))
        .ok_or_else(|| anyhow!("SCRAM salt missing"))?;
    let iterations = fields
        .next()
        .and_then(|f| f.strip_prefix("i="))
        .ok_or_else(|| anyhow!("SCRAM iteration count missing"))?;
    ensure!(fields.next().is_none(), "unexpected SCRAM extensions");
    validate_cost(iterations.parse()?, &STANDARD.decode(salt)?)
}

async fn receive(io: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let len = io.read_u32().await? as usize;
    ensure!(
        (1..=MAX_MESSAGE).contains(&len),
        "invalid SCRAM message length"
    );
    let mut bytes = vec![0; len];
    io.read_exact(&mut bytes).await?;
    Ok(bytes)
}

async fn send(io: &mut (impl AsyncWrite + Unpin), message: &str, prefix: &[u8]) -> Result<()> {
    ensure!(message.len() <= MAX_MESSAGE, "SCRAM message too large");
    let mut frame = Vec::with_capacity(prefix.len() + 4 + message.len());
    frame.extend_from_slice(prefix);
    frame.extend_from_slice(&(message.len() as u32).to_be_bytes());
    frame.extend_from_slice(message.as_bytes());
    io.write_all(&frame).await?;
    io.flush().await?;
    Ok(())
}

pub async fn client<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    name: &str,
    password: &str,
) -> Result<()> {
    client_proof(io, name, password, None).await
}

pub(crate) async fn client_proof<S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    name: &str,
    password: &str,
    binding: Option<[u8; 32]>,
) -> Result<()> {
    ensure!(valid_login(name, binding.is_some()), "invalid SCRAM login");
    let mut auth = ScramClient::new(name, password);
    if let Some(data) = binding {
        auth.set_binding(mercurio_scram::ClientBinding::TlsExporter(data));
    }
    send(
        io,
        &auth.start()?,
        if binding.is_some() { &[TOKEN] } else { &[] },
    )
    .await?;
    let challenge = receive(io).await?;
    validate_challenge(&challenge)?;
    let permit = CPU_SLOTS.acquire().await?;
    let (mut auth, response) = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let message = auth
            .respond(&challenge)
            .map_err(|_| anyhow!("invalid SCRAM challenge"))?;
        Ok::<_, anyhow::Error>((auth, message))
    })
    .await??;
    send(io, &response, &[]).await?;
    auth.finish(&receive(io).await?)
        .map_err(|_| anyhow!("SCRAM authentication failed"))
}

// TLS logins carry a type discriminator inside the authenticated SCRAM
// username. Plaintext SCRAM still accepts the original device names only.
fn valid_login(name: &str, tls: bool) -> bool {
    if tls {
        name == "A" || name.strip_prefix('U').is_some_and(valid_name)
    } else {
        valid_name(name)
    }
}

pub async fn server<'a, S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    lookup: impl Fn(&str) -> Option<&'a Verifier>,
) -> Result<String> {
    server_proof(io, lookup, None).await
}

pub(crate) async fn server_proof<'a, S: AsyncRead + AsyncWrite + Unpin>(
    io: &mut S,
    lookup: impl Fn(&str) -> Option<&'a Verifier>,
    binding: Option<[u8; 32]>,
) -> Result<String> {
    let first =
        ClientFirst::parse(&receive(io).await?).map_err(|_| anyhow!("invalid SCRAM message"))?;
    if binding.is_some() {
        ensure!(
            first.binding() == mercurio_scram::RequestedBinding::TlsExporter,
            "TLS channel binding required"
        );
    }
    let name = first.username().to_owned();
    ensure!(valid_login(&name, binding.is_some()), "invalid SCRAM login");
    let verifier = lookup(&name);
    let credentials = match verifier {
        Some(stored) => {
            stored.validate()?;
            stored.credentials()
        }
        None => StoredCredentials::decoy(
            DECOY_SECRET.get_or_init(rand::random),
            &name,
            if binding.is_some() {
                MIN_ITERATIONS
            } else {
                65536
            },
        ),
    };
    let (challenge, pending) = first.respond(&credentials, binding.as_ref())?;
    send(io, &challenge, &[]).await?;
    match pending.verify(&receive(io).await?) {
        Ok(signature) if verifier.is_some() => {
            send(io, &signature, &[]).await?;
            Ok(name)
        }
        _ => {
            send(io, "e=invalid-proof", &[]).await?;
            Err(anyhow!("SCRAM authentication failed"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verifier(password: &str) -> Verifier {
        let salt = STANDARD.decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let stored = StoredCredentials::derive(password, &salt, 4096);
        Verifier {
            iterations: stored.iterations,
            salt: stored.salt,
            stored_key: stored.stored_key,
            server_key: stored.server_key,
        }
    }

    #[test]
    fn rfc7677_section_three() {
        // RFC 7677 §3 fixes both the password and nonces for the published proofs.
        let mut auth = ScramClient::new("user", "pencil");
        let first = auth.start_with_nonce("rOprNGfwEbeRWgbNEkqO").unwrap();
        let first = ClientFirst::parse(first.as_bytes()).unwrap();
        let (challenge, proof) = first
            .respond_with_nonce(
                &verifier("pencil").credentials(),
                "%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0",
                None,
            )
            .unwrap();
        assert_eq!(challenge, "r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096");
        validate_challenge(challenge.as_bytes()).unwrap();
        let final_msg = auth.respond(challenge.as_bytes()).unwrap();
        assert!(final_msg.ends_with(",p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="));
        let signature = proof.verify(final_msg.as_bytes()).unwrap();
        assert_eq!(signature, "v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
        auth.finish(signature.as_bytes()).unwrap();
    }

    #[tokio::test]
    async fn verifies_both_peers_and_rejects_unknown_or_wrong_credentials() {
        let password = crate::token::generate().unwrap();
        let wrong = crate::token::generate().unwrap();
        let stored = verifier(&password);
        for (user, pass, valid) in [
            ("user", password.as_str(), true),
            ("user", wrong.as_str(), false),
            ("other", password.as_str(), false),
        ] {
            let (mut a, mut b) = tokio::io::duplex(2048);
            let (client_result, server_result) = tokio::join!(
                client(&mut a, user, pass),
                server(&mut b, |name| (name == "user").then_some(&stored))
            );
            assert_eq!(client_result.is_ok(), valid);
            assert_eq!(server_result.is_ok(), valid);
        }
    }

    #[tokio::test]
    async fn token_binding_requires_both_proofs_on_the_same_channel() {
        let password = crate::token::generate().unwrap();
        let stored = verifier(&password);
        for (binding, ok) in [
            (Some([42; 32]), true),
            (Some([1; 32]), false),
            (None, false),
        ] {
            let (mut a, mut b) = tokio::io::duplex(4096);
            let (client, server) = tokio::join!(
                async {
                    let result = client_proof(&mut a, "Unas", &password, binding).await;
                    drop(a);
                    result
                },
                async {
                    let result = if b.read_u8().await.unwrap() == TOKEN {
                        server_proof(&mut b, |_| Some(&stored), Some([42; 32])).await
                    } else {
                        Err(anyhow!("wrong authentication method"))
                    };
                    drop(b);
                    result
                },
            );
            assert_eq!(client.is_ok(), ok);
            assert_eq!(server.is_ok(), ok);
        }
    }

    #[test]
    fn cost_limits_precede_password_derivation() {
        for i in [1, 4095, 262145, u32::MAX] {
            let challenge = format!("r=1234567890123456,s=W22ZaJ0SNY7soEsUEjb6gQ==,i={i}");
            assert!(validate_challenge(challenge.as_bytes()).is_err());
        }
    }
}
