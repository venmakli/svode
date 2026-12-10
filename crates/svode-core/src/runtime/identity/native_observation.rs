//! Read-only kernel boot identity for Routine recovery. No persisted
//! installation state or operational authority is established here.

use std::{fmt, num::NonZeroU64};

use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeBootPlatform {
    Macos,
    Linux,
    Windows,
}

/// A kernel boot observation from the trusted read-only OS source. The
/// sample is for in-process Routine witnesses, never for diagnostic output
/// or client input. Windows supplies uptime, not a stable generation ID.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NativeBootSession(NativeBootSample);

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeBootSample {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Macos(Uuid),
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Linux(Uuid),
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsUptime(NonZeroU64),
}

impl fmt::Debug for NativeBootSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeBootSession")
            .field("platform", &self.platform())
            .finish_non_exhaustive()
    }
}

impl NativeBootSession {
    pub fn platform(&self) -> NativeBootPlatform {
        match self.0 {
            NativeBootSample::Macos(_) => NativeBootPlatform::Macos,
            NativeBootSample::Linux(_) => NativeBootPlatform::Linux,
            NativeBootSample::WindowsUptime(_) => NativeBootPlatform::Windows,
        }
    }

    /// The canonical UUID for Unix Routine boot witnesses.
    pub fn kernel_uuid(&self) -> Option<Uuid> {
        match self.0 {
            NativeBootSample::Macos(id) | NativeBootSample::Linux(id) => Some(id),
            NativeBootSample::WindowsUptime(_) => None,
        }
    }

    pub fn windows_uptime_ms(&self) -> Option<NonZeroU64> {
        match self.0 {
            NativeBootSample::WindowsUptime(ms) => Some(ms),
            _ => None,
        }
    }
}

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

/// Read the current kernel boot session independently of persisted state.
pub fn read_native_boot_session() -> Result<NativeBootSession, BootSessionReadError> {
    #[cfg(target_os = "macos")]
    {
        Ok(NativeBootSession(NativeBootSample::Macos(
            read_macos_boot_session()?,
        )))
    }
    #[cfg(target_os = "linux")]
    {
        Ok(NativeBootSession(NativeBootSample::Linux(
            read_linux_boot_id()?,
        )))
    }
    #[cfg(windows)]
    {
        // SAFETY: GetTickCount64 takes no arguments and reads a kernel
        // counter. It needs no privileges or process/installation state.
        let uptime = unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() };
        let sample = NonZeroU64::new(uptime).ok_or(BootSessionReadError::InvalidIdentity)?;
        Ok(NativeBootSession(NativeBootSample::WindowsUptime(sample)))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        Err(BootSessionReadError::UnsupportedPlatform)
    }
}

#[cfg(target_os = "macos")]
fn read_macos_boot_session() -> Result<Uuid, BootSessionReadError> {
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
fn read_linux_boot_id() -> Result<Uuid, BootSessionReadError> {
    // Stable throughout the boot. Never use a caller path, environment
    // override, wall clock or an uptime-derived substitute.
    let bytes = std::fs::read("/proc/sys/kernel/random/boot_id")?;
    parse_boot_session(&bytes)
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn parse_boot_session(bytes: &[u8]) -> Result<Uuid, BootSessionReadError> {
    let text = std::str::from_utf8(bytes.trim_ascii())
        .map_err(|_| BootSessionReadError::InvalidIdentity)?;
    if text.len() != 36 {
        return Err(BootSessionReadError::InvalidIdentity);
    }
    let uuid = Uuid::parse_str(text).map_err(|_| BootSessionReadError::InvalidIdentity)?;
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

    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    #[test]
    fn unverified_native_sources_refuse_without_a_fallback() {
        assert!(matches!(
            read_native_boot_session(),
            Err(BootSessionReadError::UnsupportedPlatform)
        ));
    }

    #[cfg(windows)]
    #[test]
    fn native_windows_uptime_is_positive_and_nondecreasing() {
        let before = read_native_boot_session().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(250));
        let after = read_native_boot_session().unwrap();
        assert_eq!(before.platform(), NativeBootPlatform::Windows);
        assert_eq!(after.platform(), NativeBootPlatform::Windows);
        assert!(before.kernel_uuid().is_none());
        assert!(after.kernel_uuid().is_none());
        assert!(after.windows_uptime_ms().unwrap() >= before.windows_uptime_ms().unwrap());
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "requires native access to the read-only host kernel"]
    fn native_observations_are_stable_and_leave_isolated_home_untouched() {
        use std::{fs, path::PathBuf, process::Command};

        const CHILD: &str = "SVODE_NATIVE_IDENTITY_ISOLATED_HOME";
        if let Some(home) = std::env::var_os(CHILD) {
            let home = PathBuf::from(home);
            assert_eq!(home.file_name().unwrap(), "home");
            assert!(home.parent().unwrap().starts_with(std::env::temp_dir()));
            assert_eq!(
                std::env::var_os("HOME").unwrap().as_os_str(),
                home.as_os_str()
            );
            assert_eq!(fs::read_dir(&home).unwrap().count(), 0);
            assert_eq!(
                std::env::var_os("XDG_CONFIG_HOME").unwrap().as_os_str(),
                home.join("config").as_os_str()
            );
            let boot = read_native_boot_session().unwrap();
            assert_eq!(boot, read_native_boot_session().unwrap());
            assert!(!boot.kernel_uuid().unwrap().is_nil());
            assert!(boot.windows_uptime_ms().is_none());

            assert_eq!(fs::read_dir(&home).unwrap().count(), 0);

            // Old installs can lack a stored identity, or contain an
            // unreadable record. The native source must not load, repair or
            // rebind the latter either. Keep the malformed record strictly
            // inside the isolated home.
            #[cfg(target_os = "macos")]
            let config = home.join("Library/Application Support/app.svode.desktop");
            #[cfg(target_os = "linux")]
            let config = home.join("config/app.svode.desktop");
            fs::create_dir_all(&config).unwrap();
            let marker = config.join("runtime-identity.json");
            fs::write(&marker, b"unreadable isolated identity marker").unwrap();
            assert_eq!(read_native_boot_session().unwrap(), boot);
            assert_eq!(
                fs::read(marker).unwrap(),
                b"unreadable isolated identity marker"
            );
            assert_eq!(fs::read_dir(config).unwrap().count(), 1);
            assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir(&home).unwrap();
        let config = home.join("config");
        let data = home.join("data");
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::identity::native_observation::tests::native_observations_are_stable_and_leave_isolated_home_untouched",
                "--ignored",
            ])
            .env(CHILD, &home)
            .env("HOME", &home)
            .env("CFFIXED_USER_HOME", &home)
            .env("XDG_CONFIG_HOME", &config)
            .env("XDG_DATA_HOME", &data)
            .env("XDG_CACHE_HOME", home.join("cache"))
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(fs::read_dir(&home).unwrap().count(), 1);
        assert!(!data.exists());
        assert!(!home.join("cache").exists());
        #[cfg(target_os = "macos")]
        let installed_config = home.join("Library/Application Support/app.svode.desktop");
        #[cfg(target_os = "linux")]
        let installed_config = config.join("app.svode.desktop");
        assert_eq!(
            fs::read(installed_config.join("runtime-identity.json")).unwrap(),
            b"unreadable isolated identity marker"
        );
        assert_eq!(fs::read_dir(installed_config).unwrap().count(), 1);
    }
}
