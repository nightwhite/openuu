//! Derivation of WireGuard (X25519) key material from ed25519 device keys.
//!
//! # Why this module exists
//!
//! openuu device identity is an ed25519 key pair embedded in the owner-signed
//! device certificate. The architecture decision (2026-12-07) is that this key
//! pair *is* the device's WireGuard key pair — "入网即入 mesh,吊销一体" — so the
//! mesh never maintains a second, unbound transport identity. Since WireGuard
//! uses X25519 (Curve25519 in Montgomery form) and ed25519 uses the birational
//! Edwards form of the same curve, a well-defined conversion exists. This
//! module follows libsodium's secret conversion and produces the same public
//! conversion for valid canonical keys. It also rejects non-canonical and
//! non-prime-subgroup public encodings.
//!
//! # The conversion (and why the naive path is wrong)
//!
//! An ed25519 secret key is a 32-byte **seed**. It is not a scalar. libsodium
//! derives the edwards signing scalar as the lower half of `SHA-512(seed)`,
//! clamped. The X25519 conversion reuses that same scalar:
//!
//! ```text
//!   x25519_secret = clamp(SHA-512(seed)[0..32])
//!     clamp: b[0] &= 248; b[31] &= 127; b[31] |= 64
//! ```
//!
//! Because the scalar is unchanged and the curves are birationally equivalent,
//! the X25519 public key is exactly the Montgomery image of the edwards public
//! key: `u = (1 + y) / (1 - y) (mod p)`. Consequently a directory that only
//! knows a peer's ed25519 *public* key (from the device certificate) can derive
//! the very X25519 public key the peer's converted secret corresponds to — this
//! consistency is the whole point.
//!
//! **Why you cannot use the raw seed bytes as the X25519 secret:**
//!
//! 1. Inconsistency. X25519 public keys are always derived as scalar×basepoint
//!    *after* X25519's own clamping of whatever 32 bytes you feed in. The raw
//!    seed, clamped on use, is a *different scalar* than `clamp(SHA512(seed))`,
//!    so the resulting public key is **not** the Montgomery image of the
//!    ed25519 public key. The directory-derivable public key and the secret in
//!    use would belong to different key pairs — handshakes between parties that
//!    derived "the same" identity key both ways would silently never complete.
//! 2. It is nonstandard: nothing else in the ecosystem does it, so it cannot
//!    be cross-validated against libsodium or any other implementation.
//!
//! **Why there is no HKDF on this path:** an independently HKDF-derived
//! X25519 secret would not correspond to the Montgomery image of the existing
//! Ed25519 public key. Such a design is possible if its separate transport
//! public key is authenticated and distributed in a revised certificate, but
//! that is a different binding protocol. Existing account HKDF uses are for
//! vault/QR encryption, not this identity conversion.
//!
//! # Security notes (read before relying on this)
//!
//! 1. **Key compromise is now total.** The X25519 static secret and the ed25519
//!    signing key are the same scalar in different presentations. Whoever
//!    extracts the WireGuard static secret can sign as the device. This is the
//!    accepted architectural trade-off: the device private key must be guarded
//!    at the highest level either way. Revocation must reach both the account
//!    and mesh data planes; propagation is not implemented in this crate.
//!    Never log or weakly store the derived X25519 secret.
//! 2. **Cross-protocol reuse.** The same scalar serves Ed25519 signatures and
//!    X25519 DH. Canonical conversion alone does not prove the combined system
//!    secure; it requires protocol-level review, non-contributory key checks,
//!    and careful handling of raw DH outputs and secret material.
//! 3. **Ed25519-only devices can join the mesh.** Devices whose certificate
//!    carries a P-256 subkey cannot be converted by this construction; the
//!    control plane must either issue them an ed25519 mesh key pair inside the
//!    certificate or exclude them. That binding decision is out of scope here.
//! 4. Public-key conversion rejects non-canonical, small-order and non-prime-
//!    subgroup points. boringtun itself does not reject all-zero static DH;
//!    the session constructor separately rejects non-contributory peer keys.
//!    The caller must also verify the certificate and revocation status.

use curve25519_dalek::edwards::CompressedEdwardsY;
use sha2::{Digest as _, Sha512};
use thiserror::Error;
use zeroize::Zeroize;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum KeyDerivationError {
    #[error("ed25519 public key is invalid, non-canonical, or outside the prime-order subgroup")]
    InvalidEdwardsPoint,
}

