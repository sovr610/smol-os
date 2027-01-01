// SPDX-License-Identifier: GPL-3.0-or-later
//! Making and keeping the page's keys.

use std::path::Path;
use std::sync::Arc;

use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, SanType};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::auth::{unix_now, write_private};
use crate::push::Signer;

/// Browsers refuse certificates that are good for much longer.
const CERT_DAYS: i64 = 800;
const RENEW_AFTER: u64 = 700 * 24 * 60 * 60;

#[derive(Serialize, Deserialize)]
struct File {
    /// Unix seconds.
    made: u64,
    cert: Vec<u8>,
    cert_key: Vec<u8>,
    signer: Vec<u8>,
}

pub struct Keys {
    pub signer: Signer,
    pub tls: Arc<rustls::ServerConfig>,
    /// The certificate's SHA-256, as browsers show it.
    pub fingerprint: String,
}

impl std::fmt::Debug for Keys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Keys")
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

fn certificate() -> Result<(Vec<u8>, Vec<u8>), String> {
    let text = |e: rcgen::Error| e.to_string();
    let key = KeyPair::generate().map_err(text)?;
    let names = vec!["termos.local".to_owned(), "localhost".to_owned()];
    let mut params = CertificateParams::new(names).map_err(text)?;
    if let Some(ip) = crate::names::home_address() {
        params.subject_alt_names.push(SanType::IpAddress(ip));
    }
    params.distinguished_name = DistinguishedName::new();
    let name = "TermOS on this computer";
    params.distinguished_name.push(DnType::CommonName, name);
    let day = |days: i64| {
        let when = jiff::Timestamp::now() + jiff::SignedDuration::from_hours(24 * days);
        let d = when.to_zoned_datetime(jiff::tz::TimeZone::UTC).date();
        rcgen::date_time_ymd(
            i32::from(d.year()),
            d.month().unsigned_abs(),
            d.day().unsigned_abs(),
        )
    };
    params.not_before = day(-1);
    params.not_after = day(CERT_DAYS);
    let cert = params.self_signed(&key).map_err(text)?;
    Ok((cert.der().to_vec(), key.serialize_der()))
}

impl Keys {
    /// The keys kept in `file`, or new ones.
    pub fn open(file: &Path) -> Result<Self, String> {
        let kept = std::fs::read(file).ok();
        let kept: Option<File> = kept.and_then(|b| serde_json::from_slice(&b).ok());
        let fresh = |f: &File| unix_now().saturating_sub(f.made) < RENEW_AFTER;
        let kept = match kept {
            Some(f) if fresh(&f) => f,
            old => {
                let (cert, cert_key) = certificate()?;
                // Browsers that were asked for notifications know this one.
                let signer = match old {
                    Some(f) => f.signer,
                    None => Signer::fresh().map_err(|e| e.to_string())?,
                };
                let new = File {
                    made: unix_now(),
                    cert,
                    cert_key,
                    signer,
                };
                let body = serde_json::to_vec(&new).unwrap_or_default();
                write_private(file, &body).map_err(|e| e.to_string())?;
                new
            }
        };
        let hash = Sha256::digest(&kept.cert);
        let pairs: Vec<String> = hash.iter().map(|b| format!("{b:02X}")).collect();
        Ok(Self {
            signer: Signer::new(&kept.signer).map_err(|e| e.to_string())?,
            tls: Arc::new(tls(kept.cert, kept.cert_key)?),
            fingerprint: pairs.join(":"),
        })
    }
}

fn tls(cert: Vec<u8>, key: Vec<u8>) -> Result<rustls::ServerConfig, String> {
    // As in termos-ai (D-183).
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cert = CertificateDer::from(cert);
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key));
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| e.to_string())?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn they_stay_the_same() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("web/keys.json");
        let first = Keys::open(&file).expect("made");
        let second = Keys::open(&file).expect("found");
        assert_eq!(first.fingerprint, second.fingerprint);
        assert_eq!(first.fingerprint.len(), 32 * 3 - 1);
        assert_eq!(first.signer.public(), second.signer.public());
        // What cannot be read is made again.
        std::fs::write(&file, "{").expect("write");
        let third = Keys::open(&file).expect("made again");
        assert_ne!(first.fingerprint, third.fingerprint);
        // An old certificate is renewed, and the browsers' key stays.
        let mut kept: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&file).expect("read")).expect("json");
        kept["made"] = 0.into();
        std::fs::write(&file, kept.to_string()).expect("write");
        let fourth = Keys::open(&file).expect("renewed");
        assert_ne!(third.fingerprint, fourth.fingerprint);
        assert_eq!(third.signer.public(), fourth.signer.public());
    }
}
