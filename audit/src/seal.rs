//! Sealing a ledger with HMAC-SHA256.
//!
//! The hash chain proves that the *lines* were not edited relative to each other. It cannot
//! prove that the file was not truncated at the end (a shorter chain is still a valid chain),
//! that a trailing newline was not added, or that nobody re-chained the whole history from
//! scratch. A seal pins the file's exact byte length, its line count, and the last hash, then
//! signs all of that with a key that lives with the auditor — never with the gateway.
//!
//! The HMAC input is the file's bytes, exactly. The key file is read as bytes with a single
//! trailing newline (LF or CRLF) removed, so `openssl rand -hex 32 > key` works as expected
//! without the newline silently becoming part of the secret.

use std::path::Path;

use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{GENESIS_HASH, constant_time_eq, from_hex, is_hash, to_hex};

/// The only seal format version this tool writes or accepts.
pub const SEAL_VERSION: u32 = 1;
/// The only algorithm this tool writes or accepts. A seal naming another one is refused rather
/// than guessed at.
pub const SEAL_ALGORITHM: &str = "hmac-sha256";

/// The contents of a `.seal` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Seal {
    pub version: u32,
    pub algorithm: String,
    /// Exact byte length of the sealed file.
    pub bytes: u64,
    /// Number of ledger lines (trailing blank lines excluded).
    pub lines: u64,
    /// The `hash` of the last line, or 64 zeros for an empty ledger.
    pub last_hash: String,
    /// Lowercase hex HMAC-SHA256 of the file's bytes under the operator's key.
    pub hmac: String,
    /// When the seal was made, unix seconds. Informational: it is not covered by the HMAC
    /// (the signature is over the file, not over this metadata) and must not be trusted as a
    /// timestamp of anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
}

/// What a successful seal check established.
#[derive(Debug, Clone, Serialize)]
pub struct SealCheck {
    pub bytes: u64,
    pub lines: u64,
    pub last_hash: String,
    /// False only in the "metadata only" mode, which this CLI does not offer: a seal is a
    /// claim under a key, and checking it without the key would be theatre.
    pub hmac_verified: bool,
}

/// HMAC-SHA256 (RFC 2104) on top of `sha2`. Three lines of construction, so no extra crate.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK];
    let mut outer_pad = [0x5cu8; BLOCK];
    for i in 0..BLOCK {
        inner_pad[i] ^= block[i];
        outer_pad[i] ^= block[i];
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner);
    outer.finalize().into()
}

/// Read a key file: its bytes, minus one trailing line ending. An empty key is refused — a seal
/// under the empty key is a seal anyone can forge.
pub fn read_key_file(path: &Path) -> Result<Vec<u8>> {
    let mut key = std::fs::read(path)
        .with_context(|| format!("could not read the seal key {}", path.display()))?;
    if key.ends_with(b"\r\n") {
        key.truncate(key.len() - 2);
    } else if key.ends_with(b"\n") {
        key.truncate(key.len() - 1);
    }
    if key.is_empty() {
        return Err(anyhow!(
            "the seal key {} is empty (or only a newline); a seal under an empty key proves nothing",
            path.display()
        ));
    }
    Ok(key)
}

/// Build a seal for `file`. `lines` and `last_hash` come from the parsed ledger.
pub fn compute_seal(
    file: &[u8],
    lines: u64,
    last_hash: &str,
    key: &[u8],
    created_at: Option<i64>,
) -> Seal {
    Seal {
        version: SEAL_VERSION,
        algorithm: SEAL_ALGORITHM.to_string(),
        bytes: file.len() as u64,
        lines,
        last_hash: last_hash.to_string(),
        hmac: to_hex(&hmac_sha256(key, file)),
        created_at,
    }
}

/// Write a seal file as pretty JSON plus a newline, so a human can read and diff it.
pub fn write_seal(path: &Path, seal: &Seal) -> Result<()> {
    let mut text = serde_json::to_string_pretty(seal).context("could not serialise the seal")?;
    text.push('\n');
    std::fs::write(path, text)
        .with_context(|| format!("could not write the seal {}", path.display()))
}

/// Read and parse a seal file.
pub fn read_seal(path: &Path) -> Result<Seal> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("could not read the seal {}", path.display()))?;
    let seal: Seal = serde_json::from_slice(&bytes)
        .with_context(|| format!("{} is not a seal file (invalid JSON)", path.display()))?;
    Ok(seal)
}

/// Check a seal against the file it claims to cover.
///
/// `actual_lines` is the ledger's line count and `actual_last_hash` its last hash (or genesis).
/// `actual_last_hash` is `None` when the chain did not verify, in which case the last-hash
/// comparison is skipped: the chain break is the more useful finding and is reported by the
/// caller.
pub fn check_seal(
    seal: &Seal,
    file: &[u8],
    key: &[u8],
    actual_lines: u64,
    actual_last_hash: Option<&str>,
) -> Result<SealCheck> {
    if seal.version != SEAL_VERSION {
        return Err(anyhow!(
            "unsupported seal version {}: this tool understands version {}",
            seal.version,
            SEAL_VERSION
        ));
    }
    if seal.algorithm != SEAL_ALGORITHM {
        return Err(anyhow!(
            "unsupported seal algorithm {:?}: this tool understands {SEAL_ALGORITHM:?}",
            seal.algorithm
        ));
    }
    if !is_hash(&seal.last_hash) {
        return Err(anyhow!(
            "the seal's last_hash is not 64 lowercase hex characters: {:?}",
            seal.last_hash
        ));
    }
    let claimed = from_hex(&seal.hmac)
        .ok_or_else(|| anyhow!("the seal's hmac is not lowercase hex: {:?}", seal.hmac))?;
    if claimed.len() != 32 {
        return Err(anyhow!("the seal's hmac is not a 32-byte SHA-256 tag"));
    }
    if seal.bytes != file.len() as u64 {
        return Err(anyhow!(
            "seal mismatch: the file is {} bytes, the seal covers {} (the file was truncated or extended)",
            file.len(),
            seal.bytes
        ));
    }
    if seal.lines != actual_lines {
        return Err(anyhow!(
            "seal mismatch: the file has {actual_lines} line(s), the seal covers {}",
            seal.lines
        ));
    }
    if let Some(actual) = actual_last_hash {
        if seal.last_hash != actual {
            return Err(anyhow!(
                "seal mismatch: the file now ends with hash {actual}, the seal pinned {}",
                seal.last_hash
            ));
        }
    }
    let expected = hmac_sha256(key, file);
    if !constant_time_eq(&expected, &claimed) {
        return Err(anyhow!(
            "seal mismatch: HMAC does not match the key (expected {}, found {})",
            to_hex(&expected),
            seal.hmac
        ));
    }
    Ok(SealCheck {
        bytes: seal.bytes,
        lines: seal.lines,
        last_hash: seal.last_hash.clone(),
        hmac_verified: true,
    })
}

