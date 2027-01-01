// SPDX-License-Identifier: GPL-3.0-or-later
//! Encrypting a notice for one browser (RFC 8291), and signing that it comes
//! from this TermOS (RFC 8292).

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::aead::{AES_128_GCM, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair as _};
use ring::{agreement, hkdf};

use super::{PushError, Subscription};

/// What a service takes at most is 4,096 bytes, with what encryption adds.
const LONGEST: usize = 3000;
const RECORD: u32 = 4096;

struct Len(usize);

impl hkdf::KeyType for Len {
    fn len(&self) -> usize {
        self.0
    }
}

fn expand<const N: usize>(prk: &hkdf::Prk, info: &[&[u8]]) -> Result<[u8; N], PushError> {
    let mut out = [0u8; N];
    prk.expand(info, Len(N))
        .and_then(|okm| okm.fill(&mut out))
        .map_err(|_| PushError::Crypto)?;
    Ok(out)
}

/// `text` for that browser alone: the body of the request (`aes128gcm`,
/// RFC 8188, one record).
pub fn encrypt(to: &Subscription, text: &[u8]) -> Result<Vec<u8>, PushError> {
    if text.len() > LONGEST {
        return Err(PushError::TooLong);
    }
    let (theirs, auth) = to.keys()?;
    let rng = SystemRandom::new();
    let crypto = |_| PushError::Crypto;
    let mine = agreement::EphemeralPrivateKey::generate(&agreement::ECDH_P256, &rng);
    let mine = mine.map_err(crypto)?;
    let public = mine.compute_public_key().map_err(crypto)?;
    let peer = agreement::UnparsedPublicKey::new(&agreement::ECDH_P256, &theirs);
    let ikm: [u8; 32] = agreement::agree_ephemeral(mine, &peer, |shared| {
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &auth).extract(shared);
        expand(&prk, &[b"WebPush: info\0", &theirs, public.as_ref()])
    })
    .map_err(|_| PushError::Key)??;
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).map_err(|_| PushError::Crypto)?;
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &salt).extract(&ikm);
    let key: [u8; 16] = expand(&prk, &[b"Content-Encoding: aes128gcm\0"])?;
    let nonce: [u8; 12] = expand(&prk, &[b"Content-Encoding: nonce\0"])?;
    let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).map_err(crypto)?);
    let mut record = text.to_vec();
    // The last record's mark.
    record.push(2);
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::empty(),
        &mut record,
    )
    .map_err(crypto)?;
    let mut body = Vec::with_capacity(86 + record.len());
    body.extend_from_slice(&salt);
    body.extend_from_slice(&RECORD.to_be_bytes());
    body.push(65);
    body.extend_from_slice(public.as_ref());
    body.extend_from_slice(&record);
    Ok(body)
}

/// The key that says the notices are from this TermOS. A browser takes them
/// from no other.
pub struct Signer {
    key: EcdsaKeyPair,
    rng: SystemRandom,
}

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signer(..)")
    }
}

