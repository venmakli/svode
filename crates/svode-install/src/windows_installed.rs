//! The normal NSIS install's current-user package record and exact runtime
//! image. This read-only observation is not the fixture package selector,
//! an authenticated publisher signature, or permission to serve a project.

use std::{
    ffi::{OsStr, OsString},
    fs,
    io::Read,
    os::windows::{ffi::OsStringExt, fs::MetadataExt},
    path::{Component, Path, PathBuf, Prefix},
    ptr::null_mut,
};
use windows_sys::{
    Win32::{
        Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS},
        Storage::FileSystem::{FILE_ATTRIBUTE_REPARSE_POINT, GetDriveTypeW},
        System::Registry::{
            HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_QUERY_VALUE, KEY_WOW64_32KEY,
            KEY_WOW64_64KEY, RRF_RT_REG_SZ, RegCloseKey, RegGetValueW, RegOpenKeyExW,
        },
        System::WindowsProgramming::DRIVE_FIXED,
    },
    core::w,
};

use crate::{InstallError, PAYLOAD, VERSION, image};

const KEY: *const u16 = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\Svode");
const DESKTOP: &str = "svode-desktop.exe";

fn unverified() -> InstallError {
    InstallError::new(
        "INSTALL_SOURCE_UNVERIFIED",
        "The current ordinary Windows Desktop installation source is unverified",
    )
}

fn package_unverified() -> InstallError {
    InstallError::new(
        "INSTALL_IMAGE_CHANGED",
        "The Windows Desktop runtime image is incomplete or changed",
    )
}

struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: this owns the result of a successful RegOpenKeyExW.
        unsafe { RegCloseKey(self.0) };
    }
}

impl Key {
    fn open(parent: HKEY, view: u32) -> Result<Option<Self>, InstallError> {
        let mut handle = null_mut();
        // SAFETY: KEY is a fixed, NUL-terminated UTF-16 string and
        // the output is writable. QUERY_VALUE grants no registry mutation.
        let code = unsafe { RegOpenKeyExW(parent, KEY, 0, KEY_QUERY_VALUE | view, &mut handle) };
        match code {
            ERROR_FILE_NOT_FOUND => Ok(None),
            ERROR_SUCCESS if !handle.is_null() => Ok(Some(Self(handle))),
            _ => Err(unverified()),
        }
    }

