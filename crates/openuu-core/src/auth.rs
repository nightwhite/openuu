use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{
    Signature as EdSignature, Signer as _, SigningKey, Verifier as _, VerifyingKey,
};
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;
use rand::Rng as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use thiserror::Error;

// The wallet prefix is a frozen wire value: recovery secrets exported by
// pre-rename builds carry this prefix. They remain valid forever — a recovery
// key is the user's disaster-recovery last resort and must never be invalidated
// by a rebrand.
const WALLET_PREFIX: &str = "rsdesk-rk1:";
// The renamed prefix is still accepted, so a secret exported by a build that
// ran between the rename and the wire-format freeze still restores an identity.
const RENAMED_WALLET_PREFIX: &str = "openuu-rk1:";
const HOST_HANDSHAKE_DOMAIN: &[u8] = b"rsdesk-v1-host-handshake:";
const DEVICE_AUTH_DOMAIN: &[u8] = b"rsdesk-v1-device-auth:";
// The renamed variants are accepted on verification only, so a handshake or
// device authentication signed by a build that ran between the rename and the
// wire-format freeze still verifies.
const RENAMED_HOST_HANDSHAKE_DOMAIN: &[u8] = b"openuu-v1-host-handshake:";
const RENAMED_DEVICE_AUTH_DOMAIN: &[u8] = b"openuu-v1-device-auth:";
const ANSWER_DOMAIN: &[u8] = b"openuu-v1-answer:";

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AuthError {
    #[error("invalid wallet recovery secret")]
    InvalidWalletSecret,
    #[error("invalid pairing code")]
    InvalidPairingCode,
    #[error("pairing code expired")]
    PairingExpired,
    #[error("invalid pairing QR URI")]
    InvalidPairingUri,
    #[error("host public key mismatch (possible MITM)")]
    HostKeyMismatch,
    #[error("invalid cryptographic signature")]
    InvalidSignature,
    #[error("device has been revoked")]
    DeviceRevoked,
    #[error("invalid public key encoding")]
    InvalidPublicKey,
    #[error("invalid sign-in nonce")]
    InvalidNonce,
}

#[derive(Clone)]
pub struct MasterIdentity {
    signing: SigningKey,
}

#[derive(Clone)]
pub struct HostIdentity {
    signing: SigningKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinnedHost {
    pub pubkey: [u8; 32],
    pub fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingToken {
    pub host_id: String,
    pub host_name: String,
    pub signal_url: String,
    pub code_6digit: String,
    pub host_pubkey: [u8; 32],
    pub expires_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "alg", content = "spki_or_raw", rename_all = "snake_case")]
pub enum DeviceSubkeyVerifyingKey {
    Ed25519([u8; 32]),
    P256SpkiDer(Vec<u8>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedChallenge {
    pub device_id: String,
    pub nonce: [u8; 32],
    pub signature: Vec<u8>,
    pub issued_at_unix: i64,
}

impl MasterIdentity {
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::generate(&mut rand::rngs::OsRng),
        }
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed),
        }
    }

    pub fn to_wallet_secret(&self) -> String {
        format!(
            "{WALLET_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(self.signing.to_bytes())
        )
    }

    pub fn from_wallet_secret(secret: &str) -> Result<Self, AuthError> {
        let trimmed = secret.trim();
        let encoded = trimmed
            .strip_prefix(WALLET_PREFIX)
            .or_else(|| trimmed.strip_prefix(RENAMED_WALLET_PREFIX))
            .ok_or(AuthError::InvalidWalletSecret)?;
        let raw = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| AuthError::InvalidWalletSecret)?;
        let bytes: [u8; 32] = raw.try_into().map_err(|_| AuthError::InvalidWalletSecret)?;
        Ok(Self {
            signing: SigningKey::from_bytes(&bytes),
        })
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn seed_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> Vec<u8> {
        self.signing.sign(message).to_bytes().to_vec()
    }

    pub fn verify_with_pubkey(
        pubkey: &[u8; 32],
        message: &[u8],
        sig: &[u8],
    ) -> Result<(), AuthError> {
        let vk = VerifyingKey::from_bytes(pubkey).map_err(|_| AuthError::InvalidPublicKey)?;
        let sig_bytes: [u8; 64] = sig.try_into().map_err(|_| AuthError::InvalidSignature)?;
        let signature = EdSignature::from_bytes(&sig_bytes);
        vk.verify(message, &signature)
            .map_err(|_| AuthError::InvalidSignature)
    }
}

