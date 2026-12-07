//! Trusted boot-session observation on the local host, not a bridge operation.

use svode_core::routines::boot_witness::LocalBootObservation;

use crate::identity::RuntimeHost;

#[derive(Debug, thiserror::Error)]
pub enum BootSessionReadError {
    #[error("A verified boot-session observation is unavailable on this platform")]
    UnsupportedPlatform,
    #[error("Could not read the local boot session: {0}")]
    Io(#[from] std::io::Error),
    #[error("The macOS boot-session query failed")]
    QueryFailed,
    #[error("The local boot-session identity is missing or invalid")]
    InvalidIdentity,
}

/// This takes the accepting host's identity, never a client-provided machine
/// or boot ID. The physical project and old-owner guard belongs to recovery.
pub fn observe_local_boot_session(
    host: &RuntimeHost,
) -> Result<LocalBootObservation, BootSessionReadError> {
    #[cfg(target_os = "macos")]
    {
        let id = read_macos_boot_session()?;
        LocalBootObservation::from_macos_read(host.identity().machine.id, id)
            .ok_or(BootSessionReadError::InvalidIdentity)
    }
    #[cfg(target_os = "linux")]
    {
        let id = read_linux_boot_id()?;
        LocalBootObservation::from_linux_read(host.identity().machine.id, id)
            .ok_or(BootSessionReadError::InvalidIdentity)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = host;
        Err(BootSessionReadError::UnsupportedPlatform)
    }
}

#[cfg(target_os = "macos")]
fn read_macos_boot_session() -> Result<uuid::Uuid, BootSessionReadError> {
    let output = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .env_clear()
        .stdin(std::process::Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(BootSessionReadError::QueryFailed);
    }
    parse_boot_session(&output.stdout)
}

#[cfg(target_os = "linux")]
fn read_linux_boot_id() -> Result<uuid::Uuid, BootSessionReadError> {
    // The kernel value is stable for a boot, unlike random/uuid. Never use
    // a caller path, environment override or an uptime-derived substitute.
    let bytes = std::fs::read("/proc/sys/kernel/random/boot_id")?;
    parse_boot_session(&bytes)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn parse_boot_session(bytes: &[u8]) -> Result<uuid::Uuid, BootSessionReadError> {
    let text = std::str::from_utf8(bytes.trim_ascii())
        .map_err(|_| BootSessionReadError::InvalidIdentity)?;
    if text.len() != 36 {
        return Err(BootSessionReadError::InvalidIdentity);
    }
    let uuid = uuid::Uuid::parse_str(text).map_err(|_| BootSessionReadError::InvalidIdentity)?;
    if uuid.is_nil() {
        return Err(BootSessionReadError::InvalidIdentity);
    }
    Ok(uuid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boot_session_parser_accepts_only_a_nonzero_kernel_uuid() {
        let text = b"67E55044-10B1-426F-9247-BB680E5FE0C8\n";
        let expected = parse_boot_session(text).unwrap();
        assert!(!expected.is_nil());
        assert_eq!(
            parse_boot_session(b"67e55044-10b1-426f-9247-bb680e5fe0c8\n").unwrap(),
            expected
        );
        for invalid in [
            b"".as_slice(),
            b"00000000-0000-0000-0000-000000000000\n",
            b"67E5504410B1426F9247BB680E5FE0C8",
            b"67E55044-10B1-426F-9247-BB680E5FE0C8\nextra",
            b"kern.bootsessionuuid: 67E55044-10B1-426F-9247-BB680E5FE0C8",
            b"67E55044-10B1-426F-9247-BB680E5FE0C\xff",
        ] {
            assert!(matches!(
                parse_boot_session(invalid),
                Err(BootSessionReadError::InvalidIdentity)
            ));
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn unverified_platform_has_no_observation() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        assert!(matches!(
            observe_local_boot_session(&host),
            Err(BootSessionReadError::UnsupportedPlatform)
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "requires native access to the read-only host kernel boot identity"]
    fn native_boot_session_is_readable_and_stable_across_reads() {
        let temp = tempfile::tempdir().unwrap();
        let host = RuntimeHost::open(temp.path()).unwrap();
        let before = observe_local_boot_session(&host).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let after = observe_local_boot_session(&host).unwrap();
        assert_eq!(before, after);
        #[cfg(target_os = "macos")]
        let direct = LocalBootObservation::from_macos_read(
            host.identity().machine.id,
            read_macos_boot_session().unwrap(),
        );
        #[cfg(target_os = "linux")]
        let direct = LocalBootObservation::from_linux_read(
            host.identity().machine.id,
            read_linux_boot_id().unwrap(),
        );
        assert_eq!(Some(after), direct);
    }
}