    fn read(&self, name: *const u16) -> Result<OsString, InstallError> {
        let mut buffer = [0u16; 2048];
        let mut bytes = size_of_val(&buffer) as u32;
        // SAFETY: name is a fixed registry value name; the output buffer
        // and size pointer remain valid for the documented call.
        let code = unsafe {
            RegGetValueW(
                self.0,
                null_mut(),
                name,
                RRF_RT_REG_SZ,
                null_mut(),
                buffer.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if code != ERROR_SUCCESS || bytes < 2 || !bytes.is_multiple_of(2) {
            return Err(unverified());
        }
        let count = usize::try_from(bytes / 2).map_err(|_| unverified())?;
        let units = buffer.get(..count).ok_or_else(unverified)?;
        let value = units.strip_suffix(&[0]).ok_or_else(unverified)?;
        if value.is_empty() || value.contains(&0) {
            return Err(unverified());
        }
        Ok(OsString::from_wide(value))
    }
}

#[derive(Debug, PartialEq, Eq)]
struct Registration {
    version: OsString,
    root: PathBuf,
    uninstaller: PathBuf,
    root_identity: image::Metadata,
    uninstaller_identity: image::Metadata,
}

impl Registration {
    fn read() -> Result<Self, InstallError> {
        let package = Self::desktop()?;
        if package.version != VERSION {
            return Err(unverified());
        }
        Ok(package)
    }

    fn desktop() -> Result<Self, InstallError> {
        // The shipped NSIS target is current-user. System-wide or multiple
        // distinct package records are not silently chosen instead.
        for view in [KEY_WOW64_64KEY, KEY_WOW64_32KEY] {
            if Key::open(HKEY_LOCAL_MACHINE, view)?.is_some() {
                return Err(unverified());
            }
        }
        let native = Key::open(HKEY_CURRENT_USER, KEY_WOW64_64KEY)?
            .map(Self::read_user)
            .transpose()?;
        let alternate = Key::open(HKEY_CURRENT_USER, KEY_WOW64_32KEY)?
            .map(Self::read_user)
            .transpose()?;
        match (native, alternate) {
            (Some(left), Some(right)) if left == right => Ok(left),
            (Some(record), None) | (None, Some(record)) => Ok(record),
            _ => Err(unverified()),
        }
    }

    fn read_user(user: Key) -> Result<Self, InstallError> {
        // Exact names/quoted paths from the pinned Tauri NSIS template.
        if user.read(w!("DisplayName"))? != "Svode" || user.read(w!("MainBinaryName"))? != DESKTOP {
            return Err(unverified());
        }
        let root = ordinary_path(&quoted_path(&user.read(w!("InstallLocation"))?)?, true)?;
        let uninstaller = ordinary_path(&quoted_path(&user.read(w!("UninstallString"))?)?, false)?;
        if uninstaller != ordinary_path(&root.join("uninstall.exe"), false)? {
            return Err(unverified());
        }
        let root_identity = image::metadata(&root)?;
        let uninstaller_identity = image::metadata(&uninstaller)?;
        Ok(Self {
            version: user.read(w!("DisplayVersion"))?,
            root,
            uninstaller,
            root_identity,
            uninstaller_identity,
        })
    }
}

/// An old running indicator can open a newer Desktop during a staged update.
/// This grants no runtime admission. Verify the current user's actual package
/// and launch only its fixed Desktop binary, never a command from the registry.
pub fn registered_desktop_executable() -> Result<PathBuf, InstallError> {
    let registration = Registration::desktop()?;
    let owner = crate::windows_native::owner_sid()?;
    let (root, _) = crate::windows_native::open_dir_handle(&registration.root, &owner, false)?;
    let executable = ordinary_path(&registration.root.join(DESKTOP), false)?;
    let file = image::open_file(&executable)?;
    crate::windows_native::verify_handle(&file, &executable, &owner, false, false)?;
    if Registration::desktop()? != registration {
        return Err(unverified());
    }
    crate::windows_native::require_same_open(&registration.root, &root, &owner, true, false)?;
    crate::windows_native::require_same_open(&executable, &file, &owner, false, false)?;
    Ok(executable)
}

/// Tauri NSIS writes a single explicitly quoted absolute path, not a
/// command line or expandable environment/string value. Never execute it.
fn quoted_path(value: &OsStr) -> Result<PathBuf, InstallError> {
    let text = value.to_str().ok_or_else(unverified)?;
    let path = text
        .strip_prefix('"')
        .and_then(|value| value.strip_suffix('"'))
        .filter(|path| !path.is_empty() && !path.contains('"'))
        .ok_or_else(unverified)?;
    let path = PathBuf::from(path);
    if !path.is_absolute() {
        return Err(unverified());
    }
    Ok(path)
}

fn ordinary_path(path: &Path, directory: bool) -> Result<PathBuf, InstallError> {
    // Reject UNC, device, relative and parent-traversing paths. A canonical
    // Win32 verbatim disk prefix is allowed only as an ordinary disk path.
    let drive = match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return Err(unverified()),
        },
        _ => return Err(unverified()),
    };
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(unverified());
    }
    let drive_root = [u16::from(drive), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: drive_root is a fixed, terminated native drive-root path.
    if unsafe { GetDriveTypeW(drive_root.as_ptr()) } != DRIVE_FIXED {
        return Err(unverified());
    }
    // No reparse points at the source or on its ancestry: a registered
    // package path must not redirect through a junction or volume mount.
    for (index, member) in path.ancestors().enumerate() {
        if member.parent().is_none() {
            break; // the disk root, not an installed package leaf
        }
        let info = fs::symlink_metadata(member).map_err(|_| unverified())?;
        if (directory || index > 0) != info.is_dir()
            || (!directory && index == 0 && !info.is_file())
            || info.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        {
            return Err(unverified());
        }
    }
    path.canonicalize().map_err(|_| unverified())
}

fn current_executable() -> Result<PathBuf, InstallError> {
    ordinary_path(&std::env::current_exe().map_err(|_| unverified())?, false)
}

fn read_manifest(path: &Path) -> Result<serde_json::Value, InstallError> {
    const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
    let mut bytes = Vec::new();
    image::open_file(path)?
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| package_unverified())?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(package_unverified());
    }
    serde_json::from_slice(&bytes).map_err(|_| package_unverified())
}

