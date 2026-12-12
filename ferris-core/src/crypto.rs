//! Shared cryptographic primitives.
//!
//! There is exactly one SHA-256-to-hex helper and one constant-time byte
//! comparison for the whole workspace. A fix to either (or a subtle change to
//! how the comparison short-circuits) must reach every caller instead of
//! silently missing a copy.
//!
//! Secret-dependent comparisons belong here, not inline at the call site, so
//! that "is this comparison constant-time?" has a single answer.

use sha2::{Digest, Sha256};

/// SHA-256 of `input`, as 64 lowercase hexadecimal characters.
///
/// Used for credentials, audit-chain links, file checksums and certificate
/// fingerprints. Callers that already hold a `&str` pass `.as_bytes()`.
#[must_use]
pub fn sha256_hex(input: &[u8]) -> String {
    let digest = Sha256::digest(input);
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        // Writing into a `String` cannot fail; the macro returns `Result` only
        // because `fmt::Write` is generic over other sinks.
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Constant-time byte comparison.
///
/// Returns as soon as the lengths differ — length is not secret in these uses
/// (a CSRF token or TOTP code has a fixed length) — but the scan over
/// equal-length buffers runs in the same time regardless of where, if anywhere,
/// the bytes stop matching, so a mismatch does not leak how many leading bytes
/// agreed.
#[must_use]
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (l, r) in left.iter().zip(right) {
        diff |= l ^ r;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_hex_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn sha256_hex_is_lowercase_and_stable() {
        assert_eq!(sha256_hex(b"abc"), sha256_hex(b"abc"));
        assert_ne!(sha256_hex(b"abc"), sha256_hex(b"abd"));
        assert_eq!(sha256_hex(b"abc").len(), 64);
        assert!(
            !sha256_hex(b"anything")
                .bytes()
                .any(|b| b.is_ascii_uppercase())
        );
    }

    #[test]
    fn equal_buffers_match_and_any_difference_fails() {
        assert!(constant_time_eq(b"abc123", b"abc123"));
        assert!(!constant_time_eq(b"abc123", b"abc124"));
        assert!(!constant_time_eq(b"abc123", b"abc12"));
        assert!(!constant_time_eq(b"", b"x"));
        assert!(constant_time_eq(b"", b""));
    }
}
