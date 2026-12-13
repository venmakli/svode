//! Tauri creates app_local_data_dir while building the first WebKit view.
//! On Linux this is also the server's data scope. A new installed client
//! keeps its browser profile separate, even when the host refuses startup.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use crate::runtime::remote::{RemoteRoutes, local::LocalHostIntent};

#[cfg(target_os = "linux")]
use tauri::{AppHandle, Manager, WebviewWindowBuilder, Wry};

fn installed(routes: &RemoteRoutes) -> bool {
    matches!(
        routes.local_start_intent(),
        Ok(LocalHostIntent::ExplicitInstalledStart)
    )
}

#[cfg(target_os = "linux")]
pub(super) fn prepare(app: &AppHandle) -> tauri::Result<()> {
    if installed(&app.state::<RemoteRoutes>()) {
        let profile = Profile::select(&app.path().app_local_data_dir()?)?;
        if !app.manage(profile) {
            return Err(io::Error::other("WebKit profile already selected").into());
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn configure<'a>(
    app: &AppHandle,
    builder: WebviewWindowBuilder<'a, Wry, AppHandle>,
) -> tauri::Result<WebviewWindowBuilder<'a, Wry, AppHandle>> {
    match app.try_state::<Profile>() {
        Some(profile) => Ok(builder.data_directory(profile.checked_path()?)),
        // The single-instance D-Bus callback can arrive during setup.
        // Never let its secondary window create the default data scope
        // while the installed client's profile is still being selected.
        None if app
            .try_state::<RemoteRoutes>()
            .is_some_and(|routes| !installed(&routes)) =>
        {
            Ok(builder)
        }
        None => Err(io::Error::other("WebKit profile is not ready").into()),
    }
}

struct Profile {
    path: PathBuf,
    directory: File,
}

impl Profile {
    fn select(data: &Path) -> io::Result<Self> {
        let parent = data.parent().ok_or_else(unverified)?;
        if !data.is_absolute()
            || data.to_str().is_none()
            || data.file_name().and_then(|name| name.to_str()) != Some("app.svode.desktop")
        {
            return Err(unverified());
        }
        ensure_parent(parent)?;
        let path = parent.join("app.svode.desktop.webview");
        if !exists(&path)? {
            // Existing WebKitGTK storage stays in place. Once a separate
            // browser profile exists, server data created during or after
            // startup cannot change which profile the next launch selects.
            if exists(data)? {
                let directory = open_directory(data)?;
                if browser_storage(data, &directory.metadata()?)? {
                    return Ok(Self {
                        path: data.to_owned(),
                        directory,
                    });
                }
            }
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        let directory = open_directory(&path)?;
        if directory.metadata()?.mode() & 0o077 != 0 {
            return Err(unverified());
        }
        Ok(Self { path, directory })
    }

    fn checked_path(&self) -> io::Result<PathBuf> {
        let current = open_directory(&self.path)?.metadata()?;
        let held = self.directory.metadata()?;
        if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
            return Err(unverified());
        }
        browser_storage(&self.path, &current)?;
        Ok(self.path.clone())
    }
}

fn browser_storage(path: &Path, root: &fs::Metadata) -> io::Result<bool> {
    let mut existing = false;
    for name in ["localstorage", "CacheStorage", "cookies"] {
        let entry = path.join(name);
        if !exists(&entry)? {
            continue;
        }
        let meta = fs::symlink_metadata(entry)?;
        let expected = if name == "cookies" {
            meta.is_file() && meta.nlink() == 1
        } else {
            meta.is_dir()
        };
        if !expected
            || meta.uid() != root.uid()
            || meta.mode() & 0o7002 != 0
            || (root.mode() & 0o070 != 0 && meta.mode() & 0o020 != 0)
        {
            return Err(unverified());
        }
        existing = true;
    }
    Ok(existing)
}

fn unverified() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "Unverified WebKit profile directory",
    )
}