/// Derive a WireGuard/X25519 static secret from the device's 32-byte
/// Ed25519 signing seed. Never pass an owner master or recovery seed. The
/// libsodium 64-byte secret-key form contains this seed in its first half;
/// this function accepts only the 32-byte seed.
///
/// Exact libsodium `crypto_sign_ed25519_sk_to_curve25519` semantics.
pub fn x25519_secret_from_ed25519_seed(seed: &[u8; 32]) -> [u8; 32] {
    let mut digest = Sha512::digest(seed);
    let mut scalar: [u8; 32] = digest[..32].try_into().expect("sha512 half");
    digest[..].zeroize();
    scalar[0] &= 248;
    scalar[31] &= 127;
    scalar[31] |= 64;
    scalar
}

/// Convert a canonical, prime-subgroup Ed25519 public key to X25519 using the
/// birational map. Valid keys match libsodium; invalid encodings are rejected.
pub fn x25519_public_from_ed25519_public(
    ed25519_public: &[u8; 32],
) -> Result<[u8; 32], KeyDerivationError> {
    let compressed = CompressedEdwardsY(*ed25519_public);
    let point = compressed
        .decompress()
        .ok_or(KeyDerivationError::InvalidEdwardsPoint)?;
    if point.compress().to_bytes() != *ed25519_public
        || point.is_small_order()
        || !point.is_torsion_free()
    {
        return Err(KeyDerivationError::InvalidEdwardsPoint);
    }
    Ok(point.to_montgomery().to_bytes())
}

/// The mesh key material of one device: the X25519 static secret used as the
/// WireGuard static private key, plus the public half a peer can derive from
/// the certificate alone.
pub struct MeshKeypair {
    secret: [u8; 32],
    pub public: [u8; 32],
}

impl MeshKeypair {
    /// Convert from the device's ed25519 seed. The public half is derived from
    /// the *secret* scalar (scalar × Montgomery basepoint), which is
    /// guaranteed identical to `x25519_public_from_ed25519_public` of the
    /// matching ed25519 public key — that equality is covered by test vectors.
    pub fn from_ed25519_seed(seed: &[u8; 32]) -> Self {
        let secret = x25519_secret_from_ed25519_seed(seed);
        let secret_key = boringtun::x25519::StaticSecret::from(secret);
        let public = boringtun::x25519::PublicKey::from(&secret_key).to_bytes();
        Self { secret, public }
    }

    /// Borrow the secret only for constructing a WireGuard session. Treat it
    /// with the same care as the Ed25519 device signing key.
    pub fn secret_bytes(&self) -> &[u8; 32] {
        &self.secret
    }

    /// Public half a third party derives from the ed25519 public key alone.
    /// Must equal [`MeshKeypair::public`] for the matching seed.
    pub fn derive_public(ed25519_public: &[u8; 32]) -> Result<[u8; 32], KeyDerivationError> {
        x25519_public_from_ed25519_public(ed25519_public)
    }
}

impl Drop for MeshKeypair {
    fn drop(&mut self) {
        self.secret.zeroize();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Vector {
        seed: &'static str,
        ed25519_public: &'static str,
        x25519_secret: &'static str,
        x25519_public: &'static str,
    }

    /// Known-answer vectors produced with libsodium via PyNaCl
    /// (`crypto_sign_seed_keypair`, `crypto_sign_ed25519_sk_to_curve25519`,
    /// `crypto_sign_ed25519_pk_to_curve25519`). Vector 3 uses the RFC 8032
    /// TEST 1 seed whose ed25519 public key is fixed by the RFC itself, so the
    /// chain seed → ed25519 key pair is anchored outside libsodium as well.
    const VECTORS: &[Vector] = &[
        Vector {
            seed: "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            ed25519_public: "03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8",
            x25519_secret: "3894eea49c580aef816935762be049559d6d1440dede12e6a125f1841fff8e6f",
            x25519_public: "4701d08488451f545a409fb58ae3e58581ca40ac3f7f114698cd71deac73ca01",
        },
        Vector {
            seed: "ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
            ed25519_public: "76a1592044a6e4f511265bca73a604d90b0529d1df602be30a19a9257660d1f5",
            x25519_secret: "20cd6935864716a79d74dd5fabbd8964304051ca41a31c4659158ebb7c3d0b57",
            x25519_public: "d1fa3f01826bd8b78e057c086c7b22c7ad4358ca918099cd7b7e5d3acd7e285b",
        },
        Vector {
            seed: "9d61b19deffd5a60ba844af492ec2cc44449c5697b326919703bac031cae7f60",
            ed25519_public: "d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a",
            x25519_secret: "307c83864f2833cb427a2ef1c00a013cfdff2768d980c0a3a520f006904de94f",
            x25519_public: "d85e07ec22b0ad881537c2f44d662d1a143cf830c57aca4305d85c7a90f6b62e",
        },
    ];

    fn hex32(s: &str) -> [u8; 32] {
        let bytes = hex::decode(s).unwrap();
        bytes.try_into().unwrap()
    }

    // tiny hex helper to avoid a dev-dependency
    mod hex {
        pub fn decode(s: &str) -> Result<Vec<u8>, ()> {
            (0..s.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|_| ()))
                .collect()
        }
    }

