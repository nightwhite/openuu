use std::io::Cursor;

use anyhow::{Context as _, Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ciborium::Value as CborValue;
use ed25519_dalek::{Signature as EdSignature, Verifier as _, VerifyingKey as EdVerifyingKey};
use p256::EncodedPoint;
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Value as JsonValue, json};
use sha2::{Digest as _, Sha256};

/// Current Apple bundle id suffix (the TeamID is deployment-specific).
const APPLE_BUNDLE_ID: &str = ".dev.openuu.app";
/// Pre-rename Apple bundle id suffix, kept so retained app ids can be mapped.
const LEGACY_APPLE_BUNDLE_ID: &str = ".dev.rsdesk.app";
/// Current Android application id.
const ANDROID_PACKAGE_NAME: &str = "dev.openuu.app";
/// Pre-rename Android application id (the default when none is configured).
const LEGACY_ANDROID_PACKAGE_NAME: &str = "dev.rsdesk.app";

#[derive(Debug, Clone, Default)]
pub struct WebAuthnConfig {
    pub rp_id: Option<String>,
    pub rp_origins: Vec<String>,
    pub apple_app_ids: Vec<String>,
    pub android_package_name: String,
    pub android_cert_sha256: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedRegistration {
    pub cred_id: Vec<u8>,
    pub public_key_cose: Vec<u8>,
    pub sign_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerifiedAssertion {
    pub cred_id: Vec<u8>,
    pub sign_count: u32,
}

#[derive(Debug, Deserialize)]
struct ClientDataJson {
    #[serde(rename = "type")]
    kind: String,
    challenge: String,
    origin: String,
}

#[derive(Debug, Clone)]
pub struct WebAuthnVerifier {
    config: WebAuthnConfig,
}

pub fn decode_b64_flexible(raw: &str) -> Result<Vec<u8>> {
    let trimmed = raw.trim();
    URL_SAFE_NO_PAD
        .decode(trimmed)
        .or_else(|_| STANDARD.decode(trimmed))
        .map_err(|_| anyhow::anyhow!("invalid base64/base64url input"))
}

fn cbor_map_get(entries: &[(CborValue, CborValue)], key_int: i128) -> Option<&CborValue> {
    for (k, v) in entries {
        if let CborValue::Integer(i) = k
            && i128::from(*i) == key_int
        {
            return Some(v);
        }
    }
    None
}

fn cbor_map_get_text<'a>(
    entries: &'a [(CborValue, CborValue)],
    key: &str,
) -> Option<&'a CborValue> {
    for (k, v) in entries {
        if let CborValue::Text(s) = k
            && s == key
        {
            return Some(v);
        }
    }
    None
}

fn cbor_as_i128(val: &CborValue) -> Option<i128> {
    match val {
        CborValue::Integer(i) => Some(i128::from(*i)),
        _ => None,
    }
}

fn cbor_as_bytes(val: &CborValue) -> Option<&[u8]> {
    match val {
        CborValue::Bytes(b) => Some(b.as_slice()),
        _ => None,
    }
}

