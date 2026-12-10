//! Device-local settings directory of the Svode install, found without the
//! desktop runtime.

use std::path::{Path, PathBuf};

/// Product identifier of the install; the desktop app resolves the same
/// directory from its bundle identifier.
pub const PRODUCT_IDENTIFIER: &str = "app.svode.desktop";

/// Environment override of the product identifier for dev/QA builds that
/// run under another identifier. It selects settings, never a target.
pub const PRODUCT_IDENTIFIER_ENV: &str = "SVODE_PRODUCT_IDENTIFIER";

/// Prepared Windows manager fixtures isolate roaming AppData as well as
/// HOME, so the serving package must keep the directory of its own verified
/// fixture installation. This is a process-local path binding, not an
/// installed-source selector. Remove/replace it at the actual installed
/// selection gate; ordinary Desktop and non-fixture launches never bind it.
#[cfg(windows)]
static WINDOWS_FIXTURE_DIRECTORY: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Only the verified fixture server entry point calls this before starting
/// the executor. There is no environment/path override for ordinary use.
#[cfg(windows)]
pub fn bind_windows_fixture_directory(directory: PathBuf) -> Result<(), &'static str> {
    let identifier = std::env::var(PRODUCT_IDENTIFIER_ENV)
        .map_err(|_| "The isolated fixture identifier is required")?;
    if !identifier.starts_with("svode-fixture-")
        || !valid_identifier(&identifier)
        || !directory.is_absolute()
        || directory.file_name().and_then(|name| name.to_str()) != Some(identifier.as_str())
        || directory.canonicalize().ok().as_ref() != Some(&directory)
    {
        return Err("The verified Windows fixture directory is required");
    }
    WINDOWS_FIXTURE_DIRECTORY
        .set(directory)
        .map_err(|_| "The Windows fixture directory is already bound")
}

/// Device-local config directory of the install: the OS config directory
/// joined with the product identifier, as the desktop app resolves it.
/// `None` when the OS has no config directory for the user.
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    if let Some(directory) = WINDOWS_FIXTURE_DIRECTORY.get() {
        return Some(directory.clone());
    }
    installation_dir(dirs::config_dir()?)
}

/// Resolve the fixed installed product for the independently verified
/// native effective account. The supplied home is that account's native
/// passwd/profile path; a different invocation HOME/USERPROFILE or dev/QA
/// identifier refuses. Linux retains the ordinary absolute XDG config-base
/// semantics of the OS resolver.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub fn installed_config_dir(native_home: &Path) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    let xdg = std::env::var_os("XDG_CONFIG_HOME");
    #[cfg(target_os = "macos")]
    let xdg: Option<std::ffi::OsString> = None;
    #[cfg(windows)]
    {
        if WINDOWS_FIXTURE_DIRECTORY.get().is_some() {
            return None;
        }
        let identifier = std::env::var_os(PRODUCT_IDENTIFIER_ENV);
        let ambient_home = std::env::var_os("USERPROFILE");
        return installed_config_dir_windows(
            native_home,
            identifier.as_deref(),
            ambient_home.as_deref(),
        );
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let identifier = std::env::var_os(PRODUCT_IDENTIFIER_ENV);
        let ambient_home = std::env::var_os("HOME");
        installed_config_dir_for_account(
            native_home,
            xdg.as_deref(),
            identifier.as_deref(),
            ambient_home.as_deref(),
        )
    }
}

#[cfg(windows)]
fn installed_config_dir_windows(
    native_home: &Path,
    identifier: Option<&std::ffi::OsStr>,
    ambient_home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if !native_home.is_absolute()
        || native_home.parent().is_none()
        || identifier
            .is_some_and(|id| !id.is_empty() && id != std::ffi::OsStr::new(PRODUCT_IDENTIFIER))
    {
        return None;
    }
    if let Some(home) = ambient_home.filter(|home| !home.is_empty()) {
        let ambient = Path::new(home).canonicalize().ok()?;
        let native = native_home.canonicalize().ok()?;
        if ambient != native {
            return None;
        }
    }
    // `dirs::config_dir()` queries `SHGetKnownFolderPath(FOLDERID_RoamingAppData)`
    // directly on Windows, independent of ambient APPDATA environment overrides.
    let base = dirs::config_dir()?;
    config_dir_in(&base, None)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn installed_config_dir_for_account(
    native_home: &Path,
    xdg: Option<&std::ffi::OsStr>,
    identifier: Option<&std::ffi::OsStr>,
    ambient_home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if !native_home.is_absolute()
        || native_home == Path::new("/")
        || identifier
            .is_some_and(|id| !id.is_empty() && id != std::ffi::OsStr::new(PRODUCT_IDENTIFIER))
        || ambient_home.is_some_and(|home| !home.is_empty() && Path::new(home) != native_home)
    {
        return None;
    }
    #[cfg(target_os = "macos")]
    let base = {
        let _ = xdg;
        native_home.join("Library/Application Support")
    };
    #[cfg(target_os = "linux")]
    let base = xdg
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| native_home.join(".config"));
    config_dir_in(&base, None)
}

