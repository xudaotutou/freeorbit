//! The audit side of the gateway's usage ledger.
//!
//! The gateway (`gateway/gateway.mbtx`) is the one process that sees every model response, so
//! the JSON lines it appends to `ORBIT_AUDIT_FILE` are the authoritative record of what a
//! session spent. Each line is a link in a SHA-256 hash chain: `prev` is the previous line's
//! `hash` (64 zeros on the first line) and `hash` is the SHA-256 of the line's JSON text with
//! the `hash` field removed — text that ends with the `prev` field, so the previous hash is
//! inside the preimage.
//!
//! This crate is the *second* implementation of that format, on purpose: the chain is only
//! worth something if the writer and the verifier were written independently. It provides:
//!
//! - `verify`: re-derive every hash and the `prev` link, and report the first break;
//! - `summary`: totals, per-model and per-owner grouping, and the time range;
//! - `spend`: one owner's cost, call count and tokens;
//! - `export`: the raw lines (jsonl) or a stable-column CSV, filtered;
//! - `seal`: an HMAC-SHA256 over the whole file, so a change the chain cannot see (truncation,
//!   a trailing byte, a wholesale re-chain) is caught by a key the gateway never holds.
//!
//! The optional `owner` field is attribution the gateway copied from `ORBIT_LEDGER_OWNER`, not
//! an authenticated identity; `summary` groups missing owners under `unowned` rather than
//! guessing. See `docs/audit.md` for exactly what the chain proves and what it does not.

use sha2::{Digest, Sha256};

pub mod chain;
pub mod export;
pub mod seal;
pub mod summary;

pub use chain::{ChainBreak, ChainReport, Entry, Ledger, RawLedger, read_ledger, read_raw_ledger};

/// The head a chain starts from: 64 zeros. The gateway writes this in the first line's `prev`,
/// so "the first line" is a fact about the line, not something a verifier has to guess.
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// The exact last-field marker the gateway writes before the hash. The hash covers the JSON
/// object with this suffix (and the hash itself) removed.
pub const HASH_FIELD_MARKER: &str = ",\"hash\":\"";

/// Lowercase hex of `bytes`. Fixed width per byte, so equal inputs always give equal strings.
pub fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// The lowercase hex SHA-256 of `bytes`. This is the same function the gateway computes in
/// MoonBit, over the same bytes; `tests/audit_tests.sh` checks them against each other.
pub fn sha256_hex(bytes: &[u8]) -> String {
    to_hex(&Sha256::digest(bytes))
}

/// True when `s` is exactly `len` lowercase hexadecimal characters.
pub fn is_lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// True when `s` is a well-formed 64-character hash. Shapes (`prev`, `hash`) are validated
/// before they are compared, so a malformed field is reported as such instead of as a mismatch.
pub fn is_hash(s: &str) -> bool {
    is_lower_hex(s, 64)
}

/// Compare two byte strings without short-circuiting on the first difference. Used for the
/// seal's HMAC so verification time does not tell an attacker how much of a guess was right.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Decode lowercase hex into bytes. Returns `None` for an odd length or a non-hex character.
pub fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let hi = hex_value(bytes[i])?;
        let lo = hex_value(bytes[i + 1])?;
        out.push((hi << 4) | lo);
        i += 2;
    }
    Some(out)
}

fn hex_value(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_the_standard_vectors() {
        // FIPS 180-4 / NIST examples, so the Rust side is pinned independently of the MoonBit
        // side. The empty string and the 56-byte message also exercise both padding shapes.
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
    }

    #[test]
    fn hex_round_trips() {
        let bytes = [0u8, 1, 15, 16, 127, 128, 254, 255];
        let text = to_hex(&bytes);
        assert_eq!(text, "00010f107f80feff");
        assert_eq!(from_hex(&text).unwrap(), bytes);
        assert!(from_hex("0g").is_none());
        assert!(from_hex("abc").is_none());
    }

    #[test]
    fn hash_shape_is_checked() {
        assert!(is_hash(GENESIS_HASH));
        assert!(!is_hash(&"A".repeat(64)), "uppercase is not the canonical shape");
        assert!(!is_hash(&"0".repeat(63)));
        assert!(!is_hash(&"g".repeat(64)));
    }

    #[test]
    fn constant_time_eq_is_just_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