    #[test]
    fn secret_derivation_matches_libsodium() {
        for v in VECTORS {
            assert_eq!(
                x25519_secret_from_ed25519_seed(&hex32(v.seed)),
                hex32(v.x25519_secret),
                "seed {}",
                v.seed
            );
        }
    }

    #[test]
    fn public_conversion_matches_libsodium() {
        for v in VECTORS {
            assert_eq!(
                x25519_public_from_ed25519_public(&hex32(v.ed25519_public)).unwrap(),
                hex32(v.x25519_public),
                "public {}",
                v.ed25519_public
            );
        }
    }

    #[test]
    fn secret_and_public_paths_are_consistent() {
        for v in VECTORS {
            let kp = MeshKeypair::from_ed25519_seed(&hex32(v.seed));
            assert_eq!(kp.secret, hex32(v.x25519_secret));
            assert_eq!(kp.public, hex32(v.x25519_public));
            assert_eq!(
                MeshKeypair::derive_public(&hex32(v.ed25519_public)).unwrap(),
                kp.public,
                "directory-derivable public must match the secret-in-use"
            );
        }
    }

    #[test]
    fn rfc8032_ed25519_public_anchor() {
        // RFC 8032 TEST 1: the ed25519 public key for this seed is fixed by
        // the RFC, pinning the input side of the conversion independently of
        // libsodium.
        let kp_seed = hex32(VECTORS[2].seed);
        let ed = ed25519_public_from_seed_for_test(&kp_seed);
        assert_eq!(ed, hex32(VECTORS[2].ed25519_public));
    }

    /// Minimal ed25519 public derivation for the anchor test, via dalek's
    /// curve arithmetic (scalar mult of the edwards basepoint).
    fn ed25519_public_from_seed_for_test(seed: &[u8; 32]) -> [u8; 32] {
        use curve25519_dalek::constants::ED25519_BASEPOINT_TABLE;
        use curve25519_dalek::scalar::Scalar;
        let digest = Sha512::digest(seed);
        let mut scalar_bytes: [u8; 32] = digest[..32].try_into().unwrap();
        scalar_bytes[0] &= 248;
        scalar_bytes[31] &= 127;
        scalar_bytes[31] |= 64;
        let scalar = Scalar::from_bytes_mod_order(scalar_bytes);
        let point = &scalar * ED25519_BASEPOINT_TABLE;
        point.compress().to_bytes()
    }

    #[test]
    fn dh_agrees_between_independent_keypairs() {
        // Two devices' converted keys must complete an X25519 DH — the
        // property the WireGuard handshake relies on.
        let a = MeshKeypair::from_ed25519_seed(&[1u8; 32]);
        let b = MeshKeypair::from_ed25519_seed(&[2u8; 32]);
        let sa = boringtun::x25519::StaticSecret::from(a.secret);
        let sb = boringtun::x25519::StaticSecret::from(b.secret);
        let pa = boringtun::x25519::PublicKey::from(a.public);
        let pb = boringtun::x25519::PublicKey::from(b.public);
        assert_eq!(
            sa.diffie_hellman(&pb).to_bytes(),
            sb.diffie_hellman(&pa).to_bytes()
        );
    }

    #[test]
    fn invalid_edwards_encoding_is_rejected() {
        // y = 2 is not on the curve for any x with the sign bit clear; dalek
        // refuses to decompress it, and so must we.
        let mut bad = [0u8; 32];
        bad[0] = 2;
        assert!(x25519_public_from_ed25519_public(&bad).is_err());
    }

    #[test]
    fn rejects_weak_noncanonical_and_mixed_order_public_keys() {
        use curve25519_dalek::constants::{ED25519_BASEPOINT_POINT, EIGHT_TORSION};
        for point in &EIGHT_TORSION {
            assert!(x25519_public_from_ed25519_public(&point.compress().to_bytes()).is_err());
        }
        let mixed = ED25519_BASEPOINT_POINT + EIGHT_TORSION[1];
        assert!(x25519_public_from_ed25519_public(&mixed.compress().to_bytes()).is_err());
        let mut noncanonical = [0xff; 32];
        noncanonical[0] = 0xee;
        noncanonical[31] = 0x7f;
        assert!(x25519_public_from_ed25519_public(&noncanonical).is_err());
    }

    #[test]
    fn conversion_is_not_identity_on_seed_bytes() {
        // Regression pin for the documented trap: the raw seed must NOT be
        // the x25519 secret.
        let seed = hex32(VECTORS[0].seed);
        assert_ne!(x25519_secret_from_ed25519_seed(&seed), seed);
    }
}
