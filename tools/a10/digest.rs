//! SHA-256 evidence for the A10 harness.
use sha2::{Digest, Sha256};
use std::{fs::File, io, path::Path};

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn file_sha256(path: &Path) -> io::Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut File::open(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_evidence_tracks_changes_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cli");
        assert!(file_sha256(&path).is_err());
        let mut bytes = vec![42; 65_537];
        for last in [0, 1] {
            *bytes.last_mut().unwrap() = last;
            std::fs::write(&path, &bytes).unwrap();
            assert_eq!(file_sha256(&path).unwrap(), sha256(&bytes));
        }
    }
}
