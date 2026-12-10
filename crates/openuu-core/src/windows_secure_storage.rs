//! Protection of private key material at rest on Windows.
//!
//! The Windows port keeps its identity seeds in plain files
//! (`host_ed25519.seed` in the host daemon, `controller_ed25519.seed` and
//! `master_identity.seed` in the account client), each holding the raw 32 bytes
//! of an Ed25519 seed. This module provides the primitives to replace those raw
//! bytes with blobs the operating system protects, without touching the file
//! stores themselves.
//!
//! # What is here
//!
//! * [`protect_bytes`] / [`unprotect_bytes`] — user-scoped Windows DPAPI
//!   ([`CryptProtectData`] / [`CryptUnprotectData`]) over an arbitrary byte
//!   string.
//! * [`seal`] / [`unseal`] — the same, wrapped in the versioned envelope
//!   framing ([`ENVELOPE_MAGIC`] + [`ENVELOPE_VERSION`]) so a reader can tell a
//!   protected blob from a legacy raw seed.
//! * [`parse_envelope`] — framing inspection only: no cryptography, no file I/O,
//!   no mutation of the caller's data.
//!
//! Nothing here reads or writes a file, migrates an existing seed, or changes a
//! caller. The owner of the atomic file store decides when an existing raw seed
//! is rewritten, and whether the machine must be unlocked to read it back.
//!
//! # Security properties
//!
//! * **User scope.** `CRYPTPROTECT_LOCAL_MACHINE` is never set, so a blob
//!   written by one user account cannot be unprotected by another account.
//! * **No UI.** `CRYPTPROTECT_UI_FORBIDDEN` is always set, so a failing call
//!   returns an error instead of popping a dialog. That keeps the calls safe
//!   from a daemon or a background service.
//! * **No plaintext on failure.** An error carries a Win32 code or a length and
//!   nothing else; no secret material is ever placed in an error, printed, or
//!   logged.
//! * **No silent downgrade.** A file that carries the envelope magic but is
//!   malformed, truncated, or of an unknown version is *rejected*. It is never
//!   treated as a legacy plaintext seed, and a failed unprotect never returns
//!   the input bytes.
//!
//! # Other platforms
//!
//! The macOS port keeps using the Keychain and is unaffected. On non-Windows
//! platforms the DPAPI entry points return
//! [`SecureStorageError::UnsupportedPlatform`], while the framing helpers keep
//! working so a caller can be written once for both platforms.
//!
//! # What this does not do
//!
//! * **It does not require the owner to be present.** A user-scoped DPAPI blob
//!   is unlocked by the Windows user account alone: there is no password
//!   prompt, no Windows Hello step, and no implied "the machine must be
//!   unlocked" requirement. A caller that wants owner presence has to layer it
//!   on top of this.
//! * **It does not defend against an attacker already running as the same
//!   user.** Such an attacker can call the same DPAPI entry points. The goal
//!   here is that a stolen *file* is useless on its own, not that a compromised
//!   session is useless.
//! * **It does not migrate anything.** Existing raw seeds stay raw until the
//!   owner of the file store rewrites them.
//!
//! [`CryptProtectData`]: https://learn.microsoft.com/windows/win32/api/dpapi/nf-dpapi-cryptprotectdata
//! [`CryptUnprotectData`]: https://learn.microsoft.com/windows/win32/api/dpapi/nf-dpapi-cryptunprotectdata

use thiserror::Error;

/// Magic prefix that identifies an openuu secure-storage envelope.
///
/// Eight bytes keeps the accidental collision with a random 32-byte seed
/// negligible, and a collision would still be *rejected* rather than
/// mis-parsed.
pub const ENVELOPE_MAGIC: &[u8; 8] = b"OPNUUKEY";

/// Version of the envelope format understood by this build.
pub const ENVELOPE_VERSION: u8 = 1;

/// Length of the envelope header: magic (8) + version (1) + payload length (4).
pub const ENVELOPE_HEADER_LEN: usize = 13;

/// Length of a legacy, unprotected identity seed.
pub const LEGACY_SEED_LEN: usize = 32;

/// Largest plaintext accepted by [`protect_bytes`].
pub const MAX_PLAINTEXT_LEN: usize = 64 * 1024;

