//! Content fingerprinting for the incremental warm fallback (DF-WARPFS-183).
//!
//! Git answers the "did this file change?" question authoritatively for
//! tracked files. Outside a git repository — and for untracked files, which
//! have no index baseline — the only honest answer comes from the bytes
//! themselves. The owner's hash-first directive: run the cheap
//! `(mtime, size)` stat pass first, and confirm with a strong content hash
//! ONLY the candidates whose stat fingerprint moved. A touch-only change
//! (same bytes, new mtime) hashes to the same digest and is skipped; a real
//! content edit hashes differently and is re-parsed.

use std::path::Path;

/// Blake3 digest of a byte slice, hex-encoded (64 chars).
#[must_use]
pub fn bytes_blake3_hex(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

/// Blake3 digest of a file's contents, hex-encoded. `None` when the file
/// cannot be read (permissions, I/O) — the caller must treat an unreadable
/// candidate as dirty (re-parse), never as clean.
#[must_use]
pub fn file_blake3_hex(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    Some(bytes_blake3_hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digest_is_stable_hex() {
        let h = bytes_blake3_hex(b"hello");
        assert_eq!(h.len(), 64, "blake3 hex digest is 64 chars");
        assert!(h.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(
            bytes_blake3_hex(b"hello"),
            h,
            "digest must be deterministic"
        );
    }

    #[test]
    fn different_content_different_digest() {
        assert_ne!(bytes_blake3_hex(b"a"), bytes_blake3_hex(b"b"));
        // Same length, different bytes — a size-only check would miss this.
        assert_ne!(bytes_blake3_hex(b"aaa"), bytes_blake3_hex(b"aab"));
    }

    #[test]
    fn same_content_same_digest_regardless_of_mtime() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("f.txt");
        std::fs::write(&p, b"stable bytes").unwrap();
        let h1 = file_blake3_hex(&p).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        // touch: identical bytes, later mtime.
        std::fs::write(&p, b"stable bytes").unwrap();
        let h2 = file_blake3_hex(&p).unwrap();
        assert_eq!(h1, h2, "touch-only must hash identically");
    }

    #[test]
    fn unreadable_file_is_none() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(file_blake3_hex(&dir.path().join("missing.txt")), None);
    }
}