fn payload_members(payload: &Path) -> Result<Vec<image::Metadata>, InstallError> {
    // The ordinary release builds the same portable and Claude variants.
    // Require their existing essential files; hash the complete observed
    // tree, not just the manifest or these bootstrap members.
    let mut observations = Vec::new();
    for name in [
        "plugin.json",
        ".claude-plugin/plugin.json",
        ".mcp.json",
        "mcp.json",
        "skills/svode/SKILL.md",
        "bin/svode",
        "bin/svode-mcp",
    ] {
        let path = ordinary_path(&payload.join(name), false)?;
        let before = image::metadata(&path)?;
        if matches!(name, "plugin.json" | ".claude-plugin/plugin.json") {
            let manifest = read_manifest(&path)?;
            if manifest["name"] != "svode" || manifest["version"] != VERSION {
                return Err(package_unverified());
            }
        } else if matches!(name, ".mcp.json" | "mcp.json")
            && !read_manifest(&path)?["mcpServers"]["svode"].is_object()
        {
            return Err(package_unverified());
        }
        if image::metadata(&path)? != before {
            return Err(package_unverified());
        }
        observations.push(before);
    }
    Ok(observations)
}

/// A current-user registered NSIS package candidate observed twice.
/// It is only source/image evidence; in particular it does not establish
/// that the Win32 process image, private ACL and startup owner are verified.
#[derive(Debug, PartialEq, Eq)]
pub struct DesktopPackageObservation {
    registration: Registration,
    executable: PathBuf,
    executable_identity: image::Metadata,
    image_sha256: String,
    image: image::Observation,
    speech_identity: image::Metadata,
}

impl DesktopPackageObservation {
    /// Read the actual current Desktop executable's registered package.
    /// Caller-owned paths, PATH search, development bundles and fixture
    /// registry labels cannot select another source.
    pub fn current() -> Result<Self, InstallError> {
        Self::current_component(DESKTOP)
    }

    /// Read the actual current executable's registered package for a specific
    /// shipped component (e.g. `svode-desktop.exe` or `svode-server.exe`).
    pub fn current_component(component_exe: &str) -> Result<Self, InstallError> {
        let before = Registration::read()?;
        let executable = current_executable()?;
        if executable != ordinary_path(&before.root.join(component_exe), false)? {
            return Err(unverified());
        }
        let observed = Self::observe_registered(before, executable)?;
        if current_executable()? != observed.executable {
            return Err(package_unverified());
        }
        Ok(observed)
    }

    /// Verify that the currently registered NSIS package still resides at
    /// `expected_root` with intact ACLs, companions, payload and exact image
    /// digest. Used by an already staged immutable server generation to recheck
    /// its registered origin without running from the mutable install directory.
    pub fn verify_registered_root(expected_root: &Path) -> Result<Self, InstallError> {
        let expected_root = ordinary_path(expected_root, true)?;
        let before = Registration::read()?;
        if before.root != expected_root {
            return Err(unverified());
        }
        let desktop = ordinary_path(&before.root.join(DESKTOP), false)?;
        Self::observe_registered(before, desktop)
    }

    fn observe_registered(before: Registration, executable: PathBuf) -> Result<Self, InstallError> {
        let owner = crate::windows_native::owner_sid()?;
        let (root_handle, _) = crate::windows_native::open_dir_handle(&before.root, &owner, false)
            .map_err(|_| unverified())?;
        let exec_handle = image::open_file(&executable)?;
        crate::windows_native::verify_handle(&exec_handle, &executable, &owner, false, false)
            .map_err(|_| unverified())?;
        drop(exec_handle);
        let executable_identity = image::metadata(&executable)?;
        let payload = ordinary_path(&before.root.join(PAYLOAD), true)?;
        let members = payload_members(&payload)?;
        let speech = ordinary_path(&before.root.join("svode-speech.exe"), false)?;
        let speech_identity = image::metadata(&speech)?;
        let (image_sha256, image) = image::observed_digest(&before.root, &payload)?;
        if Registration::read()? != before
            || crate::windows_native::require_same_open(
                &before.root,
                &root_handle,
                &owner,
                true,
                false,
            )
            .is_err()
            || image::metadata(&executable)? != executable_identity
            || image::metadata(&speech)? != speech_identity
            || payload_members(&payload)? != members
            || image.recheck().is_err()
        {
            return Err(package_unverified());
        }
        Ok(Self {
            registration: before,
            executable,
            executable_identity,
            image_sha256,
            image,
            speech_identity,
        })
    }

