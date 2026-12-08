use super::*;
use std::{collections::BTreeSet, fs, os::unix::fs::MetadataExt};

const DPKG_QUERY: &str = "/usr/bin/dpkg-query";
const DPKG_ROOT: &str = "--admindir=/var/lib/dpkg";
const PACKAGE: &str = "svode:amd64";
pub(super) const BINARIES: &str = "usr/bin";
pub(super) const RUNTIME_PAYLOAD: &str = "usr/lib/Svode/plugins/svode";
// Bound the package manager output independently of release metadata.
const MAX_PACKAGE_LIST_BYTES: usize = 2 * 1024 * 1024;

pub(super) fn resolve(executable: &Path) -> Result<NativeRoot, InstalledSourceError> {
    let root = PathBuf::from("/");
    check_binary_location(BINARIES, &root, executable)?;
    Ok(NativeRoot {
        root,
        // The descriptor comparator requires root:root and safe
        // ordinary paths/anchors for all installed entries.
        owner_uid: 0,
    })
}

#[derive(Debug, PartialEq, Eq)]
struct AuthorityIdentity {
    path: PathBuf,
    device: u64,
    inode: u64,
    mode: u32,
    file_generation: Option<(u64, i64, i64, i64, i64)>,
}

fn authority_identity(
    path: &Path,
    directory: bool,
) -> Result<AuthorityIdentity, InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedPackage;
    let metadata = fs::symlink_metadata(path).map_err(|_| error)?;
    if fs::canonicalize(path).ok().as_deref() != Some(path)
        || metadata.uid() != 0
        || metadata.gid() != 0
        || metadata.mode() & 0o7022 != 0
        || (directory && !metadata.is_dir())
        || (!directory && (!metadata.is_file() || metadata.nlink() != 1))
    {
        return Err(error);
    }
    Ok(AuthorityIdentity {
        path: path.to_owned(),
        device: metadata.dev(),
        inode: metadata.ino(),
        mode: metadata.mode(),
        file_generation: (!directory).then(|| {
            (
                metadata.size(),
                metadata.mtime(),
                metadata.mtime_nsec(),
                metadata.ctime(),
                metadata.ctime_nsec(),
            )
        }),
    })
}

fn authority_record() -> Result<Vec<AuthorityIdentity>, InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedPackage;
    // Only the fixed admin directory and our exact package record are
    // observed; never scan package-manager records of unrelated products.
    let mut identities = Vec::new();
    for directory in [
        "/",
        "/var",
        "/var/lib",
        "/var/lib/dpkg",
        "/var/lib/dpkg/info",
        "/var/lib/dpkg/updates",
    ] {
        identities.push(authority_identity(Path::new(directory), true)?);
    }
    identities.push(authority_identity(
        Path::new("/var/lib/dpkg/status"),
        false,
    )?);
    let mut list = None;
    for path in [
        "/var/lib/dpkg/info/svode.list",
        "/var/lib/dpkg/info/svode:amd64.list",
    ] {
        let path = Path::new(path);
        match fs::symlink_metadata(path) {
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) if list.is_none() => list = Some(authority_identity(path, false)?),
            _ => return Err(error),
        }
    }
    identities.push(list.ok_or(error)?);
    Ok(identities)
}

async fn query(args: &[&str], bound: usize) -> Result<Vec<u8>, InstalledSourceError> {
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    native_output(DPKG_QUERY, &args, bound).await
}

fn verify_status(status: &[u8], version: &str) -> Result<(), InstalledSourceError> {
    // A manually held package is still fully installed; a pending removal,
    // half/unpacked/trigger/error state or another architecture is not.
    if status != format!("svode\t{version}\tamd64\tinstall ok installed\n").as_bytes()
        && status != format!("svode\t{version}\tamd64\thold ok installed\n").as_bytes()
    {
        return Err(InstalledSourceError::UnverifiedPackage);
    }
    Ok(())
}