/// Largest DPAPI blob accepted or produced by the DPAPI entry points.
pub const MAX_BLOB_LEN: usize = 1024 * 1024;

/// Everything that can go wrong in this module.
///
/// No variant carries secret material: only a Win32 error code or a length.
#[derive(Debug, Error, PartialEq, Eq, Clone)]
pub enum SecureStorageError {
    /// The DPAPI entry points were called on a platform that has no DPAPI.
    #[error("windows DPAPI is not available on this platform")]
    UnsupportedPlatform,
    /// A DPAPI call returned failure.
    #[error("windows DPAPI call failed with Win32 error {code}")]
    DpapiFailed {
        /// The `GetLastError()` value captured right after the failing call.
        code: u32,
    },
    /// There was nothing to protect.
    #[error("no plaintext to protect")]
    EmptyInput,
    /// The plaintext exceeds [`MAX_PLAINTEXT_LEN`].
    #[error("plaintext length {len} exceeds the {max}-byte limit")]
    InputTooLarge {
        /// Length of the rejected input.
        len: usize,
        /// The limit that was exceeded.
        max: usize,
    },
    /// The blob exceeds [`MAX_BLOB_LEN`].
    #[error("protected blob length {len} exceeds the {max}-byte limit")]
    BlobTooLarge {
        /// Length of the rejected blob.
        len: usize,
        /// The limit that was exceeded.
        max: usize,
    },
    /// DPAPI reported success but handed back an empty buffer.
    #[error("windows DPAPI returned an empty buffer")]
    EmptyOutput,
    /// The unprotected result exceeds [`MAX_PLAINTEXT_LEN`].
    #[error("unprotected length {len} exceeds the {max}-byte limit")]
    OutputTooLarge {
        /// Length of the rejected result.
        len: usize,
        /// The limit that was exceeded.
        max: usize,
    },
    /// The bytes do not carry the secure-storage envelope.
    #[error("data does not carry a secure-storage envelope")]
    NotAnEnvelope,
    /// The envelope header is cut short.
    #[error("secure-storage envelope header is truncated")]
    TruncatedEnvelope,
    /// The envelope version is newer than this build understands.
    #[error("unsupported secure-storage envelope version {version}")]
    UnsupportedEnvelopeVersion {
        /// The version byte found in the envelope.
        version: u8,
    },
    /// The envelope header disagrees with the number of bytes that follow it.
    #[error(
        "secure-storage envelope declares a {declared}-byte payload but {actual} bytes are present"
    )]
    EnvelopeLengthMismatch {
        /// Payload length declared by the header.
        declared: u32,
        /// Payload length actually present.
        actual: usize,
    },
    /// The envelope carries no payload.
    #[error("secure-storage envelope payload is empty")]
    EmptyEnvelopePayload,
}

/// What [`parse_envelope`] found in a candidate key file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParsedEnvelope<'a> {
    /// The bytes are not an openuu secure-storage envelope.
    ///
    /// A legacy raw seed lands here, and so does any other data that does not
    /// start with [`ENVELOPE_MAGIC`].
    NotAnEnvelope,
    /// The bytes are a current-version envelope; the slice is the payload the
    /// caller must hand to [`unprotect_bytes`].
    Protected(&'a [u8]),
}

/// Whether this build can protect secrets with Windows DPAPI.
pub const fn dpapi_available() -> bool {
    cfg!(target_os = "windows")
}

/// Frame `payload` into a versioned secure-storage envelope.
///
/// The framing is deliberately explicit so a reader can tell a protected blob
/// from a legacy raw seed without guessing: the magic and version are checked
/// first, then the declared payload length against the bytes that follow.
///
/// An empty payload is refused, so this never produces an envelope that
/// [`parse_envelope`] would reject.
pub fn frame_envelope(payload: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    if payload.is_empty() {
        return Err(SecureStorageError::EmptyEnvelopePayload);
    }
    if payload.len() > MAX_BLOB_LEN {
        return Err(SecureStorageError::BlobTooLarge {
            len: payload.len(),
            max: MAX_BLOB_LEN,
        });
    }
    let mut framed = Vec::with_capacity(ENVELOPE_HEADER_LEN + payload.len());
    framed.extend_from_slice(ENVELOPE_MAGIC);
    framed.push(ENVELOPE_VERSION);
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(payload);
    Ok(framed)
}