    pub fn root(&self) -> &Path {
        &self.registration.root
    }

    pub fn executable(&self) -> &Path {
        &self.executable
    }

    pub fn image_sha256(&self) -> &str {
        &self.image_sha256
    }

    /// Revalidate the observed NSIS package in this admission only.
    pub fn recheck_registered(&self) -> Result<(), InstallError> {
        let owner = crate::windows_native::owner_sid()?;
        let root = self.root();
        let (handle, _) = crate::windows_native::open_dir_handle(root, &owner, false)?;
        let executable = image::open_file(&self.executable)?;
        crate::windows_native::verify_handle(&executable, &self.executable, &owner, false, false)?;
        payload_members(&root.join(PAYLOAD))?;
        self.image.recheck()?;
        if Registration::read()? != self.registration
            || image::metadata(&self.executable)? != self.executable_identity
            || image::metadata(&root.join("svode-speech.exe"))? != self.speech_identity
        {
            return Err(package_unverified());
        }
        crate::windows_native::require_same_open(root, &handle, &owner, true, false)?;
        Ok(())
    }

    pub fn recheck(&self) -> Result<(), InstallError> {
        if &Self::current()? != self {
            return Err(package_unverified());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RUNTIME_BINARIES;

    #[test]
    fn nsis_paths_are_single_absolute_path_values() {
        assert_eq!(
            quoted_path(OsStr::new(r#""C:\Users\test\AppData\Local\Svode""#)).unwrap(),
            PathBuf::from(r"C:\Users\test\AppData\Local\Svode")
        );
        for path in [
            r"C:\Svode",
            r#""C:\Svode" /S"#,
            r#""%APPDATA%\Svode""#,
            r#""C:Svode""#,
            r#""relative\Svode""#,
        ] {
            assert!(quoted_path(OsStr::new(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn windows_content_fingerprint_covers_every_companion_and_payload() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("source");
        let dst = temp.path().join("generation");
        for directory in [&src, &dst] {
            fs::create_dir_all(directory.join(PAYLOAD)).unwrap();
            fs::write(directory.join(PAYLOAD).join("skill.md"), "original").unwrap();
            for name in RUNTIME_BINARIES {
                fs::write(directory.join(format!("{name}.exe")), name).unwrap();
            }
        }
        let digest = image::digest(&src, &src.join(PAYLOAD)).unwrap();
        assert_eq!(image::digest(&dst, &dst.join(PAYLOAD)).unwrap(), digest);
        fs::write(src.join("svode-mcp.exe"), "updated").unwrap();
        assert_ne!(image::digest(&src, &src.join(PAYLOAD)).unwrap(), digest);
        assert_eq!(image::digest(&dst, &dst.join(PAYLOAD)).unwrap(), digest);
        fs::remove_file(src.join("svode-server.exe")).unwrap();
        assert!(image::digest(&src, &src.join(PAYLOAD)).is_err());
        fs::write(src.join("svode-server.exe"), "svode-server").unwrap();
        fs::remove_file(src.join("svode-mcp.exe")).unwrap();
        fs::hard_link(dst.join("svode-mcp.exe"), src.join("svode-mcp.exe")).unwrap();
        assert!(image::digest(&src, &src.join(PAYLOAD)).is_err());
    }

    #[test]
    fn payload_requires_both_current_plugin_variants_and_mcp_entries() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for name in [
            "plugin.json",
            ".claude-plugin/plugin.json",
            ".mcp.json",
            "mcp.json",
            "skills/svode/SKILL.md",
            "bin/svode",
            "bin/svode-mcp",
        ] {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let bytes = match name {
                "plugin.json" | ".claude-plugin/plugin.json" => {
                    serde_json::json!({"name": "svode", "version": VERSION}).to_string()
                }
                "mcp.json" | ".mcp.json" => {
                    serde_json::json!({"mcpServers": {"svode": {"command": "./bin/svode-mcp"}}})
                        .to_string()
                }
                _ => "fixture".into(),
            };
            fs::write(path, bytes).unwrap();
        }
        assert_eq!(payload_members(root).unwrap().len(), 7);
        fs::write(
            root.join("plugin.json"),
            r#"{"name":"svode","version":"0.0.1"}"#,
        )
        .unwrap();
        assert!(payload_members(root).is_err());
    }

    #[test]
    fn current_test_binary_is_never_an_installed_desktop_source() {
        assert!(DesktopPackageObservation::current().is_err());
    }
}