/// Create missing installation config directories privately on Unix, regardless
/// of a permissive umask. Existing directories are never changed; the local
/// runtime still checks their ownership and permissions before admission.
pub fn create_config_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Device-local data for the agents of this installation.
pub fn data_dir() -> Option<PathBuf> {
    // Both Windows directories use the same Roaming AppData base. A bound
    // fixture keeps that installation identity while its child environment
    // uses a separate, empty AppData for external native agent discovery.
    #[cfg(windows)]
    if let Some(directory) = WINDOWS_FIXTURE_DIRECTORY.get() {
        return Some(directory.clone());
    }
    installation_dir(dirs::data_dir()?)
}

fn installation_dir(base: PathBuf) -> Option<PathBuf> {
    let identifier = std::env::var(PRODUCT_IDENTIFIER_ENV).ok();
    config_dir_in(&base, identifier.as_deref())
}

/// Repository access evidence store of the install, shared with the desktop
/// app. `None` when the OS has no config directory for the user.
pub fn repository_access_store() -> Option<PathBuf> {
    Some(config_dir()?.join(crate::git::access::ACCESS_STORE_FILE))
}

fn config_dir_in(os_config_dir: &Path, identifier: Option<&str>) -> Option<PathBuf> {
    let identifier = match identifier.map(str::trim) {
        None | Some("") => PRODUCT_IDENTIFIER,
        Some(identifier) if valid_identifier(identifier) => identifier,
        Some(_) => return None,
    };
    Some(os_config_dir.join(identifier))
}

/// An identifier is one path segment, so an override cannot leave the OS
/// config directory.
fn valid_identifier(identifier: &str) -> bool {
    identifier != "."
        && identifier != ".."
        && identifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn product_identifier_selects_the_desktop_config_directory() {
        let base = Path::new("/config");
        assert_eq!(
            config_dir_in(base, None),
            Some(PathBuf::from("/config/app.svode.desktop"))
        );
        assert_eq!(
            config_dir_in(base, Some(" ")),
            Some(PathBuf::from("/config/app.svode.desktop"))
        );
    }

    #[test]
    fn override_selects_another_identifier_inside_the_config_directory() {
        let base = Path::new("/config");
        assert_eq!(
            config_dir_in(base, Some("app.svode.desktop.dev")),
            Some(PathBuf::from("/config/app.svode.desktop.dev"))
        );
        for escaping in ["..", ".", "../other", "a/b", "/abs"] {
            assert_eq!(config_dir_in(base, Some(escaping)), None, "{escaping}");
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn installed_product_config_uses_verified_account_and_standard_config_base() {
        use std::ffi::OsStr;
        let home = Path::new("/verified/account");
        #[cfg(target_os = "macos")]
        let ordinary = home.join("Library/Application Support/app.svode.desktop");
        #[cfg(target_os = "linux")]
        let ordinary = home.join(".config/app.svode.desktop");
        for invalid in [None, Some(OsStr::new("")), Some(OsStr::new("relative"))] {
            assert_eq!(
                installed_config_dir_for_account(home, invalid, None, None),
                Some(ordinary.clone())
            );
        }
        #[cfg(target_os = "linux")]
        assert_eq!(
            installed_config_dir_for_account(
                home,
                Some(OsStr::new("/owned/xdg")),
                Some(OsStr::new(PRODUCT_IDENTIFIER)),
                Some(home.as_os_str())
            ),
            Some(PathBuf::from("/owned/xdg/app.svode.desktop"))
        );
        #[cfg(target_os = "macos")]
        assert_eq!(
            installed_config_dir_for_account(
                home,
                Some(OsStr::new("/owned/xdg")),
                Some(OsStr::new(PRODUCT_IDENTIFIER)),
                Some(home.as_os_str())
            ),
            Some(ordinary)
        );
        assert!(
            installed_config_dir_for_account(
                home,
                None,
                Some(OsStr::new("app.svode.desktop.dev")),
                None
            )
            .is_none()
        );
        assert!(
            installed_config_dir_for_account(
                home,
                None,
                Some(OsStr::new("svode-fixture-other")),
                None
            )
            .is_none()
        );
        assert!(
            installed_config_dir_for_account(home, None, None, Some(OsStr::new("/other/home")))
                .is_none()
        );
        assert!(
            installed_config_dir_for_account(Path::new("relative"), None, None, None).is_none()
        );
        assert!(installed_config_dir_for_account(Path::new("/"), None, None, None).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn config_creation_preserves_existing_directories() {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        let fixture = tempfile::tempdir().unwrap();
        let existing = fixture.path().join("existing");
        fs::create_dir(&existing).unwrap();
        fs::set_permissions(&existing, Permissions::from_mode(0o775)).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;

        create_config_dir(&existing).unwrap();
        let parent = existing.join("new");
        let config = parent.join("config");
        create_config_dir(&config).unwrap();

        assert_eq!(mode(&existing), 0o775);
        assert_eq!(mode(&parent) & 0o077, 0);
        assert_eq!(mode(&config) & 0o077, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_directory_matches_the_desktop_app_config_dir() {
        let home = dirs::home_dir().unwrap();
        assert_eq!(
            config_dir_in(&dirs::config_dir().unwrap(), None).unwrap(),
            home.join("Library/Application Support/app.svode.desktop")
        );
    }
}