fn verify_cose_signature(
    cose_key_bytes: &[u8],
    signed_data: &[u8],
    sig_bytes: &[u8],
) -> Result<()> {
    let val: CborValue = ciborium::from_reader(Cursor::new(cose_key_bytes))
        .context("failed to decode COSE public key CBOR")?;
    let CborValue::Map(entries) = val else {
        bail!("COSE public key must be a CBOR map");
    };
    let kty = cbor_map_get(&entries, 1)
        .and_then(cbor_as_i128)
        .context("missing COSE kty")?;
    let alg = cbor_map_get(&entries, 3)
        .and_then(cbor_as_i128)
        .context("missing COSE alg")?;

    match (kty, alg) {
        // EC2 / ES256 (P-256)
        (2, -7) => {
            let crv = cbor_map_get(&entries, -1)
                .and_then(cbor_as_i128)
                .context("missing COSE crv")?;
            if crv != 1 {
                bail!("unsupported EC2 curve {crv}");
            }
            let x = cbor_map_get(&entries, -2)
                .and_then(cbor_as_bytes)
                .context("missing COSE x")?;
            let y = cbor_map_get(&entries, -3)
                .and_then(cbor_as_bytes)
                .context("missing COSE y")?;
            if x.len() != 32 || y.len() != 32 {
                bail!("invalid P-256 coordinate length");
            }
            let mut uncompressed = [0u8; 65];
            uncompressed[0] = 0x04;
            uncompressed[1..33].copy_from_slice(x);
            uncompressed[33..65].copy_from_slice(y);
            let point = EncodedPoint::from_bytes(uncompressed)
                .map_err(|_| anyhow::anyhow!("invalid P-256 point"))?;
            let vk = P256VerifyingKey::from_encoded_point(&point)
                .map_err(|_| anyhow::anyhow!("invalid P-256 verifying key"))?;
            let sig = P256Signature::from_der(sig_bytes)
                .or_else(|_| P256Signature::from_slice(sig_bytes))
                .map_err(|_| anyhow::anyhow!("invalid ES256 signature bytes"))?;
            vk.verify(signed_data, &sig)
                .map_err(|_| anyhow::anyhow!("ES256 signature verification failed"))?;
            Ok(())
        }
        // OKP / EdDSA (Ed25519)
        (1, -8) => {
            let crv = cbor_map_get(&entries, -1)
                .and_then(cbor_as_i128)
                .context("missing COSE crv")?;
            if crv != 6 {
                bail!("unsupported OKP curve {crv}");
            }
            let x = cbor_map_get(&entries, -2)
                .and_then(cbor_as_bytes)
                .context("missing COSE x")?;
            let key_arr: [u8; 32] = x
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid Ed25519 key length"))?;
            let vk = EdVerifyingKey::from_bytes(&key_arr)
                .map_err(|_| anyhow::anyhow!("invalid Ed25519 verifying key"))?;
            let sig_arr: [u8; 64] = sig_bytes
                .try_into()
                .map_err(|_| anyhow::anyhow!("invalid Ed25519 signature length"))?;
            let sig = EdSignature::from_bytes(&sig_arr);
            vk.verify(signed_data, &sig)
                .map_err(|_| anyhow::anyhow!("EdDSA signature verification failed"))?;
            Ok(())
        }
        _ => bail!("unsupported COSE key type/alg: kty={kty}, alg={alg}"),
    }
}

impl WebAuthnVerifier {
    pub fn new(config: WebAuthnConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &WebAuthnConfig {
        &self.config
    }

    pub fn is_enabled(&self) -> bool {
        self.config
            .rp_id
            .as_deref()
            .is_some_and(|id| !id.trim().is_empty())
    }

    pub fn rp_id(&self) -> Result<&str> {
        self.config
            .rp_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("passkey_not_configured"))
    }

    fn allowed_origins(&self, rp_id: &str) -> Vec<String> {
        let mut origins = if !self.config.rp_origins.is_empty() {
            self.config.rp_origins.clone()
        } else {
            vec![format!("https://{rp_id}")]
        };
        for fp in &self.config.android_cert_sha256 {
            if let Some(android_origin) = android_apk_key_hash_origin(fp)
                && !origins.iter().any(|o| o == &android_origin)
            {
                origins.push(android_origin);
            }
        }
        origins
    }