/// Inspect `bytes` and classify them as an envelope or as something else.
///
/// The intended caller pattern is:
///
/// ```text
/// match parse_envelope(&bytes) {
///     Ok(ParsedEnvelope::Protected(blob)) => unprotect_bytes(blob),
///     Ok(ParsedEnvelope::NotAnEnvelope)     => /* legacy raw seed, caller decides */,
///     Err(err)                              => /* corrupt or unknown: refuse, never fall back */,
/// }
/// ```
///
/// A file that carries the magic but is malformed, truncated, or of an unknown
/// version is an error, never [`ParsedEnvelope::NotAnEnvelope`]: a corrupt
/// envelope must not be mistaken for a legacy plaintext seed.
pub fn parse_envelope(bytes: &[u8]) -> Result<ParsedEnvelope<'_>, SecureStorageError> {
    if bytes.len() < ENVELOPE_MAGIC.len() || &bytes[..ENVELOPE_MAGIC.len()] != ENVELOPE_MAGIC {
        return Ok(ParsedEnvelope::NotAnEnvelope);
    }
    if bytes.len() < ENVELOPE_MAGIC.len() + 1 {
        return Err(SecureStorageError::TruncatedEnvelope);
    }
    let version = bytes[ENVELOPE_MAGIC.len()];
    if version != ENVELOPE_VERSION {
        return Err(SecureStorageError::UnsupportedEnvelopeVersion { version });
    }
    if bytes.len() < ENVELOPE_HEADER_LEN {
        return Err(SecureStorageError::TruncatedEnvelope);
    }
    let declared = u32::from_le_bytes([
        bytes[ENVELOPE_MAGIC.len() + 1],
        bytes[ENVELOPE_MAGIC.len() + 2],
        bytes[ENVELOPE_MAGIC.len() + 3],
        bytes[ENVELOPE_MAGIC.len() + 4],
    ]);
    let actual = bytes.len() - ENVELOPE_HEADER_LEN;
    if declared as usize != actual {
        return Err(SecureStorageError::EnvelopeLengthMismatch { declared, actual });
    }
    if actual == 0 {
        return Err(SecureStorageError::EmptyEnvelopePayload);
    }
    Ok(ParsedEnvelope::Protected(&bytes[ENVELOPE_HEADER_LEN..]))
}

/// Whether `bytes` are a well-formed envelope of the current version.
///
/// This is a convenience over [`parse_envelope`]. A caller that has to tell a
/// legacy seed apart from a *corrupt* envelope must use [`parse_envelope`],
/// because this returns `false` for both.
pub fn is_protected_envelope(bytes: &[u8]) -> bool {
    matches!(parse_envelope(bytes), Ok(ParsedEnvelope::Protected(_)))
}

/// Protect `plaintext` with user-scoped Windows DPAPI.
///
/// The result is a raw DPAPI blob, not an envelope: use [`seal`] when the bytes
/// are meant to be written to a file.
pub fn protect_bytes(plaintext: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    dpapi::protect(plaintext)
}

/// Unprotect a blob produced by [`protect_bytes`].
///
/// Returns an error for anything DPAPI refuses — a tampered blob included — and
/// never falls back to returning the input bytes.
pub fn unprotect_bytes(blob: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    dpapi::unprotect(blob)
}

/// Protect `plaintext` and frame it as a versioned secure-storage envelope.
///
/// This is the call a file-backed key store wants: write the returned bytes and
/// a reader can tell them apart from a legacy raw seed.
pub fn seal(plaintext: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    let blob = dpapi::protect(plaintext)?;
    frame_envelope(&blob)
}

/// Unframe an envelope and unprotect its payload.
///
/// A file that is not an envelope is rejected rather than returned as plaintext.
pub fn unseal(envelope: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
    match parse_envelope(envelope)? {
        ParsedEnvelope::Protected(blob) => dpapi::unprotect(blob),
        ParsedEnvelope::NotAnEnvelope => Err(SecureStorageError::NotAnEnvelope),
    }
}

#[cfg(target_os = "windows")]
mod dpapi {
    use windows_sys::Win32::Foundation::{GetLastError, HLOCAL, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    };

    use super::{MAX_BLOB_LEN, MAX_PLAINTEXT_LEN, SecureStorageError};

