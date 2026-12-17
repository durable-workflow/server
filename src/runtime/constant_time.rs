//! Constant-time secret and token comparison without length leakage.
//!
//! Comparing variable-length slices directly with `subtle::ConstantTimeEq`
//! returns early when slice lengths differ. Hashing both inputs with SHA-256
//! first produces fixed 32-byte digests, so the final constant-time compare
//! never branches on secret length.
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Compares two byte slices in constant time via their SHA-256 digests so
/// mismatched lengths do not short-circuit.
pub(crate) fn eq_bytes(left: &[u8], right: &[u8]) -> bool {
    let left_digest = Sha256::digest(left);
    let right_digest = Sha256::digest(right);
    bool::from(left_digest.as_slice().ct_eq(right_digest.as_slice()))
}

/// Compares two strings in constant time via their SHA-256 digests.
pub(crate) fn eq_str(left: &str, right: &str) -> bool {
    eq_bytes(left.as_bytes(), right.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_equal_different_prefix_and_mismatched_length_secrets() {
        assert!(eq_str("secret-token-123", "secret-token-123"));
        assert!(eq_str("", ""));
        assert!(!eq_str("secret-token-123", "secret-token-124"));
        assert!(!eq_str("secret-token-123", "secret-token-12"));
        assert!(!eq_str("secret-token-123", "secret-token-1234"));
        assert!(!eq_str("secret-token-123", ""));
        assert!(!eq_bytes(b"short", b"a-much-longer-secret-value"));
        assert!(eq_str("unicode-λ-😀", "unicode-λ-😀"));
        assert!(!eq_str("unicode-λ-😀", "unicode-λ-😁"));
    }
}
