//! Read-only native identity sources shared by Routine recovery and the
//! local installation guard. They do not open an installation, establish
//! package provenance, prove process cessation or authorize work.

use std::fmt;

use sha2::{Digest, Sha256};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NativeBootPlatform {
    Macos,
    Linux,
}

/// A kernel boot session observed directly on this OS. Only the trusted
/// source constructs it; the unredacted UUID is needed by existing Routine
/// receipts, not by diagnostic output or client input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NativeBootSession {
    platform: NativeBootPlatform,
    id: Uuid,
}

impl fmt::Debug for NativeBootSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeBootSession")
            .field("platform", &self.platform)
            .finish_non_exhaustive()
    }
}

impl NativeBootSession {
    pub fn platform(&self) -> NativeBootPlatform {
        self.platform
    }

    /// The canonical UUID for existing in-process Routine boot witnesses.
    pub fn kernel_uuid(&self) -> Uuid {
        self.id
    }

    /// The digest for a local installation observation, distinct from the
    /// persisted Routine UUID representation and from host/account digests.
    pub fn digest(&self) -> NativeBootDigest {
        let domain = match self.platform {
            NativeBootPlatform::Macos => b"app.svode.install.boot.macos.v1".as_slice(),
            NativeBootPlatform::Linux => b"app.svode.install.boot.linux.v1".as_slice(),
        };
        NativeBootDigest {
            platform: self.platform,
            generation_sha256: digest(domain, self.id.as_bytes()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeBootDigest {
    pub platform: NativeBootPlatform,
    pub generation_sha256: String,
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

/// Read the current kernel boot session. The installation owner must read it
/// only at its own verified retirement boundary; this source knows nothing
/// about a journal, a RuntimeHost or an installation directory.
pub fn read_native_boot_session() -> Result<NativeBootSession, BootSessionReadError> {
    #[cfg(target_os = "macos")]
    {
        Ok(NativeBootSession {
            platform: NativeBootPlatform::Macos,
            id: read_macos_boot_session()?,
        })
    }
    #[cfg(target_os = "linux")]
    {
        Ok(NativeBootSession {
            platform: NativeBootPlatform::Linux,
            id: read_linux_boot_id()?,
        })
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeHostAccountDigests {
    pub host_identity_sha256: String,
    pub account_identity_sha256: String,
}

#[derive(Debug, thiserror::Error)]
pub enum NativeHostAccountReadError {
    #[error("A verified installation identity observation is unavailable on this platform")]
    UnsupportedPlatform,
    #[error("Cannot identify the machine or its operating-system account: {0}")]
    Platform(std::io::Error),
    #[error("The native machine or operating-system account identity is invalid")]
    InvalidIdentity,
}

/// Observe the existing native machine UUID and effective account through
/// the same OS source as RuntimeIdentity, without loading, ensuring or
/// rebinding any persisted installation identity. No path is accepted and
/// no user files are opened or written. The boot source is separate so the
/// owner cannot accidentally arm a reboot before retirement.
pub fn read_native_host_account() -> Result<NativeHostAccountDigests, NativeHostAccountReadError> {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let platform = super::platform::identity().map_err(NativeHostAccountReadError::Platform)?;
        host_account_digests(&platform)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(NativeHostAccountReadError::UnsupportedPlatform)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux", test))]
fn host_account_digests(
    platform: &super::PlatformIdentity,
) -> Result<NativeHostAccountDigests, NativeHostAccountReadError> {
    if platform.machine.is_nil() || platform.account.is_empty() {
        return Err(NativeHostAccountReadError::InvalidIdentity);
    }
    Ok(NativeHostAccountDigests {
        host_identity_sha256: digest(b"app.svode.install.host.v1", platform.machine.as_bytes()),
        account_identity_sha256: digest(b"app.svode.install.account.v1", &platform.account),
    })
}

fn digest(domain: &[u8], bytes: &[u8]) -> String {
    let mut fingerprint = Sha256::new();
    fingerprint.update(domain);
    fingerprint.update([0u8]);
    fingerprint.update(bytes);
    format!("{:x}", fingerprint.finalize())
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

    #[test]
    fn native_digests_use_distinct_domains_and_canonical_bytes() {
        let machine = parse_boot_session(b"67E55044-10B1-426F-9247-BB680E5FE0C8").unwrap();
        let mut platform = super::super::PlatformIdentity {
            machine,
            account: 1000u32.to_be_bytes().to_vec(),
            hostname: "test-host".into(),
        };
        let pair = host_account_digests(&platform).unwrap();
        assert_eq!(
            pair.host_identity_sha256,
            "920939d6f8f1c9714e4abdcfc5986d669f86b5c72626d93c17a79ac1f921a16d"
        );
        assert_eq!(
            pair.account_identity_sha256,
            "6cfaaff4c6947b36c2cbb2ed7ec2d867c2290c16505da1ebbd71e167f8c7c903"
        );

        let mac = NativeBootSession {
            platform: NativeBootPlatform::Macos,
            id: machine,
        };
        let linux = NativeBootSession {
            platform: NativeBootPlatform::Linux,
            id: machine,
        };
        assert_eq!(
            mac.digest().generation_sha256,
            "892a100865cb0dc9c3075ecdc24483812083ff4022eecb0f59acc821a7413e16"
        );
        assert_eq!(
            linux.digest().generation_sha256,
            "55067cb75ef1fbe2962ef6652413a209297de6c88cf25d5240341ef7a95b68c7"
        );
        assert_eq!(mac.digest().platform, NativeBootPlatform::Macos);
        assert_eq!(linux.digest().platform, NativeBootPlatform::Linux);
        assert_eq!(
            NativeBootSession {
                platform: NativeBootPlatform::Macos,
                id: parse_boot_session(b"67e55044-10b1-426f-9247-bb680e5fe0c8").unwrap(),
            }
            .digest(),
            mac.digest()
        );
        assert!(!format!("{mac:?}").contains(&machine.to_string()));
        assert_ne!(pair.host_identity_sha256, mac.digest().generation_sha256);

        // The observed hostname is display-only and never part of the proof.
        platform.hostname = "renamed".into();
        assert_eq!(host_account_digests(&platform).unwrap(), pair);
        platform.account = 1001u32.to_be_bytes().to_vec();
        let different_account = host_account_digests(&platform).unwrap();
        assert_eq!(
            different_account.host_identity_sha256,
            pair.host_identity_sha256
        );
        assert_ne!(
            different_account.account_identity_sha256,
            pair.account_identity_sha256
        );
        platform.machine = Uuid::from_u128(1);
        let different_host = host_account_digests(&platform).unwrap();
        assert_ne!(
            different_host.host_identity_sha256,
            pair.host_identity_sha256
        );
        assert_eq!(
            different_host.account_identity_sha256,
            different_account.account_identity_sha256
        );
        platform.machine = Uuid::nil();
        assert!(matches!(
            host_account_digests(&platform),
            Err(NativeHostAccountReadError::InvalidIdentity)
        ));
        platform.machine = machine;
        platform.account.clear();
        assert!(matches!(
            host_account_digests(&platform),
            Err(NativeHostAccountReadError::InvalidIdentity)
        ));
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    #[test]
    fn unverified_native_sources_refuse_without_a_fallback() {
        assert!(matches!(
            read_native_boot_session(),
            Err(BootSessionReadError::UnsupportedPlatform)
        ));
        assert!(matches!(
            read_native_host_account(),
            Err(NativeHostAccountReadError::UnsupportedPlatform)
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    #[ignore = "requires native access to the read-only host kernel and machine identity"]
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
            let first = read_native_host_account().unwrap();
            let boot = read_native_boot_session().unwrap();
            assert_eq!(first, read_native_host_account().unwrap());
            assert_eq!(boot, read_native_boot_session().unwrap());
            assert_eq!(boot.digest(), read_native_boot_session().unwrap().digest());
            assert!(!boot.kernel_uuid().is_nil());

            // The seam reads the actual existing platform rule, rather
            // than creating or consulting an installation identity file.
            let actual = super::super::platform::identity().unwrap();
            assert_eq!(first, host_account_digests(&actual).unwrap());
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
            assert_eq!(read_native_host_account().unwrap(), first);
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