    pub fn build_aasa_json(&self) -> JsonValue {
        // Native passkey association must cover BOTH the pre-rename and the
        // rebranded app for the whole coexistence period, no matter which
        // spelling the deployment configures: a retained legacy id must yield
        // its rebranded twin, and a new-style id must keep the legacy one
        // associated for not-yet-upgraded clients. The TeamID is
        // deployment-specific, so the twin is derived rather than hardcoded.
        let mut apps: Vec<String> = Vec::new();
        for id in &self.config.apple_app_ids {
            let id = id.trim();
            if id.is_empty() {
                continue;
            }
            if !apps.iter().any(|a| a == id) {
                apps.push(id.to_string());
            }
            let twin = id
                .strip_suffix(LEGACY_APPLE_BUNDLE_ID)
                .filter(|team| !team.is_empty())
                .map(|team| format!("{team}{APPLE_BUNDLE_ID}"))
                .or_else(|| {
                    id.strip_suffix(APPLE_BUNDLE_ID)
                        .filter(|team| !team.is_empty())
                        .map(|team| format!("{team}{LEGACY_APPLE_BUNDLE_ID}"))
                });
            if let Some(twin) = twin
                && !apps.contains(&twin)
            {
                apps.push(twin);
            }
        }
        json!({
            "webcredentials": {
                "apps": apps,
            }
        })
    }

    pub fn build_assetlinks_json(&self) -> JsonValue {
        let configured = self.config.android_package_name.trim();
        // Same aliasing rule as the AASA: the known pair of package names is
        // always advertised together — whichever one is configured, or both
        // when unconfigured (the pre-rename default used to be the legacy
        // package, so unconfigured deployments must keep it).
        let mut packages: Vec<String> = Vec::new();
        let push = |packages: &mut Vec<String>, p: &str| {
            if !packages.iter().any(|x| x == p) {
                packages.push(p.to_string());
            }
        };
        if configured.is_empty() {
            push(&mut packages, LEGACY_ANDROID_PACKAGE_NAME);
        } else {
            push(&mut packages, configured);
            if configured == ANDROID_PACKAGE_NAME {
                push(&mut packages, LEGACY_ANDROID_PACKAGE_NAME);
            }
        }
        if !packages.iter().any(|p| p == ANDROID_PACKAGE_NAME) {
            packages.push(ANDROID_PACKAGE_NAME.to_string());
        }
        let relations = json!([
            "delegate_permission/common.get_login_creds",
            "delegate_permission/common.handle_all_urls"
        ]);
        let entries: Vec<JsonValue> = packages
            .iter()
            .map(|pkg| {
                json!({
                    "relation": relations,
                    "target": {
                        "namespace": "android_app",
                        "package_name": pkg,
                        "sha256_cert_fingerprints": self.config.android_cert_sha256,
                    }
                })
            })
            .collect();
        JsonValue::Array(entries)
    }

    fn verify_client_data(
        &self,
        rp_id: &str,
        client_data_bytes: &[u8],
        expected_type: &str,
        expected_challenge_b64url: &str,
    ) -> Result<[u8; 32]> {
        let parsed: ClientDataJson =
            serde_json::from_slice(client_data_bytes).context("invalid WebAuthn clientDataJSON")?;
        if parsed.kind != expected_type {
            bail!(
                "unexpected WebAuthn clientData.type: got {}, expected {expected_type}",
                parsed.kind
            );
        }
        if parsed.challenge != expected_challenge_b64url {
            bail!("WebAuthn challenge mismatch");
        }
        let origins = self.allowed_origins(rp_id);
        if !origins.iter().any(|o| o == &parsed.origin) {
            bail!("WebAuthn origin '{}' not in allowed origins", parsed.origin);
        }
        Ok(Sha256::digest(client_data_bytes).into())
    }

    fn verify_auth_data_header(&self, rp_id: &str, auth_data: &[u8]) -> Result<(u8, u32)> {
        if auth_data.len() < 37 {
            bail!(
                "WebAuthn authenticatorData too short ({} bytes)",
                auth_data.len()
            );
        }
        let expected_rp_hash: [u8; 32] = Sha256::digest(rp_id.as_bytes()).into();
        if auth_data[0..32] != expected_rp_hash {
            bail!("WebAuthn rpIdHash mismatch");
        }
        let flags = auth_data[32];
        if (flags & 0x01) == 0 {
            bail!("WebAuthn User Present (UP) flag not set");
        }
        if (flags & 0x04) == 0 {
            bail!("WebAuthn User Verified (UV) flag not set");
        }
        let sign_count =
            u32::from_be_bytes([auth_data[33], auth_data[34], auth_data[35], auth_data[36]]);
        Ok((flags, sign_count))
    }