fn host_handshake_transcript_with_domain(
    domain: &[u8],
    nonce: &[u8; 32],
    controller_id: &str,
) -> Vec<u8> {
    let mut buf = Vec::with_capacity(domain.len() + controller_id.len() + 33);
    buf.extend_from_slice(domain);
    buf.extend_from_slice(controller_id.as_bytes());
    buf.push(b':');
    buf.extend_from_slice(nonce);
    buf
}

fn host_handshake_transcript(nonce: &[u8; 32], controller_id: &str) -> Vec<u8> {
    host_handshake_transcript_with_domain(HOST_HANDSHAKE_DOMAIN, nonce, controller_id)
}

pub fn device_auth_transcript(device_id: &str, nonce: &[u8; 32]) -> Vec<u8> {
    device_auth_transcript_with_domain(DEVICE_AUTH_DOMAIN, device_id, nonce)
}

fn device_auth_transcript_with_domain(domain: &[u8], device_id: &str, nonce: &[u8; 32]) -> Vec<u8> {
    let mut buf = Vec::with_capacity(domain.len() + device_id.len() + 32);
    buf.extend_from_slice(domain);
    buf.extend_from_slice(device_id.as_bytes());
    buf.extend_from_slice(nonce);
    buf
}

/// What a host signs of a connection: the two computers, the offer as it came, and its answer as it goes. The keys
/// that the connection is encrypted with are named in those two, so a service in between that puts in one of its own
/// changes what was signed. Each part follows its length: a border that moves changes it too.
fn answer_transcript(host_id: &str, device_id: &str, offer: &str, answer: &str) -> Vec<u8> {
    let mut buf = ANSWER_DOMAIN.to_vec();
    for part in [host_id, device_id, offer, answer] {
        crate::account::push_len_prefixed(&mut buf, part.as_bytes());
    }
    buf
}

/// The nonce that a service wants signed when a computer signs in to it. It is signed as it comes, by the key that
/// also signs what others go by, so it has the length of a nonce or it is not signed.
pub fn sign_in_nonce(encoded: &str) -> Result<[u8; 32], AuthError> {
    let raw = STANDARD
        .decode(encoded)
        .map_err(|_| AuthError::InvalidNonce)?;
    raw.try_into().map_err(|_| AuthError::InvalidNonce)
}

impl HostIdentity {
    pub fn generate() -> Self {
        Self {
            signing: SigningKey::generate(&mut rand::rngs::OsRng),
        }
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed),
        }
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn seed_bytes(&self) -> [u8; 32] {
        self.signing.to_bytes()
    }

    pub fn sign_raw(&self, message: &[u8]) -> Vec<u8> {
        self.signing.sign(message).to_bytes().to_vec()
    }

    pub fn pinned(&self) -> PinnedHost {
        PinnedHost::from_pubkey(self.public_key_bytes())
    }

    pub fn sign_handshake_nonce(&self, nonce: &[u8; 32], controller_id: &str) -> Vec<u8> {
        let msg = host_handshake_transcript(nonce, controller_id);
        self.signing.sign(&msg).to_bytes().to_vec()
    }

    pub fn sign_answer(
        &self,
        host_id: &str,
        device_id: &str,
        offer: &str,
        answer: &str,
    ) -> Vec<u8> {
        self.sign_raw(&answer_transcript(host_id, device_id, offer, answer))
    }
}

impl PinnedHost {
    pub fn from_pubkey(pubkey: [u8; 32]) -> Self {
        let digest = Sha256::digest(pubkey);
        let fingerprint = STANDARD.encode(&digest[..16]);
        Self {
            pubkey,
            fingerprint,
        }
    }

    pub fn verify_host_handshake(
        &self,
        presented_pubkey: &[u8; 32],
        nonce: &[u8; 32],
        controller_id: &str,
        sig: &[u8],
    ) -> Result<(), AuthError> {
        if presented_pubkey.ct_eq(&self.pubkey).unwrap_u8() != 1 {
            return Err(AuthError::HostKeyMismatch);
        }
        let vk = VerifyingKey::from_bytes(&self.pubkey).map_err(|_| AuthError::InvalidPublicKey)?;
        let sig_bytes: [u8; 64] = sig.try_into().map_err(|_| AuthError::InvalidSignature)?;
        let signature = EdSignature::from_bytes(&sig_bytes);
        let msg = host_handshake_transcript(nonce, controller_id);
        if vk.verify(&msg, &signature).is_ok() {
            return Ok(());
        }
        // Hosts running a build from between the rename and the freeze sign
        // over the renamed domain.
        let renamed = host_handshake_transcript_with_domain(
            RENAMED_HOST_HANDSHAKE_DOMAIN,
            nonce,
            controller_id,
        );
        vk.verify(&renamed, &signature)
            .map_err(|_| AuthError::InvalidSignature)
    }

