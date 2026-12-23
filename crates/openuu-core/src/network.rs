//! Identity and wire messages of the trusted-device network.
//!
//! Pairing already taught both sides a long-lived public key. A [`DeviceCard`]
//! ties those keys to the device's WireGuard key, so two devices can recognise
//! each other without trusting the server that introduces them.

use std::net::Ipv4Addr;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use ed25519_dalek::{Signature as EdSignature, VerifyingKey};
use hkdf::Hkdf;
use p256::ecdsa::signature::Verifier as _;
use p256::ecdsa::{Signature as P256Signature, VerifyingKey as P256VerifyingKey};
use p256::pkcs8::DecodePublicKey as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use x25519_dalek::{PublicKey as X25519PublicKey, StaticSecret as X25519StaticSecret};

use crate::protocol::DevicePlatform;

/// Path of the introduction and relay endpoint on a private service.
pub const NETWORK_PATH: &str = "/v1/network";
/// Every device name on the network ends with this. `.internal` is reserved
/// for private use, so it can never collide with a public domain.
pub const NETWORK_DOMAIN: &str = "openuu.internal";
/// Most devices one device can allow.
pub const MAX_ROSTER: usize = 128;

const CARD_DOMAIN: &[u8] = b"openuu-network-card-v1\0";
const PROOF_DOMAIN: &[u8] = b"openuu-network-proof-v1\0";
const PEER_ID_DOMAIN: &[u8] = b"openuu-network-peer-v1\0";
const ADDRESS_DOMAIN: &[u8] = b"openuu-network-address-v1\0";
const TRANSPORT_INFO: &[u8] = b"openuu-network-transport-v1";

const MAX_IDENTITIES: usize = 4;
const MAX_KEY_BYTES: usize = 128;
const MAX_NAME_CHARS: usize = 64;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum NetworkError {
    #[error("device card is malformed")]
    MalformedCard,
    #[error("device card has an invalid signature")]
    InvalidSignature,
}

/// WireGuard private key of a device, derived from its host identity seed.
///
/// The derivation is separate from the Ed25519 key expansion, so neither key
/// reveals the other and no second key file has to be protected.
pub fn transport_secret(host_seed: &[u8; 32]) -> [u8; 32] {
    let mut secret = [0u8; 32];
    Hkdf::<Sha256>::new(None, host_seed)
        .expand(TRANSPORT_INFO, &mut secret)
        .expect("32 bytes is a valid HKDF length");
    secret
}

pub fn transport_public(secret: &[u8; 32]) -> [u8; 32] {
    X25519PublicKey::from(&X25519StaticSecret::from(*secret)).to_bytes()
}

/// Stable public name of one identity key.
///
/// `key` is a raw 32-byte Ed25519 key or a P-256 key in SPKI DER form, exactly
/// as pairing stores it.
pub fn peer_id(key: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(
        Sha256::new()
            .chain_update(PEER_ID_DOMAIN)
            .chain_update(key)
            .finalize(),
    )
}

/// One identity key of a device with its signature over the whole card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardIdentity {
    pub key: String,
    pub signature: String,
}

/// What a device tells its peers about itself. Untrusted until [`verify`]
/// succeeds.
///
/// [`verify`]: DeviceCard::verify
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceCard {
    pub name: String,
    pub platform: DevicePlatform,
    pub transport_key: String,
    pub identities: Vec<CardIdentity>,
}

/// A card on which every listed identity key has signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCard {
    card: DeviceCard,
    transport_key: [u8; 32],
    keys: Vec<Vec<u8>>,
}

/// Signs with one identity key of this device.
pub type IdentitySigner<'a> = (Vec<u8>, &'a dyn Fn(&[u8]) -> Vec<u8>);

fn card_transcript(
    name: &str,
    platform: DevicePlatform,
    transport_key: &[u8; 32],
    keys: &[Vec<u8>],
) -> Vec<u8> {
    let platform = serde_json::to_string(&platform).expect("platform is a plain enum");
    let mut out = CARD_DOMAIN.to_vec();
    let mut field = |bytes: &[u8]| {
        out.extend_from_slice(&(bytes.len() as u32).to_be_bytes());
        out.extend_from_slice(bytes);
    };
    field(name.as_bytes());
    field(platform.as_bytes());
    field(transport_key);
    // Each key signs the complete list. A device therefore cannot claim a key
    // it does not hold, and nobody can add a key to someone else's card.
    for key in keys {
        field(key);
    }
    out
}

