use aes_gcm::Aes256Gcm;
use aes_gcm::aead::{Aead, KeyInit, Payload};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hkdf::Hkdf;
use rand::RngCore as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};

use crate::auth::{DeviceSubkeyVerifyingKey, MasterIdentity};
use crate::protocol::DevicePlatform;

pub const OWNER_ID_DOMAIN: &[u8] = b"rsdesk-owner-v1:";
pub const WEBAUTHN_PRF_EVAL_INPUT_LABEL: &[u8] = b"rsdesk-v2-webauthn-prf-eval-v1";
pub const VAULT_HKDF_INFO: &[u8] = b"rsdesk-v2-vault-wrap";
pub const VAULT_AAD_PREFIX: &[u8] = b"rsdesk-v2-vault-aad:";
pub const QR_ENROLL_HKDF_INFO: &[u8] = b"rsdesk-v2-qr-enroll-v1";
pub const DEVICE_CERT_DOMAIN: &[u8] = b"rsdesk-v2-device-cert:";
pub const REVOKE_EVENT_DOMAIN: &[u8] = b"rsdesk-v2-revoke:";
pub const PASSKEY_BIND_DOMAIN: &[u8] = b"rsdesk-v2-passkey-bind:";
pub const PASSKEY_ADMIN_DOMAIN: &[u8] = b"rsdesk-v2-passkey-admin:";

// The protocol domains are frozen wire values: the pre-rename labels are what
// the code signs with, and the renamed variants below are still accepted so
// data written by a build between the rename and the freeze stays valid.
pub const RENAMED_OWNER_ID_DOMAIN: &[u8] = b"openuu-owner-v1:";
pub const RENAMED_VAULT_HKDF_INFO: &[u8] = b"openuu-v2-vault-wrap";
pub const RENAMED_VAULT_AAD_PREFIX: &[u8] = b"openuu-v2-vault-aad:";
pub const RENAMED_DEVICE_CERT_DOMAIN: &[u8] = b"openuu-v2-device-cert:";
pub const RENAMED_REVOKE_EVENT_DOMAIN: &[u8] = b"openuu-v2-revoke:";
pub const RENAMED_PASSKEY_BIND_DOMAIN: &[u8] = b"openuu-v2-passkey-bind:";
pub const RENAMED_PASSKEY_ADMIN_DOMAIN: &[u8] = b"openuu-v2-passkey-admin:";
pub const RENAMED_QR_ENROLL_HKDF_INFO: &[u8] = b"openuu-v2-qr-enroll-v1";

fn passkey_bind_transcript_with_domain(
    domain: &[u8],
    challenge_id: &str,
    cred_id_b64url: &str,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(domain.len() + challenge_id.len() + 1 + cred_id_b64url.len());
    out.extend_from_slice(domain);
    out.extend_from_slice(challenge_id.as_bytes());
    out.push(b':');
    out.extend_from_slice(cred_id_b64url.as_bytes());
    out
}

pub fn passkey_bind_transcript(challenge_id: &str, cred_id_b64url: &str) -> Vec<u8> {
    passkey_bind_transcript_with_domain(PASSKEY_BIND_DOMAIN, challenge_id, cred_id_b64url)
}

pub fn sign_passkey_bind(
    master: &MasterIdentity,
    challenge_id: &str,
    cred_id_b64url: &str,
) -> Vec<u8> {
    master.sign(&passkey_bind_transcript(challenge_id, cred_id_b64url))
}

pub fn verify_passkey_bind(
    owner_pubkey: &[u8; 32],
    challenge_id: &str,
    cred_id_b64url: &str,
    sig: &[u8],
) -> Result<(), AccountError> {
    let transcript = passkey_bind_transcript(challenge_id, cred_id_b64url);
    if MasterIdentity::verify_with_pubkey(owner_pubkey, &transcript, sig).is_ok() {
        return Ok(());
    }
    // Builds between the rename and the freeze signed over the renamed domain.
    let renamed = passkey_bind_transcript_with_domain(
        RENAMED_PASSKEY_BIND_DOMAIN,
        challenge_id,
        cred_id_b64url,
    );
    MasterIdentity::verify_with_pubkey(owner_pubkey, &renamed, sig)
        .map_err(|_| AccountError::InvalidSignature)
}

fn passkey_admin_transcript_with_domain(
    domain: &[u8],
    action: &str,
    target: &str,
    timestamp_unix: i64,
) -> Vec<u8> {
    let ts = timestamp_unix.to_string();
    let mut out = Vec::with_capacity(domain.len() + action.len() + 1 + target.len() + 1 + ts.len());
    out.extend_from_slice(domain);
    out.extend_from_slice(action.as_bytes());
    out.push(b':');
    out.extend_from_slice(target.as_bytes());
    out.push(b':');
    out.extend_from_slice(ts.as_bytes());
    out
}

pub fn passkey_admin_transcript(action: &str, target: &str, timestamp_unix: i64) -> Vec<u8> {
    passkey_admin_transcript_with_domain(PASSKEY_ADMIN_DOMAIN, action, target, timestamp_unix)
}