    pub fn verify_answer(
        &self,
        host_id: &str,
        device_id: &str,
        offer: &str,
        answer: &str,
        sig: &[u8],
    ) -> Result<(), AuthError> {
        let signed = answer_transcript(host_id, device_id, offer, answer);
        MasterIdentity::verify_with_pubkey(&self.pubkey, &signed, sig)
    }
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(
                char::from_digit((byte >> 4) as u32, 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit((byte & 0x0f) as u32, 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn percent_decode(input: &str) -> Result<String, AuthError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(AuthError::InvalidPairingUri);
            }
            let hi = (bytes[i + 1] as char)
                .to_digit(16)
                .ok_or(AuthError::InvalidPairingUri)?;
            let lo = (bytes[i + 2] as char)
                .to_digit(16)
                .ok_or(AuthError::InvalidPairingUri)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| AuthError::InvalidPairingUri)
}

impl PairingToken {
    pub fn generate(
        host_id: impl Into<String>,
        host_name: impl Into<String>,
        signal_url: impl Into<String>,
        host_pubkey: [u8; 32],
        now_unix: i64,
        ttl_secs: i64,
    ) -> Self {
        let code_num: u32 = rand::rngs::OsRng.gen_range(0..1_000_000);
        Self {
            host_id: host_id.into(),
            host_name: host_name.into(),
            signal_url: signal_url.into(),
            code_6digit: format!("{code_num:06}"),
            host_pubkey,
            expires_at_unix: now_unix.saturating_add(ttl_secs),
        }
    }

    pub fn to_qr_uri(&self) -> String {
        format!(
            "rsdesk://pair?hid={}&name={}&sig={}&code={}&pk={}&exp={}",
            percent_encode(&self.host_id),
            percent_encode(&self.host_name),
            percent_encode(&self.signal_url),
            percent_encode(&self.code_6digit),
            URL_SAFE_NO_PAD.encode(self.host_pubkey),
            self.expires_at_unix,
        )
    }

    pub fn parse_qr_uri(uri: &str) -> Result<Self, AuthError> {
        // The URI scheme is an interchange format: it keeps the pre-rename
        // spelling so a pre-rename peer can scan it, and both spellings parse.
        let trimmed = uri.trim();
        let query = trimmed
            .strip_prefix("openuu://pair?")
            .or_else(|| trimmed.strip_prefix("rsdesk://pair?"))
            .ok_or(AuthError::InvalidPairingUri)?;
        let mut host_id = None;
        let mut host_name = None;
        let mut signal_url = None;
        let mut code_6digit = None;
        let mut host_pubkey = None;
        let mut expires_at_unix = None;

        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').ok_or(AuthError::InvalidPairingUri)?;
            match k {
                "hid" => host_id = Some(percent_decode(v)?),
                "name" => host_name = Some(percent_decode(v)?),
                "sig" => signal_url = Some(percent_decode(v)?),
                "code" => code_6digit = Some(percent_decode(v)?),
                "pk" => {
                    let raw = URL_SAFE_NO_PAD
                        .decode(v)
                        .map_err(|_| AuthError::InvalidPairingUri)?;
                    let arr: [u8; 32] = raw.try_into().map_err(|_| AuthError::InvalidPairingUri)?;
                    host_pubkey = Some(arr);
                }
                "exp" => {
                    expires_at_unix =
                        Some(v.parse::<i64>().map_err(|_| AuthError::InvalidPairingUri)?);
                }
                _ => {}
            }
        }

        let code = code_6digit.ok_or(AuthError::InvalidPairingUri)?;
        if code.len() != 6 || !code.chars().all(|c| c.is_ascii_digit()) {
            return Err(AuthError::InvalidPairingUri);
        }

        Ok(Self {
            host_id: host_id.ok_or(AuthError::InvalidPairingUri)?,
            host_name: host_name.ok_or(AuthError::InvalidPairingUri)?,
            signal_url: signal_url.ok_or(AuthError::InvalidPairingUri)?,
            code_6digit: code,
            host_pubkey: host_pubkey.ok_or(AuthError::InvalidPairingUri)?,
            expires_at_unix: expires_at_unix.ok_or(AuthError::InvalidPairingUri)?,
        })
    }