/// What each identity key signs to prove that this connection holds it.
///
/// The proof names the service it was made for. Another service this device
/// uses can therefore not pass it on and appear there as this device.
pub fn proof_transcript(service_key: &str, nonce: &[u8; 32], transport_key: &[u8; 32]) -> Vec<u8> {
    let service = Sha256::digest(service_key);
    [PROOF_DOMAIN, &service, nonce, transport_key].concat()
}

/// Check a signature made by an identity key in its stored form.
pub fn verify_identity(key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    if let Ok(raw) = <[u8; 32]>::try_from(key) {
        // Strict verification also refuses small-order keys, for which anyone
        // can produce a valid signature.
        return match (
            VerifyingKey::from_bytes(&raw),
            EdSignature::from_slice(signature),
        ) {
            (Ok(key), Ok(signature)) => key.verify_strict(message, &signature).is_ok(),
            _ => false,
        };
    }
    let Ok(key) = P256VerifyingKey::from_public_key_der(key) else {
        return false;
    };
    P256Signature::from_der(signature)
        .or_else(|_| P256Signature::from_slice(signature))
        .is_ok_and(|signature| key.verify(message, &signature).is_ok())
}

impl DeviceCard {
    /// Create this device's card. The first identity determines its address.
    pub fn issue(
        name: &str,
        platform: DevicePlatform,
        transport_key: [u8; 32],
        identities: &[IdentitySigner<'_>],
    ) -> Self {
        let name: String = name
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_NAME_CHARS)
            .collect();
        let keys: Vec<Vec<u8>> = identities.iter().map(|(key, _)| key.clone()).collect();
        let transcript = card_transcript(&name, platform, &transport_key, &keys);
        Self {
            platform,
            transport_key: STANDARD.encode(transport_key),
            identities: identities
                .iter()
                .map(|(key, sign)| CardIdentity {
                    key: STANDARD.encode(key),
                    signature: STANDARD.encode(sign(&transcript)),
                })
                .collect(),
            name,
        }
    }

    pub fn verify(&self) -> Result<VerifiedCard, NetworkError> {
        let malformed = NetworkError::MalformedCard;
        let transport_key: [u8; 32] = STANDARD
            .decode(&self.transport_key)
            .ok()
            .and_then(|key| key.try_into().ok())
            .ok_or(NetworkError::MalformedCard)?;
        if self.identities.is_empty()
            || self.identities.len() > MAX_IDENTITIES
            || self.name.chars().count() > MAX_NAME_CHARS
            || self.name.chars().any(char::is_control)
        {
            return Err(malformed);
        }
        let mut keys = Vec::with_capacity(self.identities.len());
        for identity in &self.identities {
            match STANDARD.decode(&identity.key) {
                Ok(key) if key.len() <= MAX_KEY_BYTES && !keys.contains(&key) => keys.push(key),
                _ => return Err(malformed),
            }
        }
        let transcript = card_transcript(&self.name, self.platform, &transport_key, &keys);
        for (identity, key) in self.identities.iter().zip(&keys) {
            let signature = STANDARD
                .decode(&identity.signature)
                .map_err(|_| NetworkError::InvalidSignature)?;
            if !verify_identity(key, &transcript, &signature) {
                return Err(NetworkError::InvalidSignature);
            }
        }
        Ok(VerifiedCard {
            card: self.clone(),
            transport_key,
            keys,
        })
    }
}

impl VerifiedCard {
    pub fn card(&self) -> &DeviceCard {
        &self.card
    }

    pub fn transport_key(&self) -> [u8; 32] {
        self.transport_key
    }

    /// Identity keys in card order.
    pub fn keys(&self) -> &[Vec<u8>] {
        &self.keys
    }

