//! Desktop-side SSH connection and standalone runtime archive delivery.

mod askpass;
mod bridge;
pub(crate) mod catalog;
mod client;
pub(crate) mod inspection;
mod installation;
pub(crate) mod machines;

/// The linked-session client joins an already serving saved machine; it
/// never consumes a prepared artifact-opening channel or starts a service.
pub(crate) fn linked_session_connector(
    app: tauri::AppHandle,
    host: &svode_runtime::identity::RuntimeHost,
    machine: uuid::Uuid,
) -> crate::runtime::remote::copy::CopyConnector {
    bridge::reconnect_connector(
        app,
        svode_core::runtime::identity::DeviceIdentity {
            id: host.identity().owner().device_id,
            name: host.identity().machine.name.clone(),
        },
        machine,
    )
}

/// Quote the build-owned POSIX script as a single remote shell argument.
fn quote_script(script: &str) -> String {
    format!("'{}'", script.replace('\'', "'\"'\"'"))
}

/// The installed path may still use the previous server name. Do not try
/// another executable after a failed exec of the selected name.
fn server_command(prefix: &'static str, arguments: &'static str) -> String {
    let script = format!(
        "{}\nselect_server \"$HOME/.svode/current/bin\"\n{prefix}exec \"$server\" {arguments}",
        svode_install::SELECT_SERVER_SH,
    );
    format!("/bin/sh -c {}", quote_script(&script))
}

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

    #[cfg(unix)]
    #[test]
    fn fixed_ssh_commands_use_the_canonical_or_legacy_only_installed_server() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        use std::process::Command;
        use svode_install::{LEGACY_SERVER_BINARY, SERVER_BINARY};

        let home = tempfile::tempdir().unwrap();
        let binaries = home.path().join(".svode/current/bin");
        fs::create_dir_all(&binaries).unwrap();
        let canonical = binaries.join(SERVER_BINARY);
        let legacy = binaries.join(LEGACY_SERVER_BINARY);
        let fixture = |path: &Path| {
            fs::write(path, "#!/bin/sh\nprintf '%s\\n' \"${0##*/}\" \"$@\"\n").unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let run = |command: &str| {
            Command::new("/bin/sh")
                .args(["-c", command])
                .env("HOME", home.path())
                .output()
                .unwrap()
        };
        let confirm = "standalone-0.0.11:abc/42";
        let check_commands = |name: &str| {
            for (command, expected) in [
                (bridge::command(false), format!("{name}\nstdio-bridge\n")),
                (
                    bridge::command(true),
                    format!("{name}\nstdio-bridge\n--join-only\n"),
                ),
                (
                    installation::status_command(),
                    format!("SVODE-UPDATE-STATUS-1\n{name}\nstatus\n"),
                ),
                (
                    installation::update_command(confirm).unwrap(),
                    format!("{name}\nupdate\n--confirm\n{confirm}\n"),
                ),
            ] {
                let output = run(&command);
                assert!(output.status.success(), "{command}: {output:?}");
                assert_eq!(String::from_utf8(output.stdout).unwrap(), expected);
            }
        };
        fixture(&legacy);
        check_commands(LEGACY_SERVER_BINARY);
        fixture(&canonical);
        check_commands(SERVER_BINARY);
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!run(&bridge::command(true)).status.success());
        fs::remove_file(&canonical).unwrap();
        symlink("missing", &canonical).unwrap();
        assert!(!run(&bridge::command(true)).status.success());
        fs::remove_file(&canonical).unwrap();
        fixture(&canonical);
        fs::remove_file(&legacy).unwrap();
        symlink(SERVER_BINARY, legacy).unwrap();
        check_commands(SERVER_BINARY);
        let output =
            run(r#"exec "$HOME/.svode/current/bin/svode-remote-agent" stdio-bridge --join-only"#);
        assert!(output.status.success());
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!("{LEGACY_SERVER_BINARY}\nstdio-bridge\n--join-only\n")
        );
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