    pub fn verify_submission(&self, code: &str, now_unix: i64) -> Result<(), AuthError> {
        if now_unix > self.expires_at_unix {
            return Err(AuthError::PairingExpired);
        }
        let submitted = code.trim().as_bytes();
        let expected = self.code_6digit.as_bytes();
        if submitted.len() != expected.len() || submitted.ct_eq(expected).unwrap_u8() != 1 {
            return Err(AuthError::InvalidPairingCode);
        }
        Ok(())
    }
}

pub fn verify_device_challenge(
    key: &DeviceSubkeyVerifyingKey,
    challenge: &SignedChallenge,
    expected_nonce: &[u8; 32],
    revoked: bool,
) -> Result<(), AuthError> {
    if revoked {
        return Err(AuthError::DeviceRevoked);
    }
    if challenge.nonce.ct_eq(expected_nonce).unwrap_u8() != 1 {
        return Err(AuthError::InvalidSignature);
    }
    let transcript = device_auth_transcript(&challenge.device_id, &challenge.nonce);
    let renamed_transcript = device_auth_transcript_with_domain(
        RENAMED_DEVICE_AUTH_DOMAIN,
        &challenge.device_id,
        &challenge.nonce,
    );
    let verify_ed25519 = |raw: &[u8; 32]| -> Result<(), AuthError> {
        let vk = VerifyingKey::from_bytes(raw).map_err(|_| AuthError::InvalidPublicKey)?;
        let sig_bytes: [u8; 64] = challenge
            .signature
            .as_slice()
            .try_into()
            .map_err(|_| AuthError::InvalidSignature)?;
        let signature = EdSignature::from_bytes(&sig_bytes);
        // Devices signed by a build between the rename and the freeze used
        // the renamed domain; accept either.
        if vk.verify(&transcript, &signature).is_ok() {
            return Ok(());
        }
        vk.verify(&renamed_transcript, &signature)
            .map_err(|_| AuthError::InvalidSignature)
    };
    match key {
        DeviceSubkeyVerifyingKey::Ed25519(raw) => verify_ed25519(raw),
        DeviceSubkeyVerifyingKey::P256SpkiDer(der) => {
            let vk = P256VerifyingKey::from_public_key_der(der)
                .map_err(|_| AuthError::InvalidPublicKey)?;
            let sig = P256Signature::from_der(&challenge.signature)
                .or_else(|_| P256Signature::from_slice(&challenge.signature))
                .map_err(|_| AuthError::InvalidSignature)?;
            if vk.verify(&transcript, &sig).is_ok() {
                return Ok(());
            }
            vk.verify(&renamed_transcript, &sig)
                .map_err(|_| AuthError::InvalidSignature)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey as P256SigningKey;
    use p256::pkcs8::EncodePublicKey as _;

    #[test]
    fn master_recovery_key_roundtrips_for_password_wallet() {
        let master = MasterIdentity::generate();
        let secret = master.to_wallet_secret();
        assert!(secret.starts_with(WALLET_PREFIX));

        let restored = MasterIdentity::from_wallet_secret(&secret).unwrap();
        assert_eq!(master.public_key_bytes(), restored.public_key_bytes());

        let sig = restored.sign(b"authorize-new-ipad");
        MasterIdentity::verify_with_pubkey(&master.public_key_bytes(), b"authorize-new-ipad", &sig)
            .unwrap();
        assert_eq!(
            MasterIdentity::from_wallet_secret("bad-secret").err(),
            Some(AuthError::InvalidWalletSecret)
        );
    }

    #[test]
    fn pairing_code_and_qr_payload_validate_within_ttl() {
        let host = HostIdentity::generate();
        let token = PairingToken::generate(
            "mac-studio",
            "Mac Studio",
            "wss://signal.example.com/ws",
            host.public_key_bytes(),
            1_700_000_000,
            300,
        );
        assert_eq!(token.code_6digit.len(), 6);
        assert!(token.code_6digit.chars().all(|c| c.is_ascii_digit()));

        let uri = token.to_qr_uri();
        let parsed = PairingToken::parse_qr_uri(&uri).unwrap();
        assert_eq!(parsed, token);

        parsed
            .verify_submission(&token.code_6digit, 1_700_000_120)
            .unwrap();
        assert_eq!(
            parsed.verify_submission("000000", 1_700_000_120),
            Err(AuthError::InvalidPairingCode)
        );
        assert_eq!(
            parsed.verify_submission(&token.code_6digit, 1_700_000_301),
            Err(AuthError::PairingExpired)
        );
    }

    #[test]
    fn rejects_mismatched_pinned_host_and_revoked_device() {
        let host_a = HostIdentity::generate();
        let host_b = HostIdentity::generate();
        let pinned = host_a.pinned();
        let nonce = [7u8; 32];

        let valid_sig = host_a.sign_handshake_nonce(&nonce, "iphone-17");
        pinned
            .verify_host_handshake(&host_a.public_key_bytes(), &nonce, "iphone-17", &valid_sig)
            .unwrap();

        let mitm_sig = host_b.sign_handshake_nonce(&nonce, "iphone-17");
        assert_eq!(
            pinned.verify_host_handshake(
                &host_b.public_key_bytes(),
                &nonce,
                "iphone-17",
                &mitm_sig
            ),
            Err(AuthError::HostKeyMismatch)
        );

        let p256_sk = P256SigningKey::random(&mut rand::rngs::OsRng);
        let p256_vk_der = p256_sk
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .to_vec();
        let device_key = DeviceSubkeyVerifyingKey::P256SpkiDer(p256_vk_der);

        let mut transcript = Vec::from(b"rsdesk-v1-device-auth:".as_slice());
        transcript.extend_from_slice(b"iphone-17");
        transcript.extend_from_slice(&nonce);
        let sig: P256Signature = p256_sk.sign(&transcript);

        let challenge = SignedChallenge {
            device_id: "iphone-17".into(),
            nonce,
            signature: sig.to_der().as_bytes().to_vec(),
            issued_at_unix: 1_700_000_000,
        };
        verify_device_challenge(&device_key, &challenge, &nonce, false).unwrap();
        assert_eq!(
            verify_device_challenge(&device_key, &challenge, &nonce, true),
            Err(AuthError::DeviceRevoked)
        );
    }

    #[test]
    fn an_answer_is_signed_for_its_offer_and_for_the_two_computers_of_it() {
        let host = HostIdentity::generate();
        let sig = host.sign_answer("mac", "ipad", "offer", "answer");
        let verify = |host: &HostIdentity, parts: [&str; 4]| {
            let [host_id, device_id, offer, answer] = parts;
            host.pinned()
                .verify_answer(host_id, device_id, offer, answer, &sig)
        };
        verify(&host, ["mac", "ipad", "offer", "answer"]).unwrap();
        for changed in [
            ["mac2", "ipad", "offer", "answer"],
            ["mac", "ipad2", "offer", "answer"],
            ["mac", "ipad", "offer2", "answer"],
            ["mac", "ipad", "offer", "answer2"],
            // The same letters one after the other, with the borders between the parts moved.
            ["maci", "pad", "offer", "answer"],
            ["mac", "ipado", "ffer", "answer"],
            ["mac", "ipad", "offera", "nswer"],
        ] {
            let result = verify(&host, changed);
            assert_eq!(result, Err(AuthError::InvalidSignature), "{changed:?}");
        }
        let other = HostIdentity::generate();
        assert_eq!(
            verify(&other, ["mac", "ipad", "offer", "answer"]),
            Err(AuthError::InvalidSignature)
        );
        assert_eq!(
            host.pinned()
                .verify_answer("mac", "ipad", "offer", "answer", &sig[1..]),
            Err(AuthError::InvalidSignature)
        );
    }

    #[test]
    fn a_service_gets_nothing_signed_that_is_not_a_sign_in_nonce() {
        let nonce = [9u8; 32];
        assert_eq!(sign_in_nonce(&STANDARD.encode(nonce)), Ok(nonce));
        // Anything longer could be a text that this key signs for another purpose.
        let answer = answer_transcript("mac", "ipad", "offer", "answer");
        for refused in [&answer[..], &[9u8; 31], &[9u8; 33], &[]] {
            assert_eq!(
                sign_in_nonce(&STANDARD.encode(refused)),
                Err(AuthError::InvalidNonce)
            );
        }
        assert_eq!(sign_in_nonce("not base64!"), Err(AuthError::InvalidNonce));
        assert!(answer_transcript("", "", "", "").len() > nonce.len());
    }

    #[test]
    fn renamed_wallet_secret_prefix_still_restores_identity() {
        let master = MasterIdentity::generate();
        let encoded = URL_SAFE_NO_PAD.encode(master.signing.to_bytes());
        let renamed_secret = format!("{RENAMED_WALLET_PREFIX}{encoded}");
        let restored = MasterIdentity::from_wallet_secret(&renamed_secret).unwrap();
        assert_eq!(master.public_key_bytes(), restored.public_key_bytes());

        // garbage with either prefix is still rejected
        assert!(MasterIdentity::from_wallet_secret("rsdesk-rk1:!!!not-base64!!!").is_err());
        assert!(MasterIdentity::from_wallet_secret("totally-unknown").is_err());
    }
}