    pub fn peer_ids(&self) -> impl Iterator<Item = String> + '_ {
        self.keys.iter().map(|key| peer_id(key))
    }

    /// The device's fixed address in `100.64.0.0/10`. Both sides compute it, so
    /// nothing has to hand out addresses.
    pub fn address(&self) -> Ipv4Addr {
        let digest = Sha256::new()
            .chain_update(ADDRESS_DOMAIN)
            .chain_update(&self.keys[0])
            .finalize();
        let host = u32::from_be_bytes([0, digest[0], digest[1], digest[2]]) & 0x003f_ffff;
        // The first and last address of a network do not belong to a device.
        let host = host.clamp(1, 0x003f_fffe);
        Ipv4Addr::from(u32::from(Ipv4Addr::new(100, 64, 0, 0)) | host)
    }

    /// Check one proof per identity key, in card order.
    pub fn verify_proofs(&self, service_key: &str, nonce: &[u8; 32], proofs: &[String]) -> bool {
        let transcript = proof_transcript(service_key, nonce, &self.transport_key);
        proofs.len() == self.keys.len()
            && self.keys.iter().zip(proofs).all(|(key, proof)| {
                STANDARD
                    .decode(proof)
                    .is_ok_and(|proof| verify_identity(key, &transcript, &proof))
            })
    }
}

/// Text messages a device sends on [`NETWORK_PATH`]. Binary messages are
/// relay frames for one other device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NetworkClientMessage {
    /// Answer to [`NetworkServerMessage::Challenge`], one proof per identity.
    Join {
        card: DeviceCard,
        proofs: Vec<String>,
    },
    /// Peer IDs this device allows. Replaces the previous list.
    Roster { peers: Vec<String> },
}

/// Text messages the service sends on [`NETWORK_PATH`]. Binary messages are
/// WireGuard datagrams from a device in the last [`NetworkServerMessage::Peers`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NetworkServerMessage {
    Challenge {
        nonce: String,
        #[serde(default)]
        stun: Vec<String>,
    },
    /// Every connected device where both sides allow each other.
    Peers { cards: Vec<DeviceCard> },
}

