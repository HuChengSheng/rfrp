//! Diagnostic data for the exact leaf handed to rustls. Only rustls decides
//! whether credentials can be used and whether to trust a peer.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio_rustls::rustls::pki_types::CertificateDer;
use yasna::{tags, ASN1Error, ASN1ErrorKind, ASN1Result, BERReader, Tag};

#[derive(Clone, Copy)]
pub struct Certificate {
    source: &'static str,
    sha256: [u8; 32],
    chain_length: usize,
    validity: Option<(i64, i64)>,
}

impl Certificate {
    pub fn from_chain(chain: &[CertificateDer<'_>], generated: bool) -> anyhow::Result<Self> {
        let mut cert = Self::from_peer(chain).ok_or_else(|| anyhow::anyhow!("missing TLS leaf certificate"))?;
        cert.source = if generated { "generated" } else { "file" };
        Ok(cert)
    }

    /// Only retain metadata. The caller must supply the authenticated TLS peer chain.
    pub fn from_peer(chain: &[CertificateDer<'_>]) -> Option<Self> {
        let leaf = chain.first()?;
        Some(Self {
            source: "peer",
            sha256: Sha256::digest(leaf.as_ref()).into(),
            chain_length: chain.len(),
            validity: validity(leaf.as_ref()).ok().filter(|(start, end)| start <= end),
        })
    }

    pub fn fingerprint(&self) -> [u8; 32] {
        self.sha256
    }

    pub fn validity_period(&self) -> Option<(i64, i64)> {
        self.validity
    }

    pub fn snapshot(&self, now: i64) -> Value {
        let state = match self.validity {
            Some((start, _)) if now < start => "not_yet_valid",
            Some((_, end)) if now > end => "expired",
            Some(_) => "valid",
            None => "unknown",
        };
        json!({
            "source": self.source, "sha256": hex::encode(self.sha256), "chainLength": self.chain_length,
            "validity": state, "notBeforeUnix": self.validity.map(|v| v.0),
            "notAfterUnix": self.validity.map(|v| v.1),
            "remainingSeconds": self.validity.map(|v| v.1.saturating_sub(now)),
        })
    }
}

fn date(reader: BERReader<'_, '_>) -> ASN1Result<i64> {
    match reader.lookahead_tag()? {
        tags::TAG_UTCTIME => Ok(reader.read_utctime()?.datetime().unix_timestamp()),
        tags::TAG_GENERALIZEDTIME => Ok(reader.read_generalized_time()?.datetime().unix_timestamp()),
        _ => Err(ASN1Error::new(ASN1ErrorKind::Invalid)),
    }
}

fn skip(reader: BERReader<'_, '_>, tag: Tag) -> ASN1Result<()> {
    if reader.lookahead_tag()? != tag {
        return Err(ASN1Error::new(ASN1ErrorKind::Invalid));
    }
    reader.read_der().map(drop)
}

/// A resumed TLS connection reuses the chain authenticated on the full handshake.
pub(super) fn current(chain: &[CertificateDer<'_>], now: i64) -> bool {
    !chain.is_empty() && chain.iter().all(|cert| {
        validity(cert.as_ref()).is_ok_and(|(start, end)| (start..end).contains(&now))
    })
}

// Read the X.509 TBSCertificate fields in order. In particular, never search
// for time-like substrings in a subject name, extension or signature.
fn validity(der: &[u8]) -> ASN1Result<(i64, i64)> {
    yasna::parse_der(der, |reader| reader.read_sequence(|cert| {
        let times = cert.next().read_sequence(|tbs| {
            tbs.read_optional(|r| r.read_tagged(Tag::context(0), |v| v.read_u64()))?;
            skip(tbs.next(), tags::TAG_INTEGER)?; // serial number
            skip(tbs.next(), tags::TAG_SEQUENCE)?; // signature algorithm
            skip(tbs.next(), tags::TAG_SEQUENCE)?; // issuer
            let times = tbs.next().read_sequence(|v| Ok((date(v.next())?, date(v.next())?)))?;
            skip(tbs.next(), tags::TAG_SEQUENCE)?; // subject
            skip(tbs.next(), tags::TAG_SEQUENCE)?; // subject public key
            for n in 1..=3 {
                tbs.read_optional(|r| skip(r, Tag::context(n)))?;
            }
            Ok(times)
        })?;
        skip(cert.next(), tags::TAG_SEQUENCE)?;
        skip(cert.next(), tags::TAG_BITSTRING)?;
        Ok(times)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resumed_chain_requires_current_leaf_and_intermediates() {
        let cert = rcgen::generate_simple_self_signed(vec!["edge.test".into()]).unwrap();
        let leaf = cert.cert.der();
        let (start, end) = validity(leaf).unwrap();
        let chain = std::slice::from_ref(leaf);
        assert!(current(chain, start));
        assert!(!current(chain, start - 1));
        assert!(!current(chain, end));
        assert!(!current(&[], start));
        let mut intermediate = rcgen::CertificateParams::default();
        intermediate.not_after = time::OffsetDateTime::from_unix_timestamp(start + 100).unwrap();
        let issuer = intermediate.self_signed(&rcgen::KeyPair::generate().unwrap()).unwrap();
        let chain = [leaf.clone(), issuer.der().clone()];
        assert!(current(&chain, start + 99));
        assert!(!current(&chain, start + 100));
    }

    #[test]
    fn validity_is_recomputed_with_inclusive_bounds() {
        let cert = Certificate {
            source: "file", sha256: [0; 32], chain_length: 1, validity: Some((12, 20)),
        };
        for (now, state) in [(11, "not_yet_valid"), (12, "valid"), (20, "valid"), (21, "expired")] {
            let value = cert.snapshot(now);
            assert_eq!(value["validity"], state);
            assert_eq!(value["remainingSeconds"], 20 - now);
        }
    }

    #[test]
    fn invalid_dates_do_not_turn_into_valid_certificates_or_epoch_zero() {
        for bytes in [&b"not a certificate"[..], &[0x30, 0], b"\x17\r261231235959Z"] {
            let cert = Certificate::from_chain(&[CertificateDer::from(bytes)], false).unwrap();
            let value = cert.snapshot(0);
            assert_eq!(value["validity"], "unknown");
            assert!(value["notBeforeUnix"].is_null());
            assert!(value["notAfterUnix"].is_null());
            assert!(value["remainingSeconds"].is_null());
            assert_eq!(value["sha256"].as_str().unwrap().len(), 64);
        }
        assert!(Certificate::from_chain(&[], false).is_err());
    }

    #[test]
    fn time_encodings_preserve_centuries_and_reject_impossible_dates() {
        let utc = yasna::parse_der(b"\x17\r491231235959Z", date).unwrap();
        let generalized = yasna::parse_der(b"\x18\x0f20500101000000Z", date).unwrap();
        assert_eq!(utc + 1, generalized);
        assert!(yasna::parse_der(b"\x17\r260230000000Z", date).is_err());
        assert!(yasna::parse_der(b"\x04\r260101000000Z", date).is_err());
    }
}
