//! Content checksums for the two services: QuickXorHash for Microsoft libraries and
//! SHA-256 for ShareCraft libraries (D251). A connection names its kind in the catalog.

use crate::remote::HashKind;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

/// Hashes a file on disk. Returns its size and its hash in the form `kind` uses:
/// base64 for QuickXorHash, lowercase hex for SHA-256.
pub fn hash_file(kind: HashKind, path: &Path) -> std::io::Result<(u64, String)> {
    match kind {
        HashKind::QuickXor => crate::quickxor::hash_file(path),
        HashKind::Sha256 => {
            let mut f = std::fs::File::open(path)?;
            let mut h = Sha256::new();
            let mut len = 0u64;
            let mut buf = vec![0u8; 1 << 16];
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                len += n as u64;
            }
            let hex = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
            Ok((len, hex))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file_with(bytes: &[u8]) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.bin");
        std::fs::write(&path, bytes).unwrap();
        (dir, path)
    }

    #[test]
    fn sha256_and_quickxor_of_known_bytes() {
        let (_d, empty) = file_with(b"");
        assert_eq!(
            hash_file(HashKind::Sha256, &empty).unwrap(),
            (0, "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string())
        );
        assert_eq!(
            hash_file(HashKind::QuickXor, &empty).unwrap(),
            (0, "AAAAAAAAAAAAAAAAAAAAAAAAAAA=".to_string())
        );

        let (_d, abc) = file_with(b"abc");
        assert_eq!(
            hash_file(HashKind::Sha256, &abc).unwrap(),
            (3, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string())
        );
        assert_eq!(
            hash_file(HashKind::QuickXor, &abc).unwrap(),
            (3, crate::quickxor::hash_bytes(b"abc"))
        );
    }

    #[test]
    fn sha256_reads_large_files_in_chunks() {
        use sha2::{Digest, Sha256};
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let (_d, big) = file_with(&data);
        let want: String = Sha256::digest(&data).iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hash_file(HashKind::Sha256, &big).unwrap(), (data.len() as u64, want));
    }

    #[test]
    fn hash_kind_names_round_trip() {
        assert_eq!(HashKind::parse(HashKind::QuickXor.as_str()), Some(HashKind::QuickXor));
        assert_eq!(HashKind::parse(HashKind::Sha256.as_str()), Some(HashKind::Sha256));
        assert_eq!(HashKind::parse("md5"), None);
    }
}