fn verify_owned_list<'a>(
    bytes: &[u8],
    expected: impl Iterator<Item = &'a str>,
) -> Result<(), InstalledSourceError> {
    let error = InstalledSourceError::UnverifiedPackage;
    let mut expected = expected.collect::<BTreeSet<_>>();
    let text = std::str::from_utf8(bytes).map_err(|_| error)?;
    let mut root = false;
    let mut seen = BTreeSet::new();
    // dpkg may omit the archive's implicit root directory. If it emits a
    // root entry, only a single /. is accepted. The native root itself is
    // independently verified by authority_record.
    for line in text.strip_suffix('\n').ok_or(error)?.split('\n') {
        if line == "/." && !root {
            root = true;
        } else {
            let member = line.strip_prefix('/').ok_or(error)?;
            if member.is_empty()
                || member
                    .split('/')
                    .any(|part| part.is_empty() || part == "." || part == "..")
            {
                return Err(error);
            }
            if !seen.insert(member) {
                return Err(error);
            }
            // Outside this runtime payload we only require known package
            // members. Inside it the manifest and actual tree must agree:
            // a missing installed payload leaf would otherwise look clean.
            if !expected.remove(member) && Path::new(member).starts_with(RUNTIME_PAYLOAD) {
                return Err(error);
            }
        }
    }
    if !expected.is_empty() {
        return Err(error);
    }
    Ok(())
}

// Require a supported installed package and the fixed native executable set.
pub(super) async fn verify_declared_package(
    root: &NativeRoot,
    version: &str,
) -> Result<(), InstalledSourceError> {
    if root.root != Path::new("/") || root.owner_uid != 0 {
        return Err(InstalledSourceError::UnverifiedSource);
    }
    authority_identity(Path::new("/usr"), true)?;
    authority_identity(Path::new("/usr/bin"), true)?;
    let mut expected = svode_install::RUNTIME_BINARIES
        .iter()
        .copied()
        .chain(["svode-desktop", "svode-speech"])
        .map(|name| format!("usr/bin/{name}"))
        .collect::<Vec<_>>();
    for member in &expected {
        authority_identity(&Path::new("/").join(member), false)?;
    }
    // The complete existing plugin tree is part of the same runtime
    // image. Do not import an unrelated or user-writable resource tree.
    for parent in ["usr/lib", "usr/lib/Svode", "usr/lib/Svode/plugins"] {
        authority_identity(&root.root.join(parent), true)?;
    }
    let mut entries = vec![root.root.join(RUNTIME_PAYLOAD)];
    let mut count = 0;
    while let Some(path) = entries.pop() {
        count += 1;
        if count > 256 {
            return Err(InstalledSourceError::UnverifiedPackage);
        }
        let directory = fs::symlink_metadata(&path)
            .map_err(|_| InstalledSourceError::UnverifiedPackage)?
            .is_dir();
        authority_identity(&path, directory)?;
        expected.push(
            path.strip_prefix(&root.root)
                .ok()
                .and_then(Path::to_str)
                .ok_or(InstalledSourceError::UnverifiedPackage)?
                .to_owned(),
        );
        if directory {
            for entry in fs::read_dir(&path).map_err(|_| InstalledSourceError::UnverifiedPackage)? {
                if entries.len() + count >= 256 {
                    return Err(InstalledSourceError::UnverifiedPackage);
                }
                entries.push(
                    entry
                        .map_err(|_| InstalledSourceError::UnverifiedPackage)?
                        .path(),
                );
            }
        }
    }
    verify_installed_record(version, expected.iter().map(String::as_str)).await
}

async fn read_installed_status(version: &str) -> Result<Vec<u8>, InstalledSourceError> {
    let status = query(
        &[
            DPKG_ROOT,
            "--show",
            r"--showformat=${Package}\t${Version}\t${Architecture}\t${Status}\n",
            PACKAGE,
        ],
        1024,
    )
    .await?;
    verify_status(&status, version)?;
    Ok(status)
}