    pub fn verify_registration(
        &self,
        expected_challenge_b64url: &str,
        client_data_json_bytes: &[u8],
        attestation_object_bytes: &[u8],
    ) -> Result<VerifiedRegistration> {
        let rp_id = self.rp_id()?;
        let _ = self.verify_client_data(
            rp_id,
            client_data_json_bytes,
            "webauthn.create",
            expected_challenge_b64url,
        )?;
        let att_val: CborValue = ciborium::from_reader(Cursor::new(attestation_object_bytes))
            .context("invalid attestationObject CBOR")?;
        let CborValue::Map(entries) = att_val else {
            bail!("attestationObject must be a CBOR map");
        };
        let auth_data = cbor_map_get_text(&entries, "authData")
            .and_then(cbor_as_bytes)
            .context("missing authData in attestationObject")?;

        let (flags, sign_count) = self.verify_auth_data_header(rp_id, auth_data)?;
        if (flags & 0x40) == 0 {
            bail!("WebAuthn Attested Credential Data (AT) flag not set");
        }
        if auth_data.len() < 55 {
            bail!("attestedCredentialData truncated");
        }
        let cred_id_len = u16::from_be_bytes([auth_data[53], auth_data[54]]) as usize;
        let cred_end = 55 + cred_id_len;
        if auth_data.len() <= cred_end {
            bail!("credentialPublicKey missing after credentialId");
        }
        let cred_id = auth_data[55..cred_end].to_vec();
        let mut cursor = Cursor::new(&auth_data[cred_end..]);
        let cose_val: CborValue =
            ciborium::from_reader(&mut cursor).context("invalid credentialPublicKey CBOR")?;
        let cose_len = cursor.position() as usize;
        let public_key_cose = auth_data[cred_end..cred_end + cose_len].to_vec();

        // Validate supported COSE structure upfront.
        let CborValue::Map(cose_entries) = cose_val else {
            bail!("credentialPublicKey must be a CBOR map");
        };
        let kty = cbor_map_get(&cose_entries, 1).and_then(cbor_as_i128);
        let alg = cbor_map_get(&cose_entries, 3).and_then(cbor_as_i128);
        if !matches!((kty, alg), (Some(2), Some(-7)) | (Some(1), Some(-8))) {
            bail!("unsupported COSE credential algorithm (kty={kty:?}, alg={alg:?})");
        }

        Ok(VerifiedRegistration {
            cred_id,
            public_key_cose,
            sign_count,
        })
    }

    pub fn verify_assertion(&self, input: AssertionVerifyInput<'_>) -> Result<VerifiedAssertion> {
        let rp_id = self.rp_id()?;
        let client_hash = self.verify_client_data(
            rp_id,
            input.client_data_json_bytes,
            "webauthn.get",
            input.expected_challenge_b64url,
        )?;
        let (_flags, sign_count) =
            self.verify_auth_data_header(rp_id, input.authenticator_data_bytes)?;
        if input.stored_sign_count > 0 && sign_count > 0 && sign_count <= input.stored_sign_count {
            bail!("WebAuthn signCount did not advance (possible cloned authenticator)");
        }

        let mut signed_data = Vec::with_capacity(input.authenticator_data_bytes.len() + 32);
        signed_data.extend_from_slice(input.authenticator_data_bytes);
        signed_data.extend_from_slice(&client_hash);
        verify_cose_signature(
            input.stored_cose_pubkey,
            &signed_data,
            input.signature_bytes,
        )?;

        Ok(VerifiedAssertion {
            cred_id: input.cred_id.to_vec(),
            sign_count,
        })
    }
}

