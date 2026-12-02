//! Desktop-side SSH connection and standalone runtime archive delivery.

mod askpass;
mod bridge;
pub(crate) mod catalog;
mod client;
pub(crate) mod inspection;
mod installation;

pub fn askpass_main() -> Option<i32> {
    askpass::run_if_requested()
}

use std::path::{Path, PathBuf};

use svode_install::InstallError;
use svode_install::archive::{
    DIGEST_RESOURCE, StandaloneTarget, VerifiedArchive, verify_standalone_archive,
};
use tauri::{AppHandle, Manager};

/// Passes the selected archive and its digest to the recipient after checking
/// the resource shipped with this Desktop build. Call after installation consent.
pub async fn deliver_standalone_archive(
    app: &AppHandle,
    archive: PathBuf,
    host_target: StandaloneTarget,
    deliver: impl FnOnce(VerifiedArchive<'_>) -> Result<(), InstallError> + Send + 'static,
) -> Result<(), InstallError> {
    let resources = app
        .path()
        .resource_dir()
        .map_err(|error| InstallError::new("ARCHIVE_DIGESTS_UNAVAILABLE", error.to_string()))?;
    let version = app.package_info().version.to_string();

    tauri::async_runtime::spawn_blocking(move || {
        deliver_from_build_resource(&resources, &version, &archive, host_target, deliver)
    })
    .await
    .map_err(|error| InstallError::new("ARCHIVE_DELIVERY_FAILED", error.to_string()))?
}

fn deliver_from_build_resource(
    resources: &Path,
    version: &str,
    archive: &Path,
    host_target: StandaloneTarget,
    deliver: impl FnOnce(VerifiedArchive<'_>) -> Result<(), InstallError>,
) -> Result<(), InstallError> {
    let digest_resource = resources.join(DIGEST_RESOURCE);
    let digests = std::fs::read(&digest_resource).map_err(|error| {
        InstallError::new(
            "ARCHIVE_DIGESTS_UNAVAILABLE",
            format!("Could not read {}: {error}", digest_resource.display()),
        )
    })?;
    let bytes = std::fs::read(archive).map_err(|error| {
        InstallError::new(
            "ARCHIVE_READ_FAILED",
            format!("Could not read {}: {error}", archive.display()),
        )
    })?;
    let verified = verify_standalone_archive(&digests, version, host_target, &bytes)?;
    deliver(verified)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const VERSION: &str = env!("CARGO_PKG_VERSION");
    const BYTES: &[u8] = b"abc";
    const DIGEST: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

    fn digests(version: &str, target: StandaloneTarget) -> Vec<serde_json::Value> {
        vec![serde_json::json!({ "version": version, "target": target.triple(), "sha256": DIGEST })]
    }

    #[test]
    fn delivers_the_verified_snapshot_even_if_the_selected_file_changes() {
        let resources = tempfile::tempdir().unwrap();
        let selected = tempfile::tempdir().unwrap();
        let archive = selected.path().join("selected.tar.gz");
        let target = StandaloneTarget::LinuxX64;
        fs::write(
            resources.path().join(DIGEST_RESOURCE),
            serde_json::to_vec(&digests(VERSION, target)).unwrap(),
        )
        .unwrap();
        // The resource beside the selected archive is never a trust input.
        fs::write(selected.path().join(DIGEST_RESOURCE), b"[]").unwrap();
        fs::write(&archive, BYTES).unwrap();

        let mut received = Vec::new();
        deliver_from_build_resource(resources.path(), VERSION, &archive, target, |verified| {
            fs::write(&archive, b"substituted").unwrap();
            received.push((verified.bytes().to_vec(), verified.sha256().to_owned()));
            Ok(())
        })
        .unwrap();

        assert_eq!(fs::read(archive).unwrap(), b"substituted");
        assert_eq!(received, [(BYTES.to_vec(), DIGEST.to_owned())]);
    }

    #[test]
    fn failed_checks_leave_the_recipient_empty() {
        let resources = tempfile::tempdir().unwrap();
        let archive = resources.path().join("selected.tar.gz");
        let digest_resource = resources.path().join(DIGEST_RESOURCE);
        let target = StandaloneTarget::LinuxX64;
        let good_table = serde_json::to_vec(&digests(VERSION, target)).unwrap();
        let mut received = Vec::new();
        let mut attempt = |expected| {
            let error = deliver_from_build_resource(
                resources.path(),
                VERSION,
                &archive,
                target,
                |verified| {
                    received.extend_from_slice(verified.bytes());
                    Ok(())
                },
            )
            .unwrap_err();
            assert_eq!(error.code, expected);
            assert!(received.is_empty());
        };

        fs::write(&archive, BYTES).unwrap();
        attempt("ARCHIVE_DIGESTS_UNAVAILABLE");
        for (table, expected) in [
            (b"[]".to_vec(), "ARCHIVE_DIGEST_MISSING"),
            (Vec::new(), "ARCHIVE_DIGESTS_INVALID"),
            (b"{".to_vec(), "ARCHIVE_DIGESTS_INVALID"),
            (
                serde_json::to_vec(&digests("0.0.0", target)).unwrap(),
                "ARCHIVE_DIGEST_MISSING",
            ),
            (
                serde_json::to_vec(&digests(VERSION, StandaloneTarget::MacArm64)).unwrap(),
                "ARCHIVE_DIGEST_MISSING",
            ),
        ] {
            fs::write(&digest_resource, table).unwrap();
            attempt(expected);
        }

        fs::write(&digest_resource, good_table).unwrap();
        fs::write(&archive, b"different").unwrap();
        attempt("ARCHIVE_DIGEST_MISMATCH");
        fs::remove_file(&archive).unwrap();
        attempt("ARCHIVE_READ_FAILED");
    }
}
