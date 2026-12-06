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
