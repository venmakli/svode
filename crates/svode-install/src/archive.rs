//! The archive trust data travels in the client build. The selected archive
//! can come from a download or a local file.

use std::collections::HashSet;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::InstallError;

/// Resource filename in the Desktop installer.
pub const DIGEST_RESOURCE: &str = "standalone-digests.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
pub enum StandaloneTarget {
    #[serde(rename = "aarch64-apple-darwin")]
    MacArm64,
    #[serde(rename = "x86_64-apple-darwin")]
    MacX64,
    #[serde(rename = "x86_64-unknown-linux-gnu")]
    LinuxX64,
}

impl StandaloneTarget {
    pub fn triple(self) -> &'static str {
        match self {
            Self::MacArm64 => "aarch64-apple-darwin",
            Self::MacX64 => "x86_64-apple-darwin",
            Self::LinuxX64 => "x86_64-unknown-linux-gnu",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DigestRecord {
    version: String,
    target: StandaloneTarget,
    sha256: String,
}

/// Send these same bytes and this digest to the host installer.
#[derive(Debug)]
pub struct VerifiedArchive<'a> {
    bytes: &'a [u8],
    sha256: String,
}

impl<'a> VerifiedArchive<'a> {
    pub fn bytes(&self) -> &'a [u8] {
        self.bytes
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }
}

/// Verifies the exact archive bytes using an independent client build
/// resource for the client's product version and the host's target.
pub fn verify_standalone_archive<'a>(
    trusted_digests: &[u8],
    client_version: &str,
    target: StandaloneTarget,
    archive: &'a [u8],
) -> Result<VerifiedArchive<'a>, InstallError> {
    let records: Vec<DigestRecord> =
        serde_json::from_slice(trusted_digests).map_err(invalid_digests)?;
    let mut keys = HashSet::with_capacity(records.len());
    let mut matching = None;
    for record in &records {
        if record.sha256.len() != 64 || !record.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(invalid_digests("expected 64 hexadecimal digits"));
        }
        if !keys.insert((record.version.as_str(), record.target)) {
            return Err(invalid_digests(
                "duplicate digest for one version and target",
            ));
        }
        if record.version == client_version && record.target == target {
            matching = Some(record);
        }
    }
    let Some(record) = matching else {
        return Err(InstallError::new(
            "ARCHIVE_DIGEST_MISSING",
            format!(
                "No trusted digest for Svode {client_version} on {}",
                target.triple()
            ),
        ));
    };
    let sha256 = format!("{:x}", Sha256::digest(archive));
    if !sha256.eq_ignore_ascii_case(&record.sha256) {
        return Err(InstallError::new(
            "ARCHIVE_DIGEST_MISMATCH",
            format!(
                "Archive SHA-256 does not match Svode {client_version} on {}",
                target.triple()
            ),
        ));
    }
    Ok(VerifiedArchive {
        bytes: archive,
        sha256,
    })
}

fn invalid_digests(detail: impl std::fmt::Display) -> InstallError {
    InstallError::new(
        "ARCHIVE_DIGESTS_INVALID",
        format!("Invalid Svode standalone digest resource: {detail}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VERSION: &str = "0.0.12";
    const MAC_TARGET: StandaloneTarget = StandaloneTarget::MacArm64;
    const MAC_BYTES: &[u8] = b"hello world";
    const MAC_SHA: &str = "b94d27b9934d3e08a52e52d7da7dabfac484efe37a5380ee9088f7ace2efcde9";
    const LINUX_BYTES: &[u8] = b"abc";
    const LINUX_SHA: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn verify(
        manifest: serde_json::Value,
        version: &str,
        target: StandaloneTarget,
        bytes: &[u8],
    ) -> Result<(), InstallError> {
        let verified = verify_standalone_archive(
            &serde_json::to_vec(&manifest).unwrap(),
            version,
            target,
            bytes,
        )?;
        assert!(std::ptr::eq(verified.bytes(), bytes));
        Ok(())
    }

    #[test]
    fn one_clients_version_and_target_authorize_only_the_matching_bytes() {
        let manifest = json!([
            { "version": VERSION, "target": "aarch64-apple-darwin", "sha256": MAC_SHA },
            { "version": VERSION, "target": "x86_64-unknown-linux-gnu", "sha256": LINUX_SHA },
        ]);
        verify(manifest.clone(), VERSION, MAC_TARGET, MAC_BYTES).unwrap();
        verify(
            manifest.clone(),
            VERSION,
            StandaloneTarget::LinuxX64,
            LINUX_BYTES,
        )
        .unwrap();
        for bytes in [b"Hello world".as_slice(), LINUX_BYTES] {
            assert_eq!(
                verify(manifest.clone(), VERSION, MAC_TARGET, bytes)
                    .unwrap_err()
                    .code,
                "ARCHIVE_DIGEST_MISMATCH",
            );
        }
        assert_eq!(
            verify(manifest.clone(), "0.0.11", MAC_TARGET, MAC_BYTES)
                .unwrap_err()
                .code,
            "ARCHIVE_DIGEST_MISSING",
        );
        assert_eq!(
            verify(manifest, VERSION, StandaloneTarget::MacX64, MAC_BYTES)
                .unwrap_err()
                .code,
            "ARCHIVE_DIGEST_MISSING",
        );
    }

    #[test]
    fn an_empty_malformed_or_ambiguous_build_resource_cannot_authorize_an_archive() {
        let record =
            json!({ "version": VERSION, "target": "aarch64-apple-darwin", "sha256": MAC_SHA });
        for manifest in [
            json!([record.clone(), record.clone()]),
            json!([{ "version": VERSION, "target": "aarch64-apple-darwin", "sha256": "incomplete" }]),
            json!([record, { "version": VERSION, "target": "x86_64-unknown-linux-gnu", "sha256": "incomplete" }]),
            json!({ "sha256": MAC_SHA }),
        ] {
            assert_eq!(
                verify(manifest, VERSION, MAC_TARGET, MAC_BYTES)
                    .unwrap_err()
                    .code,
                "ARCHIVE_DIGESTS_INVALID",
            );
        }
        assert_eq!(
            verify(json!([]), VERSION, MAC_TARGET, MAC_BYTES)
                .unwrap_err()
                .code,
            "ARCHIVE_DIGEST_MISSING",
        );
    }

    #[test]
    #[ignore = "requires standalone archives and trust data built in this run"]
    fn verifies_the_standalone_build_artifacts() {
        let archives = std::path::PathBuf::from(std::env::var_os("SVODE_TEST_ARCHIVES").unwrap());
        let manifest =
            std::fs::read(std::env::var_os("SVODE_TEST_ARCHIVE_DIGESTS").unwrap()).unwrap();
        let records: Vec<DigestRecord> = serde_json::from_slice(&manifest).unwrap();
        assert!(!records.is_empty());
        for record in &records {
            assert_eq!(record.version, crate::VERSION);
            let filename = format!("svode-{}-{}.tar.gz", record.version, record.target.triple());
            let archive = std::fs::read(archives.join(filename)).unwrap();
            for expected in &records {
                let result =
                    verify_standalone_archive(&manifest, crate::VERSION, expected.target, &archive);
                if expected.target == record.target {
                    let verified = result.unwrap();
                    assert_eq!(verified.sha256(), record.sha256);
                    assert!(std::ptr::eq(verified.bytes(), archive.as_slice()));
                } else {
                    assert_eq!(result.unwrap_err().code, "ARCHIVE_DIGEST_MISMATCH");
                }
            }
        }
    }
}
