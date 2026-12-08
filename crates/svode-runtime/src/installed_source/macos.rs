use super::*;
use std::{ffi::OsStr, fs, os::unix::fs::MetadataExt};

const PRODUCT: &str = svode_core::runtime::device::PRODUCT_IDENTIFIER;
const BUNDLE_NAME: &str = "Svode.app";
const SYSTEM_APPS: &str = "/Applications";
pub(super) const BINARIES: &str = "Contents/MacOS";
pub(super) const RUNTIME_PAYLOAD: &str = "Contents/Resources/plugins/svode";

fn ordinary_directory(
    path: &Path,
    uid: u32,
    forbidden_mode: u32,
) -> Result<(), InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedSource;
    let metadata = fs::symlink_metadata(path).map_err(|_| error)?;
    if !metadata.is_dir()
        || metadata.uid() != uid
        || metadata.mode() & forbidden_mode != 0
        || fs::canonicalize(path).ok().as_deref() != Some(path)
    {
        return Err(error);
    }
    Ok(())
}

fn bundle_parent<'a>(executable: &'a Path, home: &Path) -> Option<(&'a Path, bool)> {
    let root = executable.ancestors().nth(3)?;
    if root == Path::new(SYSTEM_APPS).join(BUNDLE_NAME) {
        Some((root, true))
    } else if root == home.join("Applications").join(BUNDLE_NAME) {
        Some((root, false))
    } else {
        None
    }
}

pub(super) fn resolve(executable: &Path) -> Result<NativeRoot, InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedSource;
    let (root, system) = bundle_parent(
        executable,
        &svode_install::effective_home().map_err(|_| error)?,
    )
    .ok_or(error)?;
    check_binary_location(BINARIES, root, executable)?;

    let parent = root.parent().ok_or(error)?;
    // SAFETY: native current effective account.
    let uid = unsafe { libc::geteuid() };
    if system {
        // macOS's standard /Applications is root-owned and can be
        // administratively group-writable. The app itself may never be
        // group/other writable (the exact tree verifier enforces this).
        ordinary_directory(parent, 0, 0o7002)?;
    } else {
        ordinary_directory(parent.parent().ok_or(error)?, uid, 0o7022)?;
        ordinary_directory(parent, uid, 0o7022)?;
    }
    let metadata = fs::symlink_metadata(root).map_err(|_| error)?;
    // A native installed app is an ordinary child of its Applications
    // directory, not a mounted/transient image at a familiar pathname.
    if metadata.dev() != fs::symlink_metadata(parent).map_err(|_| error)?.dev() {
        return Err(error);
    }
    let owner_uid = match metadata.uid() {
        0 => 0,
        current if current == uid => current,
        _ => return Err(error),
    };
    ordinary_directory(root, metadata.uid(), 0o7022)?;
    Ok(NativeRoot {
        root: root.to_owned(),
        owner_uid,
    })
}

async fn verify_bundle_identity(root: &Path, version: &str) -> Result<(), InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedPackage;
    // Native static integrity of the whole app plus nested code. This is
    // not publisher evidence (a valid ad-hoc seal is not an official
    // release). Immutable generation verification is separate.
    native_output(
        "/usr/bin/codesign",
        &[
            OsStr::new("--verify"),
            OsStr::new("--deep"),
            OsStr::new("--strict"),
            root.as_os_str(),
        ],
        4096,
    )
    .await?;
    let plist = root.join("Contents/Info.plist");
    for (key, expected) in [
        ("CFBundleIdentifier", PRODUCT),
        ("CFBundleExecutable", "svode-desktop"),
        ("CFBundleShortVersionString", version),
    ] {
        let output = native_output(
            "/usr/bin/plutil",
            &[
                OsStr::new("-extract"),
                OsStr::new(key),
                OsStr::new("raw"),
                OsStr::new("-expect"),
                OsStr::new("string"),
                OsStr::new("-o"),
                OsStr::new("-"),
                plist.as_os_str(),
            ],
            1024,
        )
        .await?;
        if output != format!("{expected}\n").as_bytes() {
            return Err(error);
        }
    }
    Ok(())
}