impl Signer {
    /// A new key, in the form it is kept in.
    pub fn fresh() -> Result<Vec<u8>, PushError> {
        EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &SystemRandom::new())
            .map(|doc| doc.as_ref().to_vec())
            .map_err(|_| PushError::Crypto)
    }

    pub fn new(kept: &[u8]) -> Result<Self, PushError> {
        let rng = SystemRandom::new();
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, kept, &rng)
            .map(|key| Self { key, rng })
            .map_err(|_| PushError::Crypto)
    }

    /// Its public half, for the page.
    pub fn public(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.key.public_key().as_ref())
    }

    /// The `Authorization` of a request to the service at `to`.
    pub(super) fn authorization(&self, to: &str, now: u64) -> Result<String, PushError> {
        let head = r#"{"typ":"JWT","alg":"ES256"}"#;
        // Whom a service could write to: the project, never the user.
        let claims = serde_json::json!({
            "aud": to,
            "exp": now + 12 * 60 * 60,
            "sub": env!("CARGO_PKG_HOMEPAGE"),
        });
        let signed = format!(
            "{}.{}",
            URL_SAFE_NO_PAD.encode(head),
            URL_SAFE_NO_PAD.encode(claims.to_string())
        );
        let sig = self.key.sign(&self.rng, signed.as_bytes());
        let sig = sig.map_err(|_| PushError::Crypto)?;
        let sig = URL_SAFE_NO_PAD.encode(sig.as_ref());
        Ok(format!("vapid t={signed}.{sig}, k={}", self.public()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(s: &str) -> Vec<u8> {
        URL_SAFE_NO_PAD.decode(s).expect("base64")
    }

    /// The browser of RFC 8291's example.
    const KEY: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
    const PUBLIC: &str =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    const AUTH: &str = "BTBZMqHH6r4Tts7J_aSIgg";

    /// What that browser makes of a body.
    fn open(body: &[u8]) -> Option<Vec<u8>> {
        let (salt, rest) = body.split_at(16);
        assert_eq!(rest[..4], RECORD.to_be_bytes());
        assert_eq!(rest[4], 65);
        let (from, sealed) = rest[5..].split_at(65);
        let mine = p256::SecretKey::from_slice(&raw(KEY)).expect("key");
        let theirs = p256::PublicKey::from_sec1_bytes(from).expect("point");
        let shared = p256::ecdh::diffie_hellman(mine.to_nonzero_scalar(), theirs.as_affine());
        let shared = shared.raw_secret_bytes();
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, &raw(AUTH)).extract(shared);
        let ikm: [u8; 32] = expand(&prk, &[b"WebPush: info\0", &raw(PUBLIC), from]).expect("ikm");
        let prk = hkdf::Salt::new(hkdf::HKDF_SHA256, salt).extract(&ikm);
        let key: [u8; 16] = expand(&prk, &[b"Content-Encoding: aes128gcm\0"]).expect("key");
        let nonce: [u8; 12] = expand(&prk, &[b"Content-Encoding: nonce\0"]).expect("nonce");
        let key = LessSafeKey::new(UnboundKey::new(&AES_128_GCM, &key).expect("key"));
        let mut sealed = sealed.to_vec();
        let nonce = Nonce::assume_unique_for_key(nonce);
        let text = key.open_in_place(nonce, Aad::empty(), &mut sealed).ok()?;
        let (end, text) = text.split_last()?;
        assert_eq!(*end, 2);
        Some(text.to_vec())
    }

    #[test]
    fn only_that_browser_can_read_it() {
        // The example itself: this browser reads as the standard says.
        let example = raw(
            "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
        );
        let text = open(&example).expect("opens");
        assert_eq!(text, b"When I grow up, I want to be a watermelon");
        // And it reads what TermOS writes.
        let to = Subscription::new("https://web.push.apple.com/abc", PUBLIC, AUTH);
        let to = to.expect("good");
        let body = encrypt(&to, b"claude needs you").expect("encrypted");
        assert!(!body.windows(6).any(|w| w == b"claude"));
        assert_eq!(open(&body).as_deref(), Some(&b"claude needs you"[..]));
        // No two are alike, and a changed one does not open.
        assert_ne!(encrypt(&to, b"claude needs you").expect("encrypted"), body);
        let mut other = body;
        *other.last_mut().expect("bytes") ^= 1;
        assert_eq!(open(&other), None);
        let long = vec![b'x'; LONGEST + 1];
        assert_eq!(encrypt(&to, &long), Err(PushError::TooLong));
    }

    #[test]
    fn a_notice_is_signed_and_names_nobody() {
        let kept = Signer::fresh().expect("key");
        let signer = Signer::new(&kept).expect("signer");
        let auth = signer
            .authorization("https://web.push.apple.com", 1000)
            .expect("signed");
        let (token, key) = auth
            .strip_prefix("vapid t=")
            .and_then(|r| r.split_once(", k="))
            .expect("form");
        assert_eq!(key, signer.public());
        let (signed, sig) = token.rsplit_once('.').expect("token");
        ring::signature::UnparsedPublicKey::new(
            &ring::signature::ECDSA_P256_SHA256_FIXED,
            raw(key),
        )
        .verify(signed.as_bytes(), &raw(sig))
        .expect("verifies");
        let claims = raw(signed.split_once('.').expect("claims").1);
        let claims: serde_json::Value = serde_json::from_slice(&claims).expect("json");
        assert_eq!(claims["aud"], "https://web.push.apple.com");
        assert_eq!(claims["exp"], 1000 + 12 * 60 * 60);
        assert_eq!(claims["sub"], env!("CARGO_PKG_HOMEPAGE"));
    }
}