async fn verify_installed_record<'a>(
    version: &str,
    expected: impl Iterator<Item = &'a str>,
) -> Result<(), InstalledSourceError> {
    let record = authority_record()?;
    let before = read_installed_status(version).await?;
    let owned = query(&[DPKG_ROOT, "--listfiles", PACKAGE], MAX_PACKAGE_LIST_BYTES).await?;
    verify_owned_list(&owned, expected)?;
    if read_installed_status(version).await? != before || authority_record()? != record {
        return Err(InstalledSourceError::UnverifiedPackage);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run only against an explicitly isolated already-installed package
    /// and an independently retained exact archive path list. No fixture
    /// catalog becomes official authority; no install or package mutation.
    #[tokio::test]
    #[ignore = "requires isolated native installed package and independently extracted file list"]
    async fn native_exact_installed_package_manager_fixture() {
        let expected_version = std::env::var("SVODE_TEST_DPKG_VERSION").expect("fixture version");
        let expected_path = std::env::var_os("SVODE_TEST_DPKG_EXPECTED_PATHS")
            .expect("independent fixture archive path list");
        let bytes = fs::read_to_string(expected_path).unwrap();
        let expected = bytes.lines().collect::<Vec<_>>();
        assert!(!expected.is_empty());
        verify_installed_record(&expected_version, expected.iter().copied())
            .await
            .unwrap();
        assert!(
            verify_installed_record("0.0.0-fixture-mismatch", expected.iter().copied())
                .await
                .is_err()
        );
        assert!(
            verify_installed_record(
                &expected_version,
                expected.iter().copied().chain(["missing-fixture-member"])
            )
            .await
            .is_err()
        );
    }

    #[test]
    fn exact_installed_status_only() {
        let exact = b"svode\t0.0.12\tamd64\tinstall ok installed\n";
        assert!(verify_status(exact, "0.0.12").is_ok());
        assert!(verify_status(b"svode\t0.0.12\tamd64\thold ok installed\n", "0.0.12").is_ok());
        for bad in [
            b"svode\t0.0.11\tamd64\tinstall ok installed\n".as_slice(),
            b"svode\t0.0.12\tarm64\tinstall ok installed\n",
            b"other\t0.0.12\tamd64\tinstall ok installed\n",
            b"svode\t0.0.12\tamd64\tinstall ok unpacked\n",
            b"svode\t0.0.12\tamd64\tinstall reinstreq installed\n",
            b"svode\t0.0.12\tamd64\tdeinstall ok installed\n",
            b"svode\t0.0.12\tamd64\tinstall ok installed",
            b"svode\t0.0.12\tamd64\tinstall ok installed\n\n",
        ] {
            assert!(verify_status(bad, "0.0.12").is_err());
        }
    }

    #[test]
    fn owned_list_requires_the_complete_runtime_payload() {
        let root = "usr/lib/Svode/plugins/svode";
        let file = "usr/lib/Svode/plugins/svode/plugin.json";
        let expected = [root, file];
        let package = format!("/usr/share/unrelated\n/{root}\n/{file}\n");
        assert!(verify_owned_list(package.as_bytes(), expected.into_iter()).is_ok());
        assert!(verify_owned_list(package.as_bytes(), [root].into_iter()).is_err());
        let missing = format!("/{root}\n");
        assert!(verify_owned_list(missing.as_bytes(), expected.into_iter()).is_err());
    }

    #[test]
    fn owned_list_requires_members_and_valid_unique_paths() {
        let expected = ["usr", "usr/bin", "usr/bin/svode"];
        let exact = b"/.\n/usr/bin/svode\n/usr\n/usr/bin\n";
        assert!(verify_owned_list(exact, expected.into_iter()).is_ok());
        assert!(
            verify_owned_list(b"/usr\n/usr/bin\n/usr/bin/svode\n", expected.into_iter()).is_ok()
        );
        for bad in [
            b"/\n/usr\n/usr/bin\n/usr/bin/svode\n".as_slice(),
            b"/.\n/.\n/usr\n/usr/bin\n/usr/bin/svode\n",
            b"/.\n/usr\n/usr/bin\n",
            b"/.\n/usr\n/usr/bin\n/usr/bin/svode\n/usr/bin/svode\n",
            b"/.\n/usr\n/usr/bin\n/usr/bin/./svode\n",
            b"/.\n/usr\n/usr/bin\n//usr/bin/svode\n",
            b"/.\n/usr\n/usr/bin\n/usr/bin/svode",
            b"/.\n/usr\n/usr/bin\n/usr/bin/svode\n diversion\n",
        ] {
            assert!(verify_owned_list(bad, expected.into_iter()).is_err());
        }
    }
}