pub struct AssertionVerifyInput<'a> {
    pub expected_challenge_b64url: &'a str,
    pub cred_id: &'a [u8],
    pub stored_cose_pubkey: &'a [u8],
    pub stored_sign_count: u32,
    pub client_data_json_bytes: &'a [u8],
    pub authenticator_data_bytes: &'a [u8],
    pub signature_bytes: &'a [u8],
}

pub fn android_apk_key_hash_origin(cert_sha256: &str) -> Option<String> {
    let hex: String = cert_sha256
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect();
    if hex.len() != 64 {
        return None;
    }
    let mut bytes = [0u8; 32];
    let (chunks, rem) = hex.as_bytes().as_chunks::<2>();
    if !rem.is_empty() {
        return None;
    }
    for (i, chunk) in chunks.iter().enumerate() {
        let s = std::str::from_utf8(chunk).ok()?;
        bytes[i] = u8::from_str_radix(s, 16).ok()?;
    }
    Some(format!(
        "android:apk-key-hash:{}",
        URL_SAFE_NO_PAD.encode(bytes)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey as P256SigningKey;
    use p256::ecdsa::signature::Signer as _;

    fn build_es256_cose_key(sk: &P256SigningKey) -> Vec<u8> {
        let ep = sk.verifying_key().to_encoded_point(false);
        let x = ep.x().unwrap()[..].to_vec();
        let y = ep.y().unwrap()[..].to_vec();
        let map = CborValue::Map(vec![
            (CborValue::Integer(1.into()), CborValue::Integer(2.into())),
            (
                CborValue::Integer(3.into()),
                CborValue::Integer((-7).into()),
            ),
            (
                CborValue::Integer((-1).into()),
                CborValue::Integer(1.into()),
            ),
            (CborValue::Integer((-2).into()), CborValue::Bytes(x)),
            (CborValue::Integer((-3).into()), CborValue::Bytes(y)),
        ]);
        let mut out = Vec::new();
        ciborium::into_writer(&map, &mut out).unwrap();
        out
    }

    fn build_attestation_object_with_flags(
        rp_id: &str,
        cred_id: &[u8],
        cose_key: &[u8],
        flags: u8,
    ) -> Vec<u8> {
        let mut auth_data = Vec::new();
        auth_data.extend_from_slice(&Sha256::digest(rp_id.as_bytes()));
        auth_data.push(flags);
        auth_data.extend_from_slice(&1u32.to_be_bytes());
        auth_data.extend_from_slice(&[0u8; 16]); // aaguid
        auth_data.extend_from_slice(&(cred_id.len() as u16).to_be_bytes());
        auth_data.extend_from_slice(cred_id);
        auth_data.extend_from_slice(cose_key);

        let att = CborValue::Map(vec![
            (
                CborValue::Text("fmt".into()),
                CborValue::Text("none".into()),
            ),
            (
                CborValue::Text("authData".into()),
                CborValue::Bytes(auth_data),
            ),
            (CborValue::Text("attStmt".into()), CborValue::Map(vec![])),
        ]);
        let mut out = Vec::new();
        ciborium::into_writer(&att, &mut out).unwrap();
        out
    }

    fn build_attestation_object(rp_id: &str, cred_id: &[u8], cose_key: &[u8]) -> Vec<u8> {
        build_attestation_object_with_flags(rp_id, cred_id, cose_key, 0x45) // UP | UV | AT
    }

    #[test]
    fn webauthn_verifier_validates_es256_registration_and_assertion_and_renders_well_known() {
        let cfg = WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            rp_origins: vec!["https://openuu.example.com".into()],
            apple_app_ids: vec!["TEAM123456.dev.openuu.app".into()],
            android_package_name: "dev.openuu.app".into(),
            android_cert_sha256: vec!["AA:BB:CC".into()],
        };
        let verifier = WebAuthnVerifier::new(cfg);
        assert!(verifier.is_enabled());
        let aasa = verifier.build_aasa_json();
        assert_eq!(
            aasa["webcredentials"]["apps"][0],
            "TEAM123456.dev.openuu.app"
        );
        let links = verifier.build_assetlinks_json();
        assert_eq!(
            links[0]["relation"][0],
            "delegate_permission/common.get_login_creds"
        );

        let sk = P256SigningKey::random(&mut rand::rngs::OsRng);
        let cose = build_es256_cose_key(&sk);
        let cred_id = b"cred-es256-001";
        let reg_challenge = "reg-challenge-b64url";
        let reg_cdj = serde_json::to_vec(&json!({
            "type": "webauthn.create",
            "challenge": reg_challenge,
            "origin": "https://openuu.example.com"
        }))
        .unwrap();
        let att_obj = build_attestation_object("openuu.example.com", cred_id, &cose);
        let verified_reg = verifier
            .verify_registration(reg_challenge, &reg_cdj, &att_obj)
            .unwrap();
        assert_eq!(verified_reg.cred_id, cred_id);
        assert_eq!(verified_reg.sign_count, 1);

        // Wrong RP ID hash must fail
        let bad_att = build_attestation_object("evil.example.com", cred_id, &cose);
        assert!(
            verifier
                .verify_registration(reg_challenge, &reg_cdj, &bad_att)
                .is_err()
        );

        // Assertion verification
        let login_challenge = "login-challenge-b64url";
        let login_cdj = serde_json::to_vec(&json!({
            "type": "webauthn.get",
            "challenge": login_challenge,
            "origin": "https://openuu.example.com"
        }))
        .unwrap();
        let mut auth_data = Vec::new();
        auth_data.extend_from_slice(&Sha256::digest(b"openuu.example.com"));
        auth_data.push(0x05); // UP | UV
        auth_data.extend_from_slice(&2u32.to_be_bytes());
        let mut to_sign = auth_data.clone();
        to_sign.extend_from_slice(&Sha256::digest(&login_cdj));
        let sig: P256Signature = sk.sign(&to_sign);

        let verified_login = verifier
            .verify_assertion(AssertionVerifyInput {
                expected_challenge_b64url: login_challenge,
                cred_id,
                stored_cose_pubkey: &verified_reg.public_key_cose,
                stored_sign_count: verified_reg.sign_count,
                client_data_json_bytes: &login_cdj,
                authenticator_data_bytes: &auth_data,
                signature_bytes: sig.to_der().as_bytes(),
            })
            .unwrap();
        assert_eq!(verified_login.sign_count, 2);

        // Tampered signature must fail
        let mut bad_sig = sig.to_der().as_bytes().to_vec();
        bad_sig[0] ^= 0xFF;
        assert!(
            verifier
                .verify_assertion(AssertionVerifyInput {
                    expected_challenge_b64url: login_challenge,
                    cred_id,
                    stored_cose_pubkey: &verified_reg.public_key_cose,
                    stored_sign_count: verified_reg.sign_count,
                    client_data_json_bytes: &login_cdj,
                    authenticator_data_bytes: &auth_data,
                    signature_bytes: &bad_sig,
                })
                .is_err()
        );
    }

    #[test]
    fn aasa_and_assetlinks_also_advertise_the_rebranded_app() {
        // A deployment whose configuration still carries the pre-rename ids
        // must still associate the rebranded app.
        let cfg = WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            rp_origins: vec!["https://openuu.example.com".into()],
            apple_app_ids: vec!["TEAM123456.dev.rsdesk.app".into()],
            android_package_name: "dev.rsdesk.app".into(),
            android_cert_sha256: vec!["AA:BB:CC".into()],
        };
        let verifier = WebAuthnVerifier::new(cfg);
        let aasa = verifier.build_aasa_json();
        let apps = aasa["webcredentials"]["apps"].as_array().unwrap();
        assert!(
            apps.iter().any(|a| a == "TEAM123456.dev.rsdesk.app"),
            "the retained pre-rename app id must stay advertised: {apps:?}"
        );
        assert!(
            apps.iter().any(|a| a == "TEAM123456.dev.openuu.app"),
            "the rebranded app id must be advertised too: {apps:?}"
        );
        let links = verifier.build_assetlinks_json();
        let packages: Vec<&str> = links
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["target"]["package_name"].as_str())
            .collect();
        assert!(packages.contains(&"dev.rsdesk.app"), "{packages:?}");
        assert!(packages.contains(&"dev.openuu.app"), "{packages:?}");
    }

    #[test]
    fn aasa_and_assetlinks_advertise_both_spellings_in_both_directions() {
        // New-style configuration must keep the pre-rename ids associated for
        // not-yet-upgraded clients, and an unconfigured Android package (the
        // pre-rename default) must yield both spellings as well.
        let cfg = WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            rp_origins: vec!["https://openuu.example.com".into()],
            apple_app_ids: vec!["TEAM123456.dev.openuu.app".into()],
            android_package_name: "dev.openuu.app".into(),
            android_cert_sha256: vec!["AA:BB:CC".into()],
        };
        let verifier = WebAuthnVerifier::new(cfg);
        let aasa = verifier.build_aasa_json();
        let apps = aasa["webcredentials"]["apps"].as_array().unwrap();
        assert!(
            apps.iter().any(|a| a == "TEAM123456.dev.openuu.app"),
            "the configured new id must be advertised: {apps:?}"
        );
        assert!(
            apps.iter().any(|a| a == "TEAM123456.dev.rsdesk.app"),
            "the legacy twin must be advertised too: {apps:?}"
        );
        let links = verifier.build_assetlinks_json();
        let packages: Vec<&str> = links
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["target"]["package_name"].as_str())
            .collect();
        assert!(packages.contains(&"dev.openuu.app"), "{packages:?}");
        assert!(packages.contains(&"dev.rsdesk.app"), "{packages:?}");

        let unconfigured = WebAuthnVerifier::new(WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            android_package_name: String::new(),
            ..WebAuthnConfig::default()
        });
        let links = unconfigured.build_assetlinks_json();
        let packages: Vec<&str> = links
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|e| e["target"]["package_name"].as_str())
            .collect();
        assert!(
            packages.contains(&"dev.rsdesk.app"),
            "unconfigured must keep the pre-rename default associated: {packages:?}"
        );
        assert!(packages.contains(&"dev.openuu.app"), "{packages:?}");
    }

    #[test]
    fn webauthn_verifier_requires_user_verified_flag_for_registration_and_assertion() {
        let cfg = WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            rp_origins: vec!["https://openuu.example.com".into()],
            apple_app_ids: vec![],
            android_package_name: "dev.openuu.app".into(),
            android_cert_sha256: vec![],
        };
        let verifier = WebAuthnVerifier::new(cfg);
        let sk = P256SigningKey::random(&mut rand::rngs::OsRng);
        let cose = build_es256_cose_key(&sk);
        let cred_id = b"cred-uv-check";
        let reg_challenge = "uv-reg-challenge";
        let reg_cdj = serde_json::to_vec(&json!({
            "type": "webauthn.create",
            "challenge": reg_challenge,
            "origin": "https://openuu.example.com"
        }))
        .unwrap();

        // UP | AT without UV (0x41) MUST fail
        let no_uv_att =
            build_attestation_object_with_flags("openuu.example.com", cred_id, &cose, 0x41);
        let reg_err = verifier
            .verify_registration(reg_challenge, &reg_cdj, &no_uv_att)
            .unwrap_err()
            .to_string();
        assert!(
            reg_err.contains("User Verified"),
            "expected User Verified error, got: {reg_err}"
        );

        // With UV (0x45) succeeds
        let ok_att =
            build_attestation_object_with_flags("openuu.example.com", cred_id, &cose, 0x45);
        let verified_reg = verifier
            .verify_registration(reg_challenge, &reg_cdj, &ok_att)
            .unwrap();

        // Assertion with UP only (0x01) without UV MUST fail
        let login_challenge = "uv-login-challenge";
        let login_cdj = serde_json::to_vec(&json!({
            "type": "webauthn.get",
            "challenge": login_challenge,
            "origin": "https://openuu.example.com"
        }))
        .unwrap();
        let mut no_uv_auth = Vec::new();
        no_uv_auth.extend_from_slice(&Sha256::digest(b"openuu.example.com"));
        no_uv_auth.push(0x01); // UP only, NO UV
        no_uv_auth.extend_from_slice(&2u32.to_be_bytes());
        let mut to_sign = no_uv_auth.clone();
        to_sign.extend_from_slice(&Sha256::digest(&login_cdj));
        let sig: P256Signature = sk.sign(&to_sign);
        let assert_err = verifier
            .verify_assertion(AssertionVerifyInput {
                expected_challenge_b64url: login_challenge,
                cred_id,
                stored_cose_pubkey: &verified_reg.public_key_cose,
                stored_sign_count: verified_reg.sign_count,
                client_data_json_bytes: &login_cdj,
                authenticator_data_bytes: &no_uv_auth,
                signature_bytes: sig.to_der().as_bytes(),
            })
            .unwrap_err()
            .to_string();
        assert!(
            assert_err.contains("User Verified"),
            "expected User Verified assertion error, got: {assert_err}"
        );
    }

    #[test]
    fn webauthn_verifier_derives_and_accepts_android_apk_key_hash_origin() {
        let cert_fp = "00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF";
        let derived = android_apk_key_hash_origin(cert_fp).expect("valid SHA-256 fingerprint");
        let expected_bytes: Vec<u8> = (0u8..16).map(|n| (n << 4) | n).cycle().take(32).collect();
        assert_eq!(
            derived,
            format!(
                "android:apk-key-hash:{}",
                URL_SAFE_NO_PAD.encode(&expected_bytes)
            )
        );
        assert!(android_apk_key_hash_origin("not-a-sha256").is_none());

        let cfg = WebAuthnConfig {
            rp_id: Some("openuu.example.com".into()),
            rp_origins: vec!["https://openuu.example.com".into()],
            apple_app_ids: vec![],
            android_package_name: "dev.openuu.app".into(),
            android_cert_sha256: vec![cert_fp.into()],
        };
        let verifier = WebAuthnVerifier::new(cfg);
        let sk = P256SigningKey::random(&mut rand::rngs::OsRng);
        let cose = build_es256_cose_key(&sk);
        let cred_id = b"cred-android-origin";
        let reg_challenge = "android-reg-challenge";
        let reg_cdj = serde_json::to_vec(&json!({
            "type": "webauthn.create",
            "challenge": reg_challenge,
            "origin": derived,
        }))
        .unwrap();
        let att = build_attestation_object_with_flags("openuu.example.com", cred_id, &cose, 0x45);
        let verified_reg = verifier
            .verify_registration(reg_challenge, &reg_cdj, &att)
            .expect("derived Android origin must be accepted");

        // A different Android signing cert origin must still be rejected
        let wrong_cdj = serde_json::to_vec(&json!({
            "type": "webauthn.create",
            "challenge": reg_challenge,
            "origin": format!("android:apk-key-hash:{}", URL_SAFE_NO_PAD.encode([0xFFu8; 32])),
        }))
        .unwrap();
        assert!(
            verifier
                .verify_registration(reg_challenge, &wrong_cdj, &att)
                .is_err()
        );
        assert_eq!(verified_reg.cred_id, cred_id);
    }
}