pub(super) async fn verify_declared_package(
    root: &NativeRoot,
    version: &str,
) -> Result<(), InstalledSourceError> {
    let bin = root.root.join(BINARIES);
    for directory in [
        "Contents",
        BINARIES,
        "Contents/Resources",
        "Contents/Resources/plugins",
        RUNTIME_PAYLOAD,
    ] {
        ordinary_directory(&root.root.join(directory), root.owner_uid, 0o7022)?;
    }
    for name in svode_install::RUNTIME_BINARIES
        .into_iter()
        .chain(["svode-desktop", "svode-speech"])
    {
        let path = bin.join(name);
        let info =
            fs::symlink_metadata(&path).map_err(|_| InstalledSourceError::UnverifiedSource)?;
        if !info.is_file()
            || info.uid() != root.owner_uid
            || info.nlink() != 1
            || info.mode() & 0o7022 != 0
            || info.mode() & 0o111 == 0
            || fs::canonicalize(&path).ok().as_deref() != Some(path.as_path())
        {
            return Err(InstalledSourceError::UnverifiedSource);
        }
    }
    verify_bundle_identity(&root.root, version).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn supported_installed_bundle_roots_only() {
        let home = Path::new("/Users/example");
        for (path, system) in [
            ("/Applications/Svode.app/Contents/MacOS/svode", true),
            (
                "/Users/example/Applications/Svode.app/Contents/MacOS/svode-desktop",
                false,
            ),
        ] {
            let (root, found) = bundle_parent(Path::new(path), home).unwrap();
            assert_eq!(found, system);
            assert_eq!(root.file_name(), Some(OsStr::new(BUNDLE_NAME)));
        }
        for wrong in [
            "/Volumes/Svode/Svode.app/Contents/MacOS/svode-desktop",
            "/private/var/folders/example/AppTranslocation/Svode.app/Contents/MacOS/svode",
            "/Users/example/Downloads/Svode.app/Contents/MacOS/svode-desktop",
            "/Users/other/Applications/Svode.app/Contents/MacOS/svode",
            "/Applications/Svode QA.app/Contents/MacOS/svode-desktop",
            "/Users/example/.svode/current/bin/svode",
        ] {
            assert!(bundle_parent(Path::new(wrong), home).is_none());
        }
        assert!(svode_install::effective_home().is_ok());
    }

    fn sign_fixture(root: &Path) {
        let status = std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-", "--timestamp=none"])
            .arg(root)
            .status()
            .unwrap();
        assert!(status.success());
    }

    #[tokio::test]
    async fn native_static_integrity_and_exact_sealed_bundle_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join("Svode.app");
        let bin = root.join("Contents/MacOS");
        let resources = root.join("Contents/Resources");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&resources).unwrap();
        let resource = resources.join("fixture");
        fs::write(&resource, b"verified fixture resource").unwrap();
        let plist = root.join("Contents/Info.plist");
        let plist_for = |identifier: &str| {
            format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>{identifier}</string>
<key>CFBundleExecutable</key><string>svode-desktop</string>
<key>CFBundleShortVersionString</key><string>0.0.12</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>"#
            )
        };
        fs::write(&plist, plist_for(PRODUCT)).unwrap();
        fs::copy("/usr/bin/true", bin.join("svode-desktop")).unwrap();
        sign_fixture(&root);
        verify_bundle_identity(&root, "0.0.12").await.unwrap();
        assert!(verify_bundle_identity(&root, "0.0.11").await.is_err());

        // Same path and plist, changed sealed resource: native strict
        // integrity must refuse without any write/repair by the observer.
        fs::write(&resource, b"modified fixture resource").unwrap();
        assert!(verify_bundle_identity(&root, "0.0.12").await.is_err());
        // An entirely valid new seal with a foreign bundle identifier
        // must also refuse (publisher identity is separately required).
        fs::write(&plist, plist_for("app.svode.fixture")).unwrap();
        sign_fixture(&root);
        assert!(verify_bundle_identity(&root, "0.0.12").await.is_err());
    }
}