/// Turn a display name into one DNS label, or nothing if no letter survives.
pub fn hostname_from_name(name: &str) -> Option<String> {
    let mut label = String::new();
    for c in name.chars() {
        if c.is_ascii_alphanumeric() {
            label.push(c.to_ascii_lowercase());
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
        if label.len() == 40 {
            break;
        }
    }
    let label = label.trim_end_matches('-');
    (!label.is_empty()).then(|| label.to_string())
}

pub fn valid_hostname(label: &str) -> bool {
    (1..=40).contains(&label.len())
        && !label.starts_with('-')
        && !label.ends_with('-')
        && label
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{HostIdentity, MasterIdentity};
    use p256::ecdsa::SigningKey as P256SigningKey;
    use p256::ecdsa::signature::Signer as _;
    use p256::pkcs8::EncodePublicKey as _;

    fn mac(seed: u8) -> (HostIdentity, MasterIdentity) {
        (
            HostIdentity::from_seed([seed; 32]),
            MasterIdentity::from_seed([seed + 1; 32]),
        )
    }

    fn mac_card(host: &HostIdentity, controller: &MasterIdentity) -> DeviceCard {
        let transport = transport_public(&transport_secret(&host.seed_bytes()));
        DeviceCard::issue(
            "Studio",
            DevicePlatform::MacOs,
            transport,
            &[
                (host.public_key_bytes().to_vec(), &|m| host.sign_raw(m)),
                (controller.public_key_bytes().to_vec(), &|m| {
                    controller.sign(m)
                }),
            ],
        )
    }

    #[test]
    fn a_card_links_both_mac_identities_to_one_address() {
        let (host, controller) = mac(1);
        let card = mac_card(&host, &controller);
        let wire = serde_json::to_string(&card).unwrap();
        let verified = serde_json::from_str::<DeviceCard>(&wire)
            .unwrap()
            .verify()
            .unwrap();
        assert_eq!(
            verified.peer_ids().collect::<Vec<_>>(),
            [
                peer_id(&host.public_key_bytes()),
                peer_id(&controller.public_key_bytes())
            ]
        );
        assert_eq!(verified.address(), card.verify().unwrap().address());
        let octets = verified.address().octets();
        assert_eq!((octets[0], octets[1] & 0xc0), (100, 64));
    }

    #[test]
    fn a_p256_device_can_hold_a_card() {
        let device = P256SigningKey::random(&mut rand::rngs::OsRng);
        let der = device.verifying_key().to_public_key_der().unwrap();
        let sign = |message: &[u8]| {
            let signature: P256Signature = device.sign(message);
            signature.to_der().as_bytes().to_vec()
        };
        let card = DeviceCard::issue(
            "iPad",
            DevicePlatform::IpadOs,
            [7; 32],
            &[(der.as_bytes().to_vec(), &sign)],
        );
        let verified = card.verify().unwrap();
        let nonce = [3; 32];
        let proof = STANDARD.encode(sign(&proof_transcript("key", &nonce, &[7; 32])));
        assert!(verified.verify_proofs("key", &nonce, std::slice::from_ref(&proof)));
        assert!(!verified.verify_proofs("key", &[4; 32], &[proof]));
    }

    #[test]
    fn a_changed_or_borrowed_card_is_rejected() {
        let (host, controller) = mac(1);
        let (other_host, other_controller) = mac(10);
        let card = mac_card(&host, &controller);
        let theirs = mac_card(&other_host, &other_controller);
        type Change = fn(&mut DeviceCard, &DeviceCard);
        let changes: [Change; 6] = [
            |card, _| card.name = "Other".into(),
            |card, _| card.platform = DevicePlatform::Ios,
            |card, theirs| card.transport_key = theirs.transport_key.clone(),
            // Claim someone else's key by copying it with its own signature.
            |card, theirs| card.identities.push(theirs.identities[0].clone()),
            // Hide a key, or change which one decides the address.
            |card, _| {
                card.identities.pop();
            },
            |card, _| card.identities.swap(0, 1),
        ];
        for change in changes {
            let mut changed = card.clone();
            change(&mut changed, &theirs);
            assert_eq!(changed.verify(), Err(NetworkError::InvalidSignature));
        }
        let mut empty = card.clone();
        empty.identities.clear();
        assert_eq!(empty.verify(), Err(NetworkError::MalformedCard));
        let mut repeated = card.clone();
        repeated.identities.push(card.identities[0].clone());
        assert_eq!(repeated.verify(), Err(NetworkError::MalformedCard));
    }

    #[test]
    fn a_small_order_key_cannot_sign_for_everyone() {
        // The identity point: a signature of R = identity, s = 0 satisfies the
        // non-strict equation for every message.
        let mut weak = [0u8; 32];
        weak[0] = 1;
        let mut signature = [0u8; 64];
        signature[0] = 1;
        assert!(!verify_identity(&weak, b"anything", &signature));
    }

    #[test]
    fn proofs_need_every_identity_a_fresh_nonce_and_the_same_service() {
        let (host, controller) = mac(1);
        let card = mac_card(&host, &controller).verify().unwrap();
        let nonce = [9; 32];
        let message = proof_transcript("key", &nonce, &card.transport_key());
        let proofs = [
            STANDARD.encode(host.sign_raw(&message)),
            STANDARD.encode(controller.sign(&message)),
        ];
        assert!(card.verify_proofs("key", &nonce, &proofs));
        assert!(!card.verify_proofs("other", &nonce, &proofs));
        assert!(!card.verify_proofs("key", &[8; 32], &proofs));
        assert!(!card.verify_proofs("key", &nonce, &proofs[..1]));
        let twice = [proofs[0].clone(), proofs[0].clone()];
        assert!(!card.verify_proofs("key", &nonce, &twice));
    }

    #[test]
    fn the_transport_key_is_stable_and_not_the_identity_key() {
        let seed = [5; 32];
        let secret = transport_secret(&seed);
        assert_eq!(secret, transport_secret(&seed));
        assert_ne!(secret, seed);
        assert_ne!(secret, transport_secret(&[6; 32]));
    }

    #[test]
    fn hostnames_are_single_dns_labels() {
        for (name, expected) in [
            ("Studio", Some("studio")),
            ("Alex's MacBook Pro", Some("alex-s-macbook-pro")),
            ("Mac · AbC1_2", Some("mac-abc1-2")),
            ("  --x-- ", Some("x")),
            ("工作室", None),
            ("", None),
        ] {
            let hostname = hostname_from_name(name);
            assert_eq!(hostname.as_deref(), expected, "{name}");
            assert!(hostname.is_none_or(|h| valid_hostname(&h)));
        }
        assert_eq!(
            hostname_from_name(&"a-".repeat(60)).map(|h| h.len()),
            Some(39)
        );
        for invalid in ["", "-a", "a-", "A", "a.b", "a b"] {
            assert!(!valid_hostname(invalid), "{invalid}");
        }
    }
}