    /// A Win32 buffer that DPAPI allocated and that we own.
    ///
    /// DPAPI hands back memory allocated with `LocalAlloc`; the caller has to
    /// return it with `LocalFree`. The guard makes that unconditional: the
    /// buffer is released on every path out of the calling function, including
    /// the early returns taken after a size check fails.
    struct LocalBuffer(HLOCAL);

    impl LocalBuffer {
        fn new(ptr: HLOCAL) -> Self {
            Self(ptr)
        }

        /// The buffer contents, or `None` when DPAPI handed back nothing.
        fn bytes(&self, len: usize) -> Option<&[u8]> {
            if self.0.is_null() || len == 0 {
                return None;
            }
            // SAFETY: the pointer comes from a successful DPAPI call that
            // reported `len` valid bytes, and the buffer is alive until the
            // guard is dropped.
            Some(unsafe { std::slice::from_raw_parts(self.0 as *const u8, len) })
        }
    }

    impl Drop for LocalBuffer {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer came from DPAPI's `LocalAlloc` and is
                // freed exactly once, here.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    /// NUL-terminated UTF-16 copy of `text`, for the DPAPI description field.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// The `GetLastError()` value of the call that just failed.
    fn last_error() -> u32 {
        // SAFETY: reading the thread's last-error slot is always allowed.
        unsafe { GetLastError() }
    }