pub fn sign_passkey_admin(
    master: &MasterIdentity,
    action: &str,
    target: &str,
    timestamp_unix: i64,
) -> Vec<u8> {
    master.sign(&passkey_admin_transcript(action, target, timestamp_unix))
}

pub fn verify_passkey_admin(
    owner_pubkey: &[u8; 32],
    action: &str,
    target: &str,
    timestamp_unix: i64,
    sig: &[u8],
) -> Result<(), AccountError> {
    let transcript = passkey_admin_transcript(action, target, timestamp_unix);
    if MasterIdentity::verify_with_pubkey(owner_pubkey, &transcript, sig).is_ok() {
        return Ok(());
    }
    // Builds between the rename and the freeze signed over the renamed domain.
    let renamed = passkey_admin_transcript_with_domain(
        RENAMED_PASSKEY_ADMIN_DOMAIN,
        action,
        target,
        timestamp_unix,
    );
    MasterIdentity::verify_with_pubkey(owner_pubkey, &renamed, sig)
        .map_err(|_| AccountError::InvalidSignature)
}

pub fn webauthn_prf_eval_first() -> [u8; 32] {
    Sha256::digest(WEBAUTHN_PRF_EVAL_INPUT_LABEL).into()
}

pub fn x25519_public_from_secret(secret: &[u8; 32]) -> [u8; 32] {
    let sk = X25519StaticSecret::from(*secret);
    X25519PublicKey::from(&sk).to_bytes()
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum AccountError {
    #[error("owner public key mismatch")]
    OwnerKeyMismatch,
    #[error("invalid cryptographic signature")]
    InvalidSignature,
    #[error("invalid public key encoding")]
    InvalidPublicKey,
    #[error("invalid certificate version or field")]
    InvalidCertificate,
    #[error("invalid revocation sequence")]
    InvalidRevocationSeq,
    #[error("failed to encrypt or decrypt master vault")]
    VaultDecryptFailed,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct OwnerId(String);

impl OwnerId {
    pub fn from_owner_pubkey(pubkey: &[u8; 32]) -> Self {
        Self::derive_with_domain(OWNER_ID_DOMAIN, pubkey)
    }

    /// Owner id as derived by builds that used the renamed domain. Accepted so
    /// an account written between the rename and the wire-format freeze is
    /// still found.
    pub fn renamed_from_owner_pubkey(pubkey: &[u8; 32]) -> Self {
        Self::derive_with_domain(RENAMED_OWNER_ID_DOMAIN, pubkey)
    }

    /// Whether this id is a valid derivation of the given public key under
    /// either the frozen or the renamed domain.
    pub fn matches_owner_pubkey(&self, pubkey: &[u8; 32]) -> bool {
        self == &Self::from_owner_pubkey(pubkey) || self == &Self::renamed_from_owner_pubkey(pubkey)
    }

    /// Owner id derivation shared by the current and the renamed domain, so the
    /// two cannot drift apart.
    fn derive_with_domain(domain: &[u8], pubkey: &[u8; 32]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(domain);
        hasher.update(pubkey);
        let digest = hasher.finalize();
        Self(hex::encode(&digest[..16]))
    }

    pub fn from_trusted_hex(raw: String) -> Self {
        Self(raw)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn short_display(&self) -> String {
        let upper = self.0.to_ascii_uppercase();
        if upper.len() >= 8 {
            format!("{}·{}", &upper[0..4], &upper[4..8])
        } else {
            upper
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCapabilities {
    pub can_be_controlled: bool,
    pub can_control: bool,
}

#[derive(Debug, Clone)]
pub struct DeviceCertParams {
    pub cert_version: u32,
    pub device_id: String,
    pub device_pubkey: DeviceSubkeyVerifyingKey,
    pub host_pubkey_b64: Option<String>,
    pub platform: DevicePlatform,
    pub capabilities: DeviceCapabilities,
    pub issued_at_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCertificate {
    pub version: u8,
    pub cert_version: u32,
    pub owner_pubkey_b64: String,
    pub device_id: String,
    pub device_pubkey: DeviceSubkeyVerifyingKey,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_pubkey_b64: Option<String>,
    pub platform: DevicePlatform,
    pub capabilities: DeviceCapabilities,
    pub issued_at_unix: i64,
    pub owner_sig_b64: String,
}

pub(crate) fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
    buf.extend_from_slice(bytes);
}

fn platform_tag(p: DevicePlatform) -> &'static [u8] {
    match p {
        DevicePlatform::Ios => b"ios",
        DevicePlatform::IpadOs => b"ipad_os",
        DevicePlatform::Android => b"android",
        DevicePlatform::MacOs => b"mac_os",
        DevicePlatform::Windows => b"windows",
    }
}

impl DeviceCertificate {
    fn canonical_transcript(&self) -> Vec<u8> {
        self.transcript_with_domain(DEVICE_CERT_DOMAIN)
    }

    fn transcript_with_domain(&self, domain: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(domain);
        buf.push(self.version);
        buf.extend_from_slice(&self.cert_version.to_be_bytes());
        push_len_prefixed(&mut buf, self.owner_pubkey_b64.as_bytes());
        push_len_prefixed(&mut buf, self.device_id.as_bytes());
        match &self.device_pubkey {
            DeviceSubkeyVerifyingKey::Ed25519(raw) => {
                push_len_prefixed(&mut buf, b"ed25519");
                push_len_prefixed(&mut buf, raw);
            }
            DeviceSubkeyVerifyingKey::P256SpkiDer(der) => {
                push_len_prefixed(&mut buf, b"p256_spki_der");
                push_len_prefixed(&mut buf, der);
            }
        }
        match &self.host_pubkey_b64 {
            Some(h) => {
                buf.push(1);
                push_len_prefixed(&mut buf, h.as_bytes());
            }
            None => buf.push(0),
        }
        push_len_prefixed(&mut buf, platform_tag(self.platform));
        buf.push(u8::from(self.capabilities.can_be_controlled));
        buf.push(u8::from(self.capabilities.can_control));
        buf.extend_from_slice(&self.issued_at_unix.to_be_bytes());
        buf
    }

    pub fn sign(master: &MasterIdentity, params: DeviceCertParams) -> Self {
        let mut cert = Self {
            version: 1,
            cert_version: params.cert_version,
            owner_pubkey_b64: STANDARD.encode(master.public_key_bytes()),
            device_id: params.device_id,
            device_pubkey: params.device_pubkey,
            host_pubkey_b64: params.host_pubkey_b64,
            platform: params.platform,
            capabilities: params.capabilities,
            issued_at_unix: params.issued_at_unix,
            owner_sig_b64: String::new(),
        };
        let transcript = cert.canonical_transcript();
        let sig = master.sign(&transcript);
        cert.owner_sig_b64 = STANDARD.encode(sig);
        cert
    }

    pub fn owner_pubkey_bytes(&self) -> Result<[u8; 32], AccountError> {
        let raw = STANDARD
            .decode(&self.owner_pubkey_b64)
            .map_err(|_| AccountError::InvalidPublicKey)?;
        raw.try_into().map_err(|_| AccountError::InvalidPublicKey)
    }

    pub fn host_pubkey_bytes(&self) -> Result<Option<[u8; 32]>, AccountError> {
        match &self.host_pubkey_b64 {
            None => Ok(None),
            Some(b64) => {
                let raw = STANDARD
                    .decode(b64)
                    .map_err(|_| AccountError::InvalidPublicKey)?;
                let arr: [u8; 32] = raw.try_into().map_err(|_| AccountError::InvalidPublicKey)?;
                Ok(Some(arr))
            }
        }
    }

    pub fn device_pubkey_raw_bytes(&self) -> Vec<u8> {
        match &self.device_pubkey {
            DeviceSubkeyVerifyingKey::Ed25519(raw) => raw.to_vec(),
            DeviceSubkeyVerifyingKey::P256SpkiDer(der) => der.clone(),
        }
    }

    pub fn verify(&self, expected_owner_pubkey: &[u8; 32]) -> Result<(), AccountError> {
        if self.version != 1 || self.cert_version == 0 || self.device_id.trim().is_empty() {
            return Err(AccountError::InvalidCertificate);
        }
        if self.capabilities.can_be_controlled && self.host_pubkey_bytes()?.is_none() {
            return Err(AccountError::InvalidCertificate);
        }
        let cert_owner = self.owner_pubkey_bytes()?;
        if &cert_owner != expected_owner_pubkey {
            return Err(AccountError::OwnerKeyMismatch);
        }
        let sig = STANDARD
            .decode(&self.owner_sig_b64)
            .map_err(|_| AccountError::InvalidSignature)?;
        let transcript = self.canonical_transcript();
        if MasterIdentity::verify_with_pubkey(expected_owner_pubkey, &transcript, &sig).is_ok() {
            return Ok(());
        }
        // Fall back to the renamed domain for certificates signed by a build
        // that ran between the rename and the wire-format freeze.
        let renamed_transcript = self.transcript_with_domain(RENAMED_DEVICE_CERT_DOMAIN);
        MasterIdentity::verify_with_pubkey(expected_owner_pubkey, &renamed_transcript, &sig)
            .map_err(|_| AccountError::InvalidSignature)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RevocationEvent {
    pub version: u8,
    pub owner_pubkey_b64: String,
    pub seq: u64,
    pub revoked_device_id: String,
    pub revoked_at_unix: i64,
    pub owner_sig_b64: String,
}

impl RevocationEvent {
    fn canonical_transcript(&self) -> Vec<u8> {
        self.transcript_with_domain(REVOKE_EVENT_DOMAIN)
    }

    fn transcript_with_domain(&self, domain: &[u8]) -> Vec<u8> {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(domain);
        buf.push(self.version);
        push_len_prefixed(&mut buf, self.owner_pubkey_b64.as_bytes());
        buf.extend_from_slice(&self.seq.to_be_bytes());
        push_len_prefixed(&mut buf, self.revoked_device_id.as_bytes());
        buf.extend_from_slice(&self.revoked_at_unix.to_be_bytes());
        buf
    }

    pub fn sign(
        master: &MasterIdentity,
        seq: u64,
        revoked_device_id: String,
        revoked_at_unix: i64,
    ) -> Self {
        let mut ev = Self {
            version: 1,
            owner_pubkey_b64: STANDARD.encode(master.public_key_bytes()),
            seq,
            revoked_device_id,
            revoked_at_unix,
            owner_sig_b64: String::new(),
        };
        let transcript = ev.canonical_transcript();
        ev.owner_sig_b64 = STANDARD.encode(master.sign(&transcript));
        ev
    }

    pub fn verify(&self, expected_owner_pubkey: &[u8; 32]) -> Result<(), AccountError> {
        if self.version != 1 || self.seq == 0 || self.revoked_device_id.trim().is_empty() {
            return Err(AccountError::InvalidRevocationSeq);
        }
        let ev_owner: [u8; 32] = STANDARD
            .decode(&self.owner_pubkey_b64)
            .map_err(|_| AccountError::InvalidPublicKey)?
            .try_into()
            .map_err(|_| AccountError::InvalidPublicKey)?;
        if &ev_owner != expected_owner_pubkey {
            return Err(AccountError::OwnerKeyMismatch);
        }
        let sig = STANDARD
            .decode(&self.owner_sig_b64)
            .map_err(|_| AccountError::InvalidSignature)?;
        let transcript = self.canonical_transcript();
        if MasterIdentity::verify_with_pubkey(expected_owner_pubkey, &transcript, &sig).is_ok() {
            return Ok(());
        }
        // Fall back to the renamed domain for revocation events signed by a
        // build that ran between the rename and the wire-format freeze.
        let renamed_transcript = self.transcript_with_domain(RENAMED_REVOKE_EVENT_DOMAIN);
        MasterIdentity::verify_with_pubkey(expected_owner_pubkey, &renamed_transcript, &sig)
            .map_err(|_| AccountError::InvalidSignature)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptedMasterVault {
    pub version: u8,
    pub hkdf_salt_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

fn vault_aad(owner_pubkey: &[u8; 32], cred_id: &[u8]) -> Vec<u8> {
    vault_aad_with_prefix(VAULT_AAD_PREFIX, owner_pubkey, cred_id)
}

fn vault_aad_with_prefix(prefix: &[u8], owner_pubkey: &[u8; 32], cred_id: &[u8]) -> Vec<u8> {
    let mut aad = Vec::with_capacity(prefix.len() + 32 + cred_id.len());
    aad.extend_from_slice(prefix);
    aad.extend_from_slice(owner_pubkey);
    aad.extend_from_slice(cred_id);
    aad
}

fn derive_vault_key(
    prf_output_first: &[u8; 32],
    hkdf_salt: &[u8; 32],
) -> Result<[u8; 32], AccountError> {
    derive_vault_key_with_info(VAULT_HKDF_INFO, prf_output_first, hkdf_salt)
}

fn derive_vault_key_with_info(
    info: &[u8],
    prf_output_first: &[u8; 32],
    hkdf_salt: &[u8; 32],
) -> Result<[u8; 32], AccountError> {
    let hk = Hkdf::<Sha256>::new(Some(hkdf_salt), prf_output_first);
    let mut okm = [0u8; 32];
    hk.expand(info, &mut okm)
        .map_err(|_| AccountError::VaultDecryptFailed)?;
    Ok(okm)
}

impl EncryptedMasterVault {
    pub fn seal(
        master_seed: &[u8; 32],
        owner_pubkey: &[u8; 32],
        cred_id: &[u8],
        prf_output_first: &[u8; 32],
        hkdf_salt: [u8; 32],
        nonce: [u8; 12],
    ) -> Result<Self, AccountError> {
        let key = derive_vault_key(prf_output_first, &hkdf_salt)?;
        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|_| AccountError::VaultDecryptFailed)?;
        let aad = vault_aad(owner_pubkey, cred_id);
        let ct = cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: master_seed.as_slice(),
                    aad: aad.as_slice(),
                },
            )
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        Ok(Self {
            version: 1,
            hkdf_salt_b64: STANDARD.encode(hkdf_salt),
            nonce_b64: STANDARD.encode(nonce),
            ciphertext_b64: STANDARD.encode(ct),
        })
    }

    pub fn open(
        &self,
        owner_pubkey: &[u8; 32],
        cred_id: &[u8],
        prf_output_first: &[u8; 32],
    ) -> Result<[u8; 32], AccountError> {
        if self.version != 1 {
            return Err(AccountError::VaultDecryptFailed);
        }
        let hkdf_salt: [u8; 32] = STANDARD
            .decode(&self.hkdf_salt_b64)
            .map_err(|_| AccountError::VaultDecryptFailed)?
            .try_into()
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        let nonce: [u8; 12] = STANDARD
            .decode(&self.nonce_b64)
            .map_err(|_| AccountError::VaultDecryptFailed)?
            .try_into()
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        let ct = STANDARD
            .decode(&self.ciphertext_b64)
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        let decrypt_with = |key: [u8; 32], aad: Vec<u8>| -> Result<Vec<u8>, AccountError> {
            let cipher =
                Aes256Gcm::new_from_slice(&key).map_err(|_| AccountError::VaultDecryptFailed)?;
            cipher
                .decrypt(
                    (&nonce).into(),
                    Payload {
                        msg: ct.as_slice(),
                        aad: aad.as_slice(),
                    },
                )
                .map_err(|_| AccountError::VaultDecryptFailed)
        };
        let key = derive_vault_key(prf_output_first, &hkdf_salt)?;
        let aad = vault_aad(owner_pubkey, cred_id);
        let pt = match decrypt_with(key, aad) {
            Ok(pt) => pt,
            Err(_) => {
                // Vaults sealed by a build between the rename and the
                // wire-format freeze used the renamed HKDF info and AAD prefix.
                let renamed_key = derive_vault_key_with_info(
                    RENAMED_VAULT_HKDF_INFO,
                    prf_output_first,
                    &hkdf_salt,
                )?;
                let renamed_aad =
                    vault_aad_with_prefix(RENAMED_VAULT_AAD_PREFIX, owner_pubkey, cred_id);
                decrypt_with(renamed_key, renamed_aad)?
            }
        };
        pt.try_into().map_err(|_| AccountError::VaultDecryptFailed)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QrEnrollmentEnvelope {
    pub version: u8,
    pub sender_x25519_pub_b64: String,
    pub nonce_b64: String,
    pub ciphertext_b64: String,
}

impl QrEnrollmentEnvelope {
    pub fn seal(master_seed: &[u8; 32], peer_x25519_pub: &[u8; 32]) -> Result<Self, AccountError> {
        let mut eph_secret_bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut eph_secret_bytes);
        let eph_secret = X25519StaticSecret::from(eph_secret_bytes);
        let eph_pub = X25519PublicKey::from(&eph_secret);
        let peer_pub = X25519PublicKey::from(*peer_x25519_pub);
        let shared = eph_secret.diffie_hellman(&peer_pub);

        let hk = Hkdf::<Sha256>::new(Some(eph_pub.as_bytes()), shared.as_bytes());
        let mut key = [0u8; 32];
        hk.expand(QR_ENROLL_HKDF_INFO, &mut key)
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        let mut nonce = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce);

        let cipher =
            Aes256Gcm::new_from_slice(&key).map_err(|_| AccountError::VaultDecryptFailed)?;
        let ct = cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: master_seed.as_slice(),
                    aad: peer_x25519_pub.as_slice(),
                },
            )
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        Ok(Self {
            version: 1,
            sender_x25519_pub_b64: STANDARD.encode(eph_pub.as_bytes()),
            nonce_b64: STANDARD.encode(nonce),
            ciphertext_b64: STANDARD.encode(ct),
        })
    }

    pub fn open(&self, local_x25519_secret: &[u8; 32]) -> Result<[u8; 32], AccountError> {
        if self.version != 1 {
            return Err(AccountError::VaultDecryptFailed);
        }
        let sender_pub_bytes: [u8; 32] = STANDARD
            .decode(&self.sender_x25519_pub_b64)
            .map_err(|_| AccountError::VaultDecryptFailed)?
            .try_into()
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        let nonce: [u8; 12] = STANDARD
            .decode(&self.nonce_b64)
            .map_err(|_| AccountError::VaultDecryptFailed)?
            .try_into()
            .map_err(|_| AccountError::VaultDecryptFailed)?;
        let ct = STANDARD
            .decode(&self.ciphertext_b64)
            .map_err(|_| AccountError::VaultDecryptFailed)?;

        let local_secret = X25519StaticSecret::from(*local_x25519_secret);
        let local_pub = X25519PublicKey::from(&local_secret);
        let sender_pub = X25519PublicKey::from(sender_pub_bytes);
        let shared = local_secret.diffie_hellman(&sender_pub);

        let decrypt_with = |info: &[u8]| -> Result<Vec<u8>, AccountError> {
            let hk = Hkdf::<Sha256>::new(Some(&sender_pub_bytes), shared.as_bytes());
            let mut key = [0u8; 32];
            hk.expand(info, &mut key)
                .map_err(|_| AccountError::VaultDecryptFailed)?;
            let cipher =
                Aes256Gcm::new_from_slice(&key).map_err(|_| AccountError::VaultDecryptFailed)?;
            cipher
                .decrypt(
                    (&nonce).into(),
                    Payload {
                        msg: ct.as_slice(),
                        aad: local_pub.as_bytes().as_slice(),
                    },
                )
                .map_err(|_| AccountError::VaultDecryptFailed)
        };
        // Envelopes sealed by a build between the rename and the freeze used
        // the renamed HKDF info.
        let pt = decrypt_with(QR_ENROLL_HKDF_INFO)
            .or_else(|_| decrypt_with(RENAMED_QR_ENROLL_HKDF_INFO))?;
        pt.try_into().map_err(|_| AccountError::VaultDecryptFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_device_certificate_roundtrips_and_binds_the_platform() {
        let owner = MasterIdentity::generate();
        let cert = DeviceCertificate::sign(
            &owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: "dev_windows_1".into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
                host_pubkey_b64: Some(STANDARD.encode([9u8; 32])),
                platform: DevicePlatform::Windows,
                capabilities: DeviceCapabilities {
                    can_be_controlled: true,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000,
            },
        );
        let json = serde_json::to_string(&cert).unwrap();
        assert!(json.contains("\"platform\":\"windows\""));
        let mut decoded: DeviceCertificate = serde_json::from_str(&json).unwrap();
        decoded.verify(&owner.public_key_bytes()).unwrap();
        decoded.platform = DevicePlatform::MacOs;
        assert_eq!(
            decoded.verify(&owner.public_key_bytes()),
            Err(AccountError::InvalidSignature)
        );
    }

    #[test]
    fn device_certificate_and_revocation_reject_forged_owner_or_swapped_host_key() {
        let owner = MasterIdentity::generate();
        let attacker = MasterIdentity::generate();
        let owner_id = OwnerId::from_owner_pubkey(&owner.public_key_bytes());
        assert_eq!(owner_id.as_str().len(), 32);
        assert_eq!(owner_id.short_display().chars().count(), 9);

        let host_pk = [9u8; 32];
        let mut cert = DeviceCertificate::sign(
            &owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: "dev_mac_1".into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([3u8; 32]),
                host_pubkey_b64: Some(STANDARD.encode(host_pk)),
                platform: DevicePlatform::MacOs,
                capabilities: DeviceCapabilities {
                    can_be_controlled: true,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000,
            },
        );
        cert.verify(&owner.public_key_bytes()).unwrap();
        assert_eq!(
            cert.verify(&attacker.public_key_bytes()),
            Err(AccountError::OwnerKeyMismatch)
        );

        cert.host_pubkey_b64 = Some(STANDARD.encode([8u8; 32]));
        assert_eq!(
            cert.verify(&owner.public_key_bytes()),
            Err(AccountError::InvalidSignature)
        );

        let rev = RevocationEvent::sign(&owner, 1, "dev_lost".into(), 1_733_280_100);
        rev.verify(&owner.public_key_bytes()).unwrap();
        assert_eq!(
            rev.verify(&attacker.public_key_bytes()),
            Err(AccountError::OwnerKeyMismatch)
        );
    }

    #[test]
    fn encrypted_master_vault_uses_fixed_prf_eval_constant_and_binds_cred_id_aad() {
        let expected_eval: [u8; 32] = Sha256::digest(b"rsdesk-v2-webauthn-prf-eval-v1").into();
        assert_eq!(webauthn_prf_eval_first(), expected_eval);

        let owner = MasterIdentity::generate();
        let seed = owner.seed_bytes();
        let vault = EncryptedMasterVault::seal(
            &seed,
            &owner.public_key_bytes(),
            b"cred-icloud-1",
            &[0x42u8; 32],
            [0x11u8; 32],
            [0x22u8; 12],
        )
        .unwrap();
        let opened = vault
            .open(&owner.public_key_bytes(), b"cred-icloud-1", &[0x42u8; 32])
            .unwrap();
        assert_eq!(opened, seed);
        assert_eq!(
            vault.open(&owner.public_key_bytes(), b"cred-other", &[0x42u8; 32]),
            Err(AccountError::VaultDecryptFailed)
        );
        assert_eq!(
            vault.open(&owner.public_key_bytes(), b"cred-icloud-1", &[0x99u8; 32]),
            Err(AccountError::VaultDecryptFailed)
        );
    }

    #[test]
    fn encrypted_master_vault_deterministic_golden_vector_for_swift_and_kotlin() {
        let seed = [0x01u8; 32];
        let owner = MasterIdentity::from_seed(seed);
        let owner_pk = owner.public_key_bytes();
        let cred_id = b"golden-cred-1";
        let prf_out = [0xAAu8; 32];
        let salt = [0x11u8; 32];
        let nonce = [0x22u8; 12];
        let vault =
            EncryptedMasterVault::seal(&seed, &owner_pk, cred_id, &prf_out, salt, nonce).unwrap();
        assert_eq!(
            STANDARD.encode(webauthn_prf_eval_first()),
            "Jzvty2FeNjyXR0wzI2GTgvVg9oUds++snebcg+DBIck="
        );
        assert_eq!(
            STANDARD.encode(owner_pk),
            "iojj3XQJ8ZX9UtstPLpdcspnCb8dlBIb83SIAbQPb1w="
        );
        assert_eq!(
            vault.hkdf_salt_b64,
            "ERERERERERERERERERERERERERERERERERERERERERE="
        );
        assert_eq!(vault.nonce_b64, "IiIiIiIiIiIiIiIi");
        assert_eq!(
            vault.ciphertext_b64,
            "kc6rvP1yJ3JLd5yFpI8Iz2p6FjeCXvheIMYNbbxpLgqH+uPT3bKSlw1joStBJHcP"
        );
        assert_eq!(vault.open(&owner_pk, cred_id, &prf_out).unwrap(), seed);

        // Cross-language golden DeviceCertificate & RevocationEvent vectors locked with Swift & Kotlin
        let golden_cert = DeviceCertificate::sign(
            &owner,
            DeviceCertParams {
                cert_version: 2,
                device_id: "dev_mac_golden".into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([0x03u8; 32]),
                host_pubkey_b64: Some(STANDARD.encode([0x04u8; 32])),
                platform: DevicePlatform::MacOs,
                capabilities: DeviceCapabilities {
                    can_be_controlled: true,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000,
            },
        );
        assert_eq!(
            golden_cert.owner_sig_b64,
            "X6gEhvw++z9H01Fl2jNsfzvZZn1//SAr+a0B2ND/C3ghjJ/+tNBNMKII0j+zh/nzcw3DWFCfWR98QA6ygVSWBw=="
        );
        golden_cert.verify(&owner_pk).unwrap();
        let cert_json = serde_json::to_string(&golden_cert).unwrap();
        assert!(cert_json.contains("\"alg\":\"ed25519\""));
        assert!(cert_json.contains("\"spki_or_raw\""));

        let golden_rev =
            RevocationEvent::sign(&owner, 4, "dev_revoked_golden".into(), 1_733_280_500);
        assert_eq!(
            golden_rev.owner_sig_b64,
            "9s/AM/BQFs/N3asYlfNO/bzBApSu/eifF+Bk0yJycnude/7qaf9zAHtJyVqpKVlcaN7PxNT/x6T+gAEn4lIMBQ=="
        );
        golden_rev.verify(&owner_pk).unwrap();
    }

    #[test]
    fn qr_enrollment_envelope_roundtrips_e2e_without_plaintext_exposure() {
        let secret = [0x55u8; 32];
        let pub_key = x25519_public_from_secret(&secret);
        let master = MasterIdentity::generate();
        let env = QrEnrollmentEnvelope::seal(&master.seed_bytes(), &pub_key).unwrap();
        assert_eq!(env.open(&secret).unwrap(), master.seed_bytes());
        assert_eq!(
            env.open(&[0x66u8; 32]),
            Err(AccountError::VaultDecryptFailed)
        );
    }

    #[test]
    fn passkey_bind_and_admin_proofs_verify_canonical_transcripts() {
        let owner = MasterIdentity::generate();
        let other = MasterIdentity::generate();
        let bind_sig = sign_passkey_bind(&owner, "ch-123", "cred-url-1");
        assert!(
            verify_passkey_bind(&owner.public_key_bytes(), "ch-123", "cred-url-1", &bind_sig)
                .is_ok()
        );
        assert_eq!(
            verify_passkey_bind(&other.public_key_bytes(), "ch-123", "cred-url-1", &bind_sig),
            Err(AccountError::InvalidSignature)
        );
        assert_eq!(
            verify_passkey_bind(
                &owner.public_key_bytes(),
                "ch-other",
                "cred-url-1",
                &bind_sig
            ),
            Err(AccountError::InvalidSignature)
        );

        let admin_sig = sign_passkey_admin(&owner, "delete", "cred-url-1", 1_733_280_100);
        assert!(
            verify_passkey_admin(
                &owner.public_key_bytes(),
                "delete",
                "cred-url-1",
                1_733_280_100,
                &admin_sig
            )
            .is_ok()
        );
        assert_eq!(
            verify_passkey_admin(
                &owner.public_key_bytes(),
                "delete",
                "cred-other",
                1_733_280_100,
                &admin_sig
            ),
            Err(AccountError::InvalidSignature)
        );
    }

    // ---- renamed-domain compatibility (builds between the rename and the
    // wire-format freeze) ----

    fn renamed_signed_cert(owner: &MasterIdentity) -> DeviceCertificate {
        let mut cert = DeviceCertificate::sign(
            owner,
            DeviceCertParams {
                cert_version: 1,
                device_id: "renamed-device".into(),
                device_pubkey: DeviceSubkeyVerifyingKey::Ed25519([7u8; 32]),
                host_pubkey_b64: None,
                platform: DevicePlatform::MacOs,
                capabilities: DeviceCapabilities {
                    can_be_controlled: false,
                    can_control: true,
                },
                issued_at_unix: 1_733_280_000,
            },
        );
        // re-sign over the renamed domain, exactly as a build between the
        // rename and the wire-format freeze did
        let transcript = cert.transcript_with_domain(RENAMED_DEVICE_CERT_DOMAIN);
        cert.owner_sig_b64 = STANDARD.encode(owner.sign(&transcript));
        cert
    }

    #[test]
    fn renamed_domain_device_certificate_still_verifies() {
        let owner = MasterIdentity::generate();
        let cert = renamed_signed_cert(&owner);
        assert!(cert.verify(&owner.public_key_bytes()).is_ok());
        // and a forged cert must still be rejected
        let attacker = MasterIdentity::generate();
        assert_eq!(
            cert.verify(&attacker.public_key_bytes()),
            Err(AccountError::OwnerKeyMismatch)
        );
    }

    #[test]
    fn renamed_domain_revocation_event_still_verifies() {
        let owner = MasterIdentity::generate();
        let mut ev = RevocationEvent::sign(&owner, 1, "renamed-device".into(), 1_733_280_000);
        let transcript = ev.transcript_with_domain(RENAMED_REVOKE_EVENT_DOMAIN);
        ev.owner_sig_b64 = STANDARD.encode(owner.sign(&transcript));
        assert!(ev.verify(&owner.public_key_bytes()).is_ok());
        let attacker = MasterIdentity::generate();
        assert!(ev.verify(&attacker.public_key_bytes()).is_err());
    }

    #[test]
    fn renamed_domain_vault_still_opens() {
        let owner = MasterIdentity::generate();
        let seed = owner.seed_bytes();
        let owner_pk = owner.public_key_bytes();
        let cred_id = b"cred-renamed";
        let prf_out = [0x42u8; 32];
        let hkdf_salt = [0x11u8; 32];
        let nonce = [0x22u8; 12];

        // seal exactly as a build between the rename and the freeze did:
        // openuu HKDF info + openuu AAD prefix
        let key =
            derive_vault_key_with_info(RENAMED_VAULT_HKDF_INFO, &prf_out, &hkdf_salt).unwrap();
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let aad = vault_aad_with_prefix(RENAMED_VAULT_AAD_PREFIX, &owner_pk, cred_id);
        let ct = cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: seed.as_slice(),
                    aad: aad.as_slice(),
                },
            )
            .unwrap();
        let vault = EncryptedMasterVault {
            version: 1,
            hkdf_salt_b64: STANDARD.encode(hkdf_salt),
            nonce_b64: STANDARD.encode(nonce),
            ciphertext_b64: STANDARD.encode(ct),
        };

        assert_eq!(vault.open(&owner_pk, cred_id, &prf_out).unwrap(), seed);
        // wrong cred id must still fail on the renamed path
        assert!(vault.open(&owner_pk, b"other-cred", &prf_out).is_err());
    }

    #[test]
    fn renamed_owner_id_is_distinct_and_stable() {
        let owner = MasterIdentity::generate();
        let pk = owner.public_key_bytes();
        let new_id = OwnerId::from_owner_pubkey(&pk);
        let renamed_id = OwnerId::renamed_from_owner_pubkey(&pk);
        assert_ne!(new_id.as_str(), renamed_id.as_str());
        assert_eq!(renamed_id.as_str().len(), 32);
        // deterministic
        assert_eq!(
            renamed_id.as_str(),
            OwnerId::renamed_from_owner_pubkey(&pk).as_str()
        );
    }

    #[test]
    fn renamed_domain_passkey_proofs_still_verify() {
        let owner = MasterIdentity::generate();
        let other = MasterIdentity::generate();
        // Sign over the renamed domains exactly as a build between the rename
        // and the freeze did.
        let bind_t =
            passkey_bind_transcript_with_domain(RENAMED_PASSKEY_BIND_DOMAIN, "ch-1", "cred-1");
        let bind_sig = owner.sign(&bind_t);
        assert!(
            verify_passkey_bind(&owner.public_key_bytes(), "ch-1", "cred-1", &bind_sig).is_ok()
        );
        assert!(
            verify_passkey_bind(&other.public_key_bytes(), "ch-1", "cred-1", &bind_sig).is_err()
        );

        let admin_t = passkey_admin_transcript_with_domain(
            RENAMED_PASSKEY_ADMIN_DOMAIN,
            "delete",
            "cred-1",
            1_733_280_100,
        );
        let admin_sig = owner.sign(&admin_t);
        assert!(
            verify_passkey_admin(
                &owner.public_key_bytes(),
                "delete",
                "cred-1",
                1_733_280_100,
                &admin_sig
            )
            .is_ok()
        );
        assert!(
            verify_passkey_admin(
                &owner.public_key_bytes(),
                "delete",
                "cred-2",
                1_733_280_100,
                &admin_sig
            )
            .is_err()
        );
    }

    #[test]
    fn renamed_domain_qr_envelope_still_opens() {
        let secret = [0x55u8; 32];
        let pub_key = x25519_public_from_secret(&secret);
        let master = MasterIdentity::generate();
        let seed = master.seed_bytes();

        // Seal exactly as a build between the rename and the freeze did:
        // openuu HKDF info.
        let mut eph_secret_bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut eph_secret_bytes);
        let eph_secret = X25519StaticSecret::from(eph_secret_bytes);
        let eph_pub = X25519PublicKey::from(&eph_secret);
        let peer_pub = X25519PublicKey::from(pub_key);
        let shared = eph_secret.diffie_hellman(&peer_pub);
        let hk = Hkdf::<Sha256>::new(Some(eph_pub.as_bytes()), shared.as_bytes());
        let mut key = [0u8; 32];
        hk.expand(RENAMED_QR_ENROLL_HKDF_INFO, &mut key).unwrap();
        let nonce = [0x33u8; 12];
        let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
        let ct = cipher
            .encrypt(
                (&nonce).into(),
                Payload {
                    msg: seed.as_slice(),
                    aad: pub_key.as_slice(),
                },
            )
            .unwrap();
        let env = QrEnrollmentEnvelope {
            version: 1,
            sender_x25519_pub_b64: STANDARD.encode(eph_pub.as_bytes()),
            nonce_b64: STANDARD.encode(nonce),
            ciphertext_b64: STANDARD.encode(ct),
        };
        assert_eq!(env.open(&secret).unwrap(), seed);
        // Wrong secret must still fail on either domain.
        assert!(env.open(&[0x66u8; 32]).is_err());
    }
}