/// The last hash an empty ledger has, exported for the seal writer's callers.
pub fn empty_head() -> &'static str {
    GENESIS_HASH
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_matches_rfc_4231_case_1() {
        let key = [0x0bu8; 20];
        let data = b"Hi There";
        assert_eq!(
            to_hex(&hmac_sha256(&key, data)),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // A long key is hashed first; RFC 4231 case 6.
        let long_key = [0xaau8; 131];
        let message = b"Test Using Larger Than Block-Size Key - Hash Key First";
        assert_eq!(
            to_hex(&hmac_sha256(&long_key, message)),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    fn temp_path(name: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "orbitd-audit-test-{}-{}-{name}",
            std::process::id(),
            unique
        ))
    }

    #[test]
    fn a_seal_round_trips_and_a_changed_byte_is_caught() {
        let key = b"operator secret";
        let file = b"line one\nline two\n";
        let seal = compute_seal(file, 2, &"a".repeat(64), key, Some(1_700_000_000));
        assert_eq!(seal.version, SEAL_VERSION);
        assert_eq!(seal.algorithm, "hmac-sha256");
        assert_eq!(seal.bytes, file.len() as u64);
        assert_eq!(seal.lines, 2);

        // Write it and read it back, so the on-disk format is exercised too.
        let path = temp_path("seal");
        write_seal(&path, &seal).unwrap();
        let read = read_seal(&path).unwrap();
        assert_eq!(read.hmac, seal.hmac);
        std::fs::remove_file(&path).ok();

        let check = check_seal(&read, file, key, 2, Some(&"a".repeat(64))).unwrap();
        assert!(check.hmac_verified);
        assert_eq!(check.bytes, file.len() as u64);

        // Same length, one byte different: only the HMAC can see this.
        let mut changed = file.to_vec();
        changed[0] = b'L';
        let error = check_seal(&read, &changed, key, 2, Some(&"a".repeat(64))).unwrap_err();
        assert!(error.to_string().contains("HMAC"), "{error}");
    }

    #[test]
    fn a_seal_catches_truncation_and_the_wrong_key() {
        let key = b"operator secret";
        let file = b"line one\nline two\nline three\n";
        let seal = compute_seal(file, 3, &"b".repeat(64), key, None);

        // Truncation changes the byte count, the line count and the last hash.
        let truncated = b"line one\nline two\n";
        let error = check_seal(&seal, truncated, key, 2, Some(&"b".repeat(64))).unwrap_err();
        assert!(error.to_string().contains("bytes"), "{error}");

        // A different key cannot produce the same tag.
        let error = check_seal(&seal, file, b"other key", 3, Some(&"b".repeat(64))).unwrap_err();
        assert!(error.to_string().contains("HMAC"), "{error}");

        // A moved last hash is refused before the HMAC is even consulted.
        let error = check_seal(&seal, file, key, 3, Some(&"c".repeat(64))).unwrap_err();
        assert!(error.to_string().contains("ends with hash"), "{error}");
    }

    #[test]
    fn an_empty_ledger_can_be_sealed() {
        let seal = compute_seal(b"", 0, GENESIS_HASH, b"k", None);
        assert_eq!(seal.lines, 0);
        assert_eq!(seal.last_hash, GENESIS_HASH);
        check_seal(&seal, b"", b"k", 0, Some(GENESIS_HASH)).unwrap();
        assert_eq!(empty_head(), GENESIS_HASH);
    }

    #[test]
    fn the_key_file_loses_exactly_one_trailing_newline() {
        let path = temp_path("key");
        std::fs::write(&path, b"secret\n").unwrap();
        assert_eq!(read_key_file(&path).unwrap(), b"secret");
        std::fs::write(&path, b"secret\r\n").unwrap();
        assert_eq!(read_key_file(&path).unwrap(), b"secret");
        // A newline inside the key is part of the key; only the line ending goes.
        std::fs::write(&path, b"sec\nret\n").unwrap();
        assert_eq!(read_key_file(&path).unwrap(), b"sec\nret");
        std::fs::write(&path, b"\n").unwrap();
        assert!(read_key_file(&path).is_err());
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn a_seal_naming_an_unknown_algorithm_is_refused() {
        let seal = Seal {
            version: SEAL_VERSION,
            algorithm: "md5".to_string(),
            bytes: 0,
            lines: 0,
            last_hash: GENESIS_HASH.to_string(),
            hmac: "0".repeat(64),
            created_at: None,
        };
        assert!(check_seal(&seal, b"", b"k", 0, None).is_err());
    }
}