fn open_directory(path: &Path) -> io::Result<File> {
    if path.canonicalize()? != path {
        return Err(unverified());
    }
    let directory = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let info = directory.metadata()?;
    // SAFETY: geteuid has no arguments.
    if info.uid() != unsafe { libc::geteuid() } || info.mode() & 0o7022 != 0 {
        return Err(unverified());
    }
    svode_install::require_plain_unix_descriptor_permissions(path, &directory)
        .map_err(io::Error::other)?;
    Ok(directory)
}

fn exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
        Ok(_) => Ok(true),
    }
}

fn ensure_parent(path: &Path) -> io::Result<()> {
    if !exists(path)? {
        ensure_parent(path.parent().ok_or_else(unverified)?)?;
        fs::DirBuilder::new().mode(0o700).create(path)?;
    }
    open_directory(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn paths() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let temporary = tempfile::tempdir().unwrap();
        let root = temporary.path().canonicalize().unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let data = root.join("app.svode.desktop");
        let webview = root.join("app.svode.desktop.webview");
        (temporary, data, webview)
    }

    #[test]
    fn only_installed_client_only_routes_select_the_linux_webkit_profile() {
        let (_temp, data, _) = paths();
        assert!(!installed(&RemoteRoutes::default()));
        assert!(!installed(&RemoteRoutes::client_only(data.clone())));
        assert!(!installed(&RemoteRoutes::client_only_with_executable(
            data.clone(),
            data.join("server"),
        )));
        assert!(installed(&RemoteRoutes::client_only_installed(data)));
    }

    #[test]
    fn new_webkit_profile_never_creates_server_data_and_survives_retry() {
        let (_temp, data, webview) = paths();
        let first = Profile::select(&data).unwrap();
        assert_eq!(first.checked_path().unwrap(), webview);
        assert!(!data.exists());
        fs::write(webview.join("cookies"), b"browser prefs").unwrap();
        let retry = Profile::select(&data).unwrap();
        assert_eq!(retry.checked_path().unwrap(), webview);
        assert!(!data.exists());
        fs::DirBuilder::new().mode(0o700).create(&data).unwrap();
        fs::write(data.join("agent-state"), b"existing").unwrap();
        fs::set_permissions(&data, fs::Permissions::from_mode(0o775)).unwrap();
        let later = Profile::select(&data).unwrap();
        assert_eq!(later.checked_path().unwrap(), webview);
        assert_eq!(fs::read(webview.join("cookies")).unwrap(), b"browser prefs");
        assert_eq!(fs::read_dir(data).unwrap().count(), 1);
    }

    #[test]
    fn existing_webkit_profile_keeps_its_localstorage() {
        let (_temp, data, webview) = paths();
        let storage = data.join("localstorage");
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&storage)
            .unwrap();
        fs::write(storage.join("prefs"), b"old prefs").unwrap();
        let profile = Profile::select(&data).unwrap();
        assert_eq!(profile.checked_path().unwrap(), data);
        assert_eq!(fs::read(storage.join("prefs")).unwrap(), b"old prefs");
        assert!(!webview.exists());
    }

    #[test]
    fn webkit_refuses_redirected_unsafe_or_replaced_directories() {
        let (_temp, data, webview) = paths();
        symlink(&data, &webview).unwrap();
        assert!(Profile::select(&data).is_err());
        assert!(!data.exists());
        fs::remove_file(&webview).unwrap();
        let profile = Profile::select(&data).unwrap();
        symlink(&data, webview.join("localstorage")).unwrap();
        assert!(profile.checked_path().is_err());
        fs::remove_file(webview.join("localstorage")).unwrap();
        fs::rename(&webview, &data).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&webview).unwrap();
        assert!(profile.checked_path().is_err());
        fs::set_permissions(&webview, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(Profile::select(&data).is_err());
        fs::remove_dir(&webview).unwrap();
        symlink(&webview, data.join("localstorage")).unwrap();
        assert!(Profile::select(&data).is_err());
    }
}