    pub(super) fn protect(plaintext: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
        if plaintext.is_empty() {
            return Err(SecureStorageError::EmptyInput);
        }
        if plaintext.len() > MAX_PLAINTEXT_LEN {
            return Err(SecureStorageError::InputTooLarge {
                len: plaintext.len(),
                max: MAX_PLAINTEXT_LEN,
            });
        }
        let input = CRYPT_INTEGER_BLOB {
            cbData: plaintext.len() as u32,
            // DPAPI only reads the input blob; the cast is what the Win32
            // signature asks for.
            pbData: plaintext.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let description = wide("openuu secure storage");
        // SAFETY: `input` points at `plaintext`, which outlives the call; the
        // description is NUL-terminated UTF-16 and outlives the call; every
        // pointer argument is either valid or null; `output` is a valid
        // out-pointer.
        let ok = unsafe {
            CryptProtectData(
                &input,
                description.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            return Err(SecureStorageError::DpapiFailed { code: last_error() });
        }
        let owned = LocalBuffer::new(output.pbData as HLOCAL);
        let len = output.cbData as usize;
        if len == 0 {
            return Err(SecureStorageError::EmptyOutput);
        }
        if len > MAX_BLOB_LEN {
            return Err(SecureStorageError::BlobTooLarge {
                len,
                max: MAX_BLOB_LEN,
            });
        }
        let bytes = owned.bytes(len).ok_or(SecureStorageError::EmptyOutput)?;
        Ok(bytes.to_vec())
    }

    pub(super) fn unprotect(blob: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
        if blob.is_empty() {
            return Err(SecureStorageError::EmptyInput);
        }
        if blob.len() > MAX_BLOB_LEN {
            return Err(SecureStorageError::BlobTooLarge {
                len: blob.len(),
                max: MAX_BLOB_LEN,
            });
        }
        let input = CRYPT_INTEGER_BLOB {
            cbData: blob.len() as u32,
            pbData: blob.as_ptr() as *mut u8,
        };
        let mut output = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        let mut description: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: `input` points at `blob`, which outlives the call;
        // `description` is a valid out-pointer to a null pointer;
        // `output` is a valid out-pointer; the remaining arguments are null.
        let ok = unsafe {
            CryptUnprotectData(
                &input,
                &mut description,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        };
        if ok == 0 {
            // Read the error before any other Win32 call can clobber it.
            let code = last_error();
            // The guard releases the description if DPAPI allocated one anyway.
            let _description = LocalBuffer::new(description as HLOCAL);
            return Err(SecureStorageError::DpapiFailed { code });
        }
        let _description = LocalBuffer::new(description as HLOCAL);
        let owned = LocalBuffer::new(output.pbData as HLOCAL);
        let len = output.cbData as usize;
        if len == 0 {
            return Err(SecureStorageError::EmptyOutput);
        }
        if len > MAX_PLAINTEXT_LEN {
            return Err(SecureStorageError::OutputTooLarge {
                len,
                max: MAX_PLAINTEXT_LEN,
            });
        }
        let bytes = owned.bytes(len).ok_or(SecureStorageError::EmptyOutput)?;
        Ok(bytes.to_vec())
    }
}

#[cfg(not(target_os = "windows"))]
mod dpapi {
    use super::SecureStorageError;

    pub(super) fn protect(_plaintext: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
        Err(SecureStorageError::UnsupportedPlatform)
    }

    pub(super) fn unprotect(_blob: &[u8]) -> Result<Vec<u8>, SecureStorageError> {
        Err(SecureStorageError::UnsupportedPlatform)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A legacy, unprotected 32-byte seed.
    fn legacy_seed() -> Vec<u8> {
        (0u8..32).collect()
    }

    #[test]
    fn envelope_framing_round_trips() {
        let payload = b"pretend this is a dpapi blob";
        let framed = frame_envelope(payload).unwrap();
        assert_eq!(framed.len(), ENVELOPE_HEADER_LEN + payload.len());
        assert_eq!(&framed[..ENVELOPE_MAGIC.len()], ENVELOPE_MAGIC);
        assert_eq!(framed[ENVELOPE_MAGIC.len()], ENVELOPE_VERSION);
        assert_eq!(
            u32::from_le_bytes(framed[9..13].try_into().unwrap()) as usize,
            payload.len()
        );
        assert_eq!(
            parse_envelope(&framed).unwrap(),
            ParsedEnvelope::Protected(payload.as_slice())
        );
        assert!(is_protected_envelope(&framed));
    }

    #[test]
    fn envelope_detects_a_protected_blob() {
        let framed = frame_envelope(b"blob").unwrap();
        assert!(is_protected_envelope(&framed));
        assert!(!is_protected_envelope(&legacy_seed()));
        assert!(!is_protected_envelope(&[]));
        assert!(!is_protected_envelope(b"OPNUU"));
    }

    #[test]
    fn envelope_rejects_a_legacy_raw_seed() {
        let seed = legacy_seed();
        assert_eq!(seed.len(), LEGACY_SEED_LEN);
        assert_eq!(
            parse_envelope(&seed).unwrap(),
            ParsedEnvelope::NotAnEnvelope
        );
        assert!(!is_protected_envelope(&seed));
    }

    #[test]
    fn envelope_rejects_a_truncated_header() {
        let framed = frame_envelope(b"blob").unwrap();
        for cut in ENVELOPE_MAGIC.len()..ENVELOPE_HEADER_LEN {
            let err = parse_envelope(&framed[..cut]).unwrap_err();
            assert_eq!(err, SecureStorageError::TruncatedEnvelope, "cut {cut}");
            assert!(!is_protected_envelope(&framed[..cut]));
        }
    }

    #[test]
    fn envelope_rejects_an_unknown_version() {
        let mut framed = frame_envelope(b"blob").unwrap();
        framed[ENVELOPE_MAGIC.len()] = ENVELOPE_VERSION.wrapping_add(1);
        assert_eq!(
            parse_envelope(&framed).unwrap_err(),
            SecureStorageError::UnsupportedEnvelopeVersion {
                version: ENVELOPE_VERSION.wrapping_add(1)
            }
        );
        assert!(!is_protected_envelope(&framed));
    }

    #[test]
    fn envelope_rejects_a_length_mismatch() {
        let mut framed = frame_envelope(b"blob").unwrap();
        framed[9] = 99;
        assert_eq!(
            parse_envelope(&framed).unwrap_err(),
            SecureStorageError::EnvelopeLengthMismatch {
                declared: 99,
                actual: 4,
            }
        );
        assert!(!is_protected_envelope(&framed));
    }

    #[test]
    fn envelope_rejects_an_empty_payload() {
        // Hand-built: `frame_envelope` refuses to emit an empty envelope.
        let mut framed = Vec::from(*ENVELOPE_MAGIC);
        framed.push(ENVELOPE_VERSION);
        framed.extend_from_slice(&0u32.to_le_bytes());
        assert_eq!(
            parse_envelope(&framed).unwrap_err(),
            SecureStorageError::EmptyEnvelopePayload
        );
        assert!(!is_protected_envelope(&framed));
        assert_eq!(
            frame_envelope(&[]).unwrap_err(),
            SecureStorageError::EmptyEnvelopePayload
        );
    }

    #[test]
    fn envelope_rejects_an_oversized_payload() {
        let payload = vec![0u8; MAX_BLOB_LEN + 1];
        assert_eq!(
            frame_envelope(&payload).unwrap_err(),
            SecureStorageError::BlobTooLarge {
                len: MAX_BLOB_LEN + 1,
                max: MAX_BLOB_LEN,
            }
        );
    }

    #[test]
    fn unseal_rejects_data_that_is_not_an_envelope() {
        assert_eq!(
            unseal(&legacy_seed()).unwrap_err(),
            SecureStorageError::NotAnEnvelope
        );
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn dpapi_entry_points_are_unavailable_off_windows() {
        assert!(!dpapi_available());
        assert_eq!(
            protect_bytes(b"seed").unwrap_err(),
            SecureStorageError::UnsupportedPlatform
        );
        assert_eq!(
            unprotect_bytes(b"blob").unwrap_err(),
            SecureStorageError::UnsupportedPlatform
        );
        assert_eq!(
            seal(b"seed").unwrap_err(),
            SecureStorageError::UnsupportedPlatform
        );
        assert_eq!(
            unseal(&frame_envelope(b"blob").unwrap()).unwrap_err(),
            SecureStorageError::UnsupportedPlatform
        );
    }

    #[cfg(target_os = "windows")]
    mod windows {
        use super::*;

        #[test]
        fn dpapi_round_trips_a_seed() {
            assert!(dpapi_available());
            let seed = legacy_seed();
            let blob = protect_bytes(&seed).unwrap();
            assert!(!blob.is_empty());
            assert_ne!(blob, seed, "the protected blob must not be the seed");
            assert_eq!(unprotect_bytes(&blob).unwrap(), seed);
        }

        #[test]
        fn dpapi_round_trips_a_short_payload() {
            let blob = protect_bytes(b"x").unwrap();
            assert_eq!(unprotect_bytes(&blob).unwrap(), b"x");
        }

        #[test]
        fn dpapi_rejects_a_tampered_blob() {
            let blob = protect_bytes(&legacy_seed()).unwrap();
            let mut tampered = blob.clone();
            let last = tampered.len() - 1;
            tampered[last] ^= 0x01;
            assert!(matches!(
                unprotect_bytes(&tampered).unwrap_err(),
                SecureStorageError::DpapiFailed { .. }
            ));
        }

        #[test]
        fn dpapi_rejects_a_blob_that_was_never_protected() {
            assert!(matches!(
                unprotect_bytes(b"this was never a dpapi blob").unwrap_err(),
                SecureStorageError::DpapiFailed { .. }
            ));
        }

        #[test]
        fn dpapi_rejects_an_empty_input() {
            assert_eq!(
                protect_bytes(&[]).unwrap_err(),
                SecureStorageError::EmptyInput
            );
            assert_eq!(
                unprotect_bytes(&[]).unwrap_err(),
                SecureStorageError::EmptyInput
            );
        }

        #[test]
        fn dpapi_rejects_an_oversized_input() {
            let payload = vec![0u8; MAX_PLAINTEXT_LEN + 1];
            assert_eq!(
                protect_bytes(&payload).unwrap_err(),
                SecureStorageError::InputTooLarge {
                    len: MAX_PLAINTEXT_LEN + 1,
                    max: MAX_PLAINTEXT_LEN,
                }
            );
        }

        #[test]
        fn envelope_round_trips_a_seed() {
            let seed = legacy_seed();
            let sealed = seal(&seed).unwrap();
            assert!(is_protected_envelope(&sealed));
            assert!(
                !sealed
                    .windows(LEGACY_SEED_LEN)
                    .any(|w| w == seed.as_slice())
            );
            assert_eq!(unseal(&sealed).unwrap(), seed);
        }

        #[test]
        fn envelope_rejects_a_tampered_payload() {
            let mut sealed = seal(&legacy_seed()).unwrap();
            let last = sealed.len() - 1;
            sealed[last] ^= 0x01;
            assert!(matches!(
                unseal(&sealed).unwrap_err(),
                SecureStorageError::DpapiFailed { .. }
            ));
        }
    }
}
