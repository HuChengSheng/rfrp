//! Bind a compact JWT to an issuer-advertised signing algorithm and key.
//! jsonwebtoken 10 does not expose ES512. Only that algorithm goes through
//! AWS-LC's fixed-width P-521 verifier directly.
use super::{Principal, Verifier};
use anyhow::{ensure, Context, Result};
use aws_lc_rs::signature::{ParsedPublicKey, ECDSA_P521_SHA512_FIXED};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use jsonwebtoken::{Algorithm, DecodingKey};
use serde::Deserialize;
use std::str::FromStr;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SigningAlgorithm {
    Standard(Algorithm),
    Es512,
}

impl SigningAlgorithm {
    pub(super) fn parse(name: &str) -> Option<Self> {
        if name == "ES512" {
            return Some(Self::Es512);
        }
        let algorithm = Algorithm::from_str(name).ok()?;
        match algorithm {
            Algorithm::RS256
            | Algorithm::RS384
            | Algorithm::RS512
            | Algorithm::PS256
            | Algorithm::PS384
            | Algorithm::PS512
            | Algorithm::ES256
            | Algorithm::ES384
            | Algorithm::EdDSA => Some(Self::Standard(algorithm)),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
pub(super) struct KeySet {
    keys: Vec<Key>,
}

// Deserialize only public parameters. Keep the exact algorithm string, since
// converting it to jsonwebtoken's KeyAlgorithm would discard ES512.
#[derive(Deserialize)]
struct Key {
    kty: String,
    kid: Option<String>,
    alg: Option<String>,
    #[serde(rename = "use")]
    usage: Option<String>,
    key_ops: Option<Vec<String>>,
    crv: Option<String>,
    x: Option<String>,
    y: Option<String>,
    n: Option<String>,
    e: Option<String>,
}

pub(super) enum PublicKey {
    Standard(DecodingKey),
    P521(ParsedPublicKey),
}

pub(super) struct SigningKey {
    id: Option<String>,
    algorithm: Option<SigningAlgorithm>,
    pub(super) public: PublicKey,
}

impl KeySet {
    pub(super) fn signing_keys(self) -> Result<Vec<SigningKey>> {
        ensure!(self.keys.len() <= 256, "OIDC key set too large");
        let keys: Vec<_> = self.keys.into_iter().filter_map(Key::signing_key).collect();
        ensure!(!keys.is_empty(), "no usable OIDC signing keys");
        Ok(keys)
    }
}

impl Key {
    fn signing_key(self) -> Option<SigningKey> {
        if self.usage.as_deref().is_some_and(|usage| usage != "sig")
            || self
                .key_ops
                .as_ref()
                .is_some_and(|ops| !ops.iter().any(|op| op == "verify"))
        {
            return None;
        }
        let declared = match self.alg.as_deref() {
            Some(name) => Some(SigningAlgorithm::parse(name)?),
            None => None,
        };
        // A missing alg can be inferred for EC/OKP only from the actual curve.
        let (algorithm, public) = match (self.kty.as_str(), self.crv.as_deref()) {
            ("EC", Some("P-521")) => {
                // RFC 7518 uses two 66-byte, big-endian coordinates, including
                // leading zeroes. AWS-LC validates the uncompressed curve point.
                let mut point = [0u8; 133];
                point[0] = 4;
                if BASE64.decode_slice(self.x?, &mut point[1..67]).ok()? != 66
                    || BASE64.decode_slice(self.y?, &mut point[67..]).ok()? != 66
                {
                    return None;
                }
                let public = ParsedPublicKey::new(&ECDSA_P521_SHA512_FIXED, point).ok()?;
                (Some(SigningAlgorithm::Es512), PublicKey::P521(public))
            }
            ("EC", Some(curve @ ("P-256" | "P-384"))) => {
                let (alg, width): (_, usize) = if curve == "P-256" {
                    (Algorithm::ES256, 32)
                } else {
                    (Algorithm::ES384, 48)
                };
                let (x, y) = (self.x?, self.y?);
                let encoded_width = (width * 8).div_ceil(6);
                if x.len() != encoded_width || y.len() != encoded_width {
                    return None;
                }
                let public = DecodingKey::from_ec_components(&x, &y).ok()?;
                (
                    Some(SigningAlgorithm::Standard(alg)),
                    PublicKey::Standard(public),
                )
            }
            ("OKP", Some("Ed25519")) => {
                let public = DecodingKey::from_ed_components(&self.x?).ok()?;
                (
                    Some(SigningAlgorithm::Standard(Algorithm::EdDSA)),
                    PublicKey::Standard(public),
                )
            }
            ("RSA", _) => {
                if let Some(alg) = declared {
                    let SigningAlgorithm::Standard(alg) = alg else {
                        return None;
                    };
                    if alg.family() != Algorithm::RS256.family() {
                        return None;
                    }
                }
                // Match the patched upstream JWK limit before passing public
                // parameters to the signature provider. Base64urlUInt has no
                // padding or redundant leading zero octets.
                let (n, e) = (self.n?, self.e?);
                let mut modulus = [0u8; 512];
                if n.len() > 683
                    || BASE64.decode_slice(&n, &mut modulus).ok()? == 0
                    || modulus[0] == 0
                {
                    return None;
                }
                let public = DecodingKey::from_rsa_components(&n, &e).ok()?;
                (declared, PublicKey::Standard(public))
            }
            _ => return None,
        };
        if declared.is_some() && declared != algorithm {
            return None;
        }
        Some(SigningKey {
            id: self.kid,
            algorithm,
            public,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn bounded_rsa_jwk_keeps_other_keys_during_rotation() {
        let key = |name: &str, bytes: usize| {
            json!({
                "kty":"RSA", "kid":name, "e":"AQAB", "n":BASE64.encode(vec![0xff;bytes])
            })
        };
        let keys = |list| {
            serde_json::from_value::<KeySet>(json!({"keys":list}))
                .unwrap()
                .signing_keys()
        };
        let usable = keys(vec![key("old", 256), key("oversize", 513), key("new", 512)]).unwrap();
        assert_eq!(
            usable
                .iter()
                .map(|k| k.id.as_deref().unwrap())
                .collect::<Vec<_>>(),
            ["old", "new"]
        );
        assert!(keys(vec![key("large", 513)]).is_err());
        assert!(keys(vec![key("empty", 0)]).is_err());
    }
}

impl SigningKey {
    pub(super) fn matches(&self, token: &Token<'_>) -> bool {
        self.algorithm.is_none_or(|a| a == token.algorithm)
            && (token.kid.is_none() || token.kid == self.id)
    }
}

pub(super) struct Token<'a> {
    pub(super) raw: &'a str,
    pub(super) algorithm: SigningAlgorithm,
    kid: Option<String>,
}

impl<'a> Token<'a> {
    pub(super) fn parse(raw: &'a str) -> Result<Self> {
        #[derive(Deserialize)]
        struct Header {
            alg: String,
            kid: Option<String>,
            crit: Option<Vec<String>>,
            b64: Option<bool>,
        }
        let (head, _) = raw.split_once('.').context("invalid OIDC token header")?;
        let header: Header = BASE64
            .decode(head)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .context("invalid OIDC token header")?;
        ensure!(
            header.crit.is_none() && header.b64 != Some(false),
            "unsupported OIDC token header"
        );
        let algorithm =
            SigningAlgorithm::parse(&header.alg).context("unsupported OIDC signing algorithm")?;
        Ok(Self {
            raw,
            algorithm,
            kid: header.kid,
        })
    }

    pub(super) fn verify_es512(
        &self,
        keys: &[SigningKey],
        verifier: &Verifier,
    ) -> Result<Option<Principal>> {
        ensure!(
            self.algorithm == SigningAlgorithm::Es512,
            "invalid OIDC signing algorithm"
        );
        let (message, signature) = self
            .raw
            .rsplit_once('.')
            .context("invalid OIDC signature")?;
        let (_, payload) = message
            .split_once('.')
            .context("invalid OIDC token claims")?;
        ensure!(
            !payload.contains('.') && !payload.is_empty(),
            "invalid OIDC token claims"
        );
        let mut raw = [0; 132];
        ensure!(
            BASE64.decode_slice(signature, &mut raw).ok() == Some(raw.len()),
            "invalid ES512 signature size"
        );
        for key in keys.iter().filter(|k| k.matches(self)) {
            let PublicKey::P521(public) = &key.public else {
                continue;
            };
            if public.verify_sig(message.as_bytes(), &raw).is_ok() {
                let claims: Claims = BASE64
                    .decode(payload)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                    .context("invalid OIDC token claims")?;
                return claims
                    .validate(verifier, jsonwebtoken::get_current_timestamp())
                    .map(Some);
            }
        }
        Ok(None)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Audience {
    One(String),
    Many(Vec<String>),
}

#[derive(Deserialize)]
struct Claims {
    iss: String,
    sub: String,
    aud: Option<Audience>,
    exp: Option<serde_json::Number>,
    nbf: Option<serde_json::Number>,
}

pub(super) fn access_expiry(raw: &str, verifier: &Verifier) -> Result<u64> {
    #[derive(Deserialize)]
    struct Header {
        typ: String,
    }
    let mut parts = raw.split('.');
    let header: Header = parts
        .next()
        .and_then(|s| BASE64.decode(s).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .context("missing access token type")?;
    ensure!(
        header.typ.eq_ignore_ascii_case("at+jwt")
            || header.typ.eq_ignore_ascii_case("application/at+jwt"),
        "expected a JWT access token"
    );
    let claims: Claims = parts
        .next()
        .and_then(|s| BASE64.decode(s).ok())
        .and_then(|b| serde_json::from_slice(&b).ok())
        .context("invalid access token claims")?;
    let expires = claims
        .exp
        .as_ref()
        .and_then(|v| v.as_u64())
        .context("invalid access token deadline")?;
    claims.validate(verifier, jsonwebtoken::get_current_timestamp())?;
    Ok(expires)
}

impl Claims {
    fn validate(self, verifier: &Verifier, now: u64) -> Result<Principal> {
        let issuer_ok =
            !self.iss.trim().is_empty() && (verifier.skip_issuer || self.iss == verifier.issuer);
        let audience_ok = verifier.audience.is_empty()
            || match self.aud {
                Some(Audience::One(aud)) => aud == verifier.audience,
                Some(Audience::Many(values)) => values.contains(&verifier.audience),
                None => false,
            };
        let valid_time = verifier.skip_expiry
            || (self
                .exp
                .and_then(|v| v.as_f64())
                .is_some_and(|end| end > now as f64)
                && self.nbf.is_none_or(|v| {
                    v.as_f64()
                        .is_some_and(|start| start >= 0.0 && start <= now as f64)
                }));
        ensure!(
            issuer_ok && !self.sub.trim().is_empty() && audience_ok && valid_time,
            "invalid OIDC token claims"
        );
        Ok(Principal {
            issuer: self.iss,
            subject: self.sub,
        })
    }
}
