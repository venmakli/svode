//! Machine-owned Git credential admission. No secret or helper output becomes
//! diagnostic data. A plan describes storage, not credentials.
use super::super::{GitError, cli::GitCli};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const MAX_FIELD: usize = 16 * 1024;
const MAX_CONFIG_ENTRIES: usize = 256;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum CredentialStorage {
    ConfiguredHelper,
    File { storage_path: PathBuf },
}

// The actual helper command is deliberately neither serialized nor exposed.
pub struct CredentialPlan {
    storage: CredentialStorage,
    configuration: [u8; 32],
}

impl CredentialPlan {
    pub fn storage(&self) -> &CredentialStorage {
        &self.storage
    }
}

fn refused() -> GitError {
    GitError::GitCommandFailed(
        "Git credential storage is unavailable or could not be verified".into(),
    )
}

fn changed() -> GitError {
    GitError::GitCommandFailed(
        "Git credential storage changed; inspect it again before entering credentials".into(),
    )
}

fn valid_field(value: &str) -> bool {
    !value.is_empty() && value.len() <= MAX_FIELD && !value.contains(['\r', '\n', '\0'])
}

/// Reject embedded HTTP credentials even when encoded; Git credential
/// protocol decodes its URL field, so encoded line delimiters are refused.
pub fn validate_http_remote(remote: &str) -> Result<(), GitError> {
    validate_public_http_remote(remote)?;
    if !remote
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
    {
        return Err(GitError::GitCommandFailed(
            "HTTPS is required for Git credential sign-in".into(),
        ));
    }
    Ok(())
}

/// Credential-free public HTTP clone URLs keep their existing behavior.
pub fn validate_public_http_remote(remote: &str) -> Result<(), GitError> {
    if !valid_field(remote) || remote != remote.trim() || remote.chars().any(char::is_whitespace) {
        return Err(refused());
    }
    let url = url::Url::parse(remote).map_err(|_| refused())?;
    let lower = remote.to_ascii_lowercase();
    let authority = remote
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(rest))
        .ok_or_else(refused)?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || authority.contains('@')
        || url.query().is_some()
        || url.fragment().is_some()
        || ["%00", "%0a", "%0d"]
            .iter()
            .any(|part| lower.contains(part))
    {
        return Err(refused());
    }
    Ok(())
}

/// User-provided clone URLs may contain an SSH user, not HTTP login or a
/// password in any transport URL.
pub fn contains_url_credentials(remote: &str) -> bool {
    let Some((scheme, rest)) = remote.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    let Some((userinfo, _)) = authority.rsplit_once('@') else {
        return false;
    };
    matches!(scheme.to_ascii_lowercase().as_str(), "http" | "https") || userinfo.contains(':')
}

/// A clone has no working tree yet. Keep its helper inspection outside any
/// repository, so a Desktop launched inside another project does not adopt
/// that project's local helper.
fn context(repo: Option<&Path>) -> Result<(PathBuf, Option<tempfile::TempDir>), GitError> {
    if let Some(repo) = repo {
        return Ok((repo.to_path_buf(), None));
    }
    let dir = tempfile::Builder::new()
        .prefix("svode-git-credential-")
        .tempdir()
        .map_err(|_| refused())?;
    Ok((dir.path().to_path_buf(), Some(dir)))
}

// The URL matcher is Git's own (one synthetic entry, no helper execution).
// Query each distinct key, in order, rather than --get-urlmatch on the full
// config, which would collapse the helper chain and lose empty resets.
async fn pattern_matches(
    cli: &GitCli,
    cwd: &Path,
    pattern: &str,
    remote: &str,
) -> Result<bool, GitError> {
    if !valid_field(pattern) || !pattern.contains("://") {
        return Err(refused());
    }
    let quoted = pattern.replace('\\', "\\\\").replace('"', "\\\"");
    let config = format!("[credential \"{quoted}\"]\n\thelper = svode-matches\n");
    let out = cli
        .credential_io(
            cwd,
            &[
                "config",
                "--file",
                "-",
                "--get-urlmatch",
                "credential.helper",
                remote,
            ],
            config.as_bytes(),
        )
        .await?;
    match out.0 {
        0 if out.1 == b"svode-matches\n" => Ok(true),
        1 if out.1.is_empty() => Ok(false),
        _ => Err(refused()),
    }
}

/// Ordered effective helper count and private fingerprint. No helper is
/// contacted during inspection.
async fn inspect(
    cli: &GitCli,
    cwd: &Path,
    remote: &str,
) -> Result<(Vec<Vec<u8>>, [u8; 32]), GitError> {
    let (code, config) = cli
        .credential_io(
            cwd,
            &[
                "config",
                "--null",
                "--includes",
                "--get-regexp",
                r"^credential(\..*)?\.(helper|usehttppath|username)$",
            ],
            b"",
        )
        .await?;
    if code != 0 && !(code == 1 && config.is_empty()) {
        return Err(refused());
    }
    if !config.is_empty() && config.last() != Some(&0) {
        return Err(refused());
    }
    let mut helpers = Vec::new();
    let mut matches = HashMap::<String, bool>::new();
    for (index, item) in config
        .strip_suffix(&[0])
        .unwrap_or(&config)
        .split(|byte| *byte == 0)
        .filter(|item| !item.is_empty())
        .enumerate()
    {
        if index >= MAX_CONFIG_ENTRIES {
            return Err(refused());
        }
        let split = item.iter().position(|b| *b == b'\n').ok_or_else(refused)?;
        let key = std::str::from_utf8(&item[..split]).map_err(|_| refused())?;
        let value = &item[split + 1..];
        if !key.ends_with(".helper") {
            continue;
        }
        let pattern = key
            .strip_prefix("credential.")
            .and_then(|key| key.strip_suffix(".helper"));
        let applies = if key == "credential.helper" {
            true
        } else if let Some(pattern) = pattern {
            if let Some(value) = matches.get(pattern) {
                *value
            } else {
                // A username-dependent helper cannot be selected before
                // the user enters a username. Do not guess its storage.
                let (scheme, rest) = pattern.split_once("://").ok_or_else(refused)?;
                let (authority, suffix) = rest.split_once('/').map_or((rest, ""), |(a, p)| (a, p));
                let applicable = if let Some((_, host)) = authority.rsplit_once('@') {
                    let without_user = format!("{scheme}://{host}/{suffix}");
                    if pattern_matches(cli, cwd, &without_user, remote).await? {
                        return Err(refused());
                    }
                    false
                } else {
                    pattern_matches(cli, cwd, pattern, remote).await?
                };
                matches.insert(pattern.to_owned(), applicable);
                applicable
            }
        } else {
            return Err(refused());
        };
        if applies {
            if value.is_empty() {
                helpers.clear();
            } else {
                helpers.push(value.to_vec());
            }
        }
    }
    Ok((helpers, Sha256::digest(&config).into()))
}

// Darwin extended ACLs can grant access beyond POSIX mode bits. Allow
// ordinary deny-only ACLs (e.g. the standard home directory deny-delete
// entry), but refuse any grant we cannot establish as account-only.
#[cfg(target_os = "macos")]
fn private_acl(path: &Path) -> bool {
    use libc::{c_char, c_int, c_void};
    use std::{ffi::CString, os::unix::ffi::OsStrExt, ptr};
    unsafe extern "C" {
        fn acl_get_file(path: *const c_char, kind: c_int) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, index: c_int, entry: *mut *mut c_void) -> c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // Values from Darwin sys/acl.h; no ACL is represented by ENOENT.
    const EXTENDED: c_int = 0x100;
    const DENY: c_int = 2;
    let acl = unsafe { acl_get_file(name.as_ptr(), EXTENDED) };
    if acl.is_null() {
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)
            && path.exists();
    }
    let mut index = 0; // ACL_FIRST_ENTRY
    let mut valid = false;
    for _ in 0..=169 {
        // Darwin's documented max extended entries.
        let mut entry = ptr::null_mut();
        if unsafe { acl_get_entry(acl, index, &mut entry) } != 0 {
            valid = std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL);
            break;
        }
        let mut tag = 0;
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 || tag != DENY {
            break;
        }
        index = -1; // ACL_NEXT_ENTRY
    }
    unsafe { acl_free(acl) };
    valid
}
#[cfg(all(unix, not(target_os = "macos")))]
fn private_acl(_path: &Path) -> bool {
    // On supported Linux filesystems the POSIX ACL mask is the mode's
    // group permissions; existing checks reject effective foreign access.
    true
}

#[cfg(unix)]
fn private_store(home: &Path, create: bool) -> Result<PathBuf, GitError> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let meta = fs::symlink_metadata(home).map_err(|_| refused())?;
    let uid = unsafe { libc::geteuid() };
    if !home.is_absolute()
        || !meta.is_dir()
        || meta.uid() != uid
        || meta.mode() & 0o022 != 0
        || !private_acl(home)
    {
        return Err(refused());
    }
    let path = home
        .canonicalize()
        .map_err(|_| refused())?
        .join(".git-credentials");
    match fs::symlink_metadata(&path) {
        Ok(meta)
            if meta.is_file()
                && meta.uid() == uid
                && meta.mode() & 0o077 == 0
                && meta.nlink() == 1
                && private_acl(&path) => {}
        Ok(_) => return Err(refused()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if create {
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(&path)
                    .map_err(|_| refused())?;
                if !private_acl(&path) {
                    return Err(refused());
                }
            }
        }
        Err(_) => return Err(refused()),
    }
    if !valid_field(path.to_str().ok_or_else(refused)?) {
        return Err(refused());
    }
    Ok(path)
}

#[cfg(not(unix))]
fn private_store(_home: &Path, _create: bool) -> Result<PathBuf, GitError> {
    // Do not enable a plaintext store without an account-only ACL proof.
    Err(refused())
}

pub async fn plan(
    cli: &GitCli,
    repo: Option<&Path>,
    remote: &str,
    home: &Path,
) -> Result<CredentialPlan, GitError> {
    validate_http_remote(remote)?;
    let (cwd, _neutral) = context(repo)?;
    let (helpers, configuration) = inspect(cli, &cwd, remote).await?;
    let storage = if !helpers.is_empty() {
        CredentialStorage::ConfiguredHelper
    } else {
        CredentialStorage::File {
            storage_path: private_store(home, false)?,
        }
    };
    Ok(CredentialPlan {
        storage,
        configuration,
    })
}

/// Execute approve, then independently fill the exact same context. A
/// successful no-op approve is not evidence, and helper stderr is never
/// exposed. The account's configured helper chain remains untouched.
pub async fn save(
    cli: &GitCli,
    repo: Option<&Path>,
    remote: &str,
    home: &Path,
    plan: &CredentialPlan,
    username: &str,
    password: &str,
) -> Result<(), GitError> {
    validate_http_remote(remote)?;
    if !valid_field(username) || !valid_field(password) {
        return Err(refused());
    }
    let (cwd, _neutral) = context(repo)?;
    let (helpers, fingerprint) = inspect(cli, &cwd, remote).await?;
    if fingerprint != plan.configuration {
        return Err(changed());
    }
    match &plan.storage {
        CredentialStorage::ConfiguredHelper if !helpers.is_empty() => {}
        CredentialStorage::File { storage_path: path } if helpers.is_empty() => {
            if &private_store(home, false)? != path {
                return Err(changed());
            }
            if &private_store(home, true)? != path {
                return Err(changed());
            }
            // Scope fallback to the requested remote, and to the actual
            // repository when one exists (local resets outrank global).
            // The only value written by Svode is a standard Git helper
            // pointing at the pre-disclosed private file.
            let helper = format!(
                "store --file '{}'",
                path.to_str().ok_or_else(refused)?.replace('\'', "'\\''")
            );
            let key = format!("credential.{remote}.helper");
            let scope = if repo.is_some() {
                "--local"
            } else {
                "--global"
            };
            let (code, _) = cli
                .credential_io(&cwd, &["config", scope, "--add", &key, &helper], b"")
                .await?;
            if code != 0 || inspect(cli, &cwd, remote).await?.0 != [helper.as_bytes().to_vec()] {
                return Err(refused());
            }
        }
        _ => return Err(changed()),
    }
    let payload = format!("url={remote}\nusername={username}\npassword={password}\n\n");
    let (code, _) = cli
        .credential_io(&cwd, &["credential", "approve"], payload.as_bytes())
        .await?;
    if code != 0 {
        return Err(refused());
    }
    let request = format!("url={remote}\nusername={username}\n\n");
    let (code, result) = cli
        .credential_io(&cwd, &["credential", "fill"], request.as_bytes())
        .await?;
    if let CredentialStorage::File { storage_path: path } = &plan.storage {
        if &private_store(home, false)? != path || !path.is_file() {
            return Err(refused());
        }
    }
    if code != 0 {
        return Err(refused());
    }
    let mut returned_user = None;
    let mut returned_password = None;
    for line in result.split(|b| *b == b'\n') {
        if let Some(value) = line.strip_prefix(b"username=") {
            if returned_user.replace(value).is_some() {
                return Err(refused());
            }
        } else if let Some(value) = line.strip_prefix(b"password=") {
            if returned_password.replace(value).is_some() {
                return Err(refused());
            }
        }
    }
    if returned_user != Some(username.as_bytes()) || returned_password != Some(password.as_bytes())
    {
        return Err(refused());
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    const REMOTE: &str = "https://fixture.invalid/team/repository.git";
    struct Fixture {
        _temp: tempfile::TempDir,
        home: PathBuf,
        repo: PathBuf,
        cli: GitCli,
    }
    impl Fixture {
        async fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let home = temp.path().join("home");
            let repo = temp.path().join("repo");
            fs::create_dir(&home).unwrap();
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
            fs::create_dir(&repo).unwrap();
            let wrapper = temp.path().join("git");
            let real = GitCli::detect().unwrap();
            svode_testkit::write_executable(&wrapper, format!("#!/bin/sh\nexport HOME='{}' XDG_CONFIG_HOME='{}' GIT_CONFIG_GLOBAL='{}/.gitconfig' GIT_CONFIG_NOSYSTEM=1\nunset GIT_CONFIG_COUNT GIT_CONFIG_PARAMETERS\nexec '{}' \"$@\"\n", home.display(),home.display(),home.display(),real.git_path().display())).unwrap();
            let cli = GitCli::for_test(wrapper);
            assert_eq!(cli.credential_io(&repo, &["init"], b"").await.unwrap().0, 0);
            Self {
                _temp: temp,
                home,
                repo,
                cli,
            }
        }
        async fn config(&self, args: &[&str]) {
            let mut command = vec!["config"];
            command.extend(args);
            assert_eq!(
                self.cli
                    .credential_io(&self.repo, &command, b"")
                    .await
                    .unwrap()
                    .0,
                0
            );
        }
        async fn plan(&self) -> Result<CredentialPlan, GitError> {
            plan(&self.cli, Some(&self.repo), REMOTE, &self.home).await
        }
        async fn save(&self, p: &CredentialPlan) -> Result<(), GitError> {
            save(
                &self.cli,
                Some(&self.repo),
                REMOTE,
                &self.home,
                p,
                "fixture-user",
                "synthetic-token",
            )
            .await
        }
    }
    #[tokio::test]
    async fn empty_effective_helper_enables_private_file_only_after_consent_and_reads_back() {
        let f = Fixture::new().await;
        f.config(&["--global", "--add", "credential.helper", "!exit 99"])
            .await;
        f.config(&["--local", "--add", "credential.helper", ""])
            .await;
        let p = f.plan().await.unwrap();
        let file = f
            .home
            .join(".git-credentials")
            .canonicalize()
            .unwrap_or_else(|_| f.home.canonicalize().unwrap().join(".git-credentials"));
        assert_eq!(
            p.storage(),
            &CredentialStorage::File {
                storage_path: file.clone()
            }
        );
        assert!(!file.exists());
        f.save(&p).await.unwrap();
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let bytes = fs::read(&file).unwrap();
        assert!(
            bytes
                .windows(b"synthetic-token".len())
                .any(|w| w == b"synthetic-token")
        );
        assert_eq!(
            f.plan().await.unwrap().storage(),
            &CredentialStorage::ConfiguredHelper
        );
    }
    #[tokio::test]
    async fn configured_helper_chain_is_retained_and_noop_or_mismatch_is_not_success() {
        let f = Fixture::new().await;
        f.config(&["--global", "--add", "credential.helper", "!exit 0"])
            .await;
        f.config(&[
            "--global",
            "--add",
            "credential.https://*.invalid/team.helper",
            "!exit 0",
        ])
        .await;
        f.config(&[
            "--global",
            "--add",
            "credential.https://fixture.invalid/other.helper",
            "!exit 99",
        ])
        .await;
        let p = f.plan().await.unwrap();
        assert_eq!(p.storage(), &CredentialStorage::ConfiguredHelper);
        let before = fs::read(f.home.join(".gitconfig")).unwrap();
        assert!(f.save(&p).await.is_err());
        assert_eq!(fs::read(f.home.join(".gitconfig")).unwrap(), before);
        assert!(!f.home.join(".git-credentials").exists());
        f.config(&["--local","--add","credential.helper","!f() { if test \"$1\" = get; then printf 'username=fixture-user\\npassword=wrong\\n'; else echo synthetic-token >&2; fi; }; f"]).await;
        let p = f.plan().await.unwrap();
        let failure = f.save(&p).await.unwrap_err().to_string();
        assert!(!failure.contains("synthetic-token"));
        assert!(!failure.contains("wrong"));
    }
    #[tokio::test]
    async fn stale_plan_and_unsafe_file_or_username_dependent_storage_refuse() {
        let f = Fixture::new().await;
        let p = f.plan().await.unwrap();
        f.config(&["--local", "--add", "credential.helper", "!exit 0"])
            .await;
        assert!(f.save(&p).await.is_err());
        assert!(!f.home.join(".git-credentials").exists());
        f.config(&["--local", "--unset-all", "credential.helper"])
            .await;
        let file = f.home.join(".git-credentials");
        fs::write(&file, "synthetic fixture").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(f.plan().await.is_err());
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(f.home.join("elsewhere"), &file).unwrap();
        assert!(f.plan().await.is_err());
        fs::remove_file(&file).unwrap();
        f.config(&[
            "--global",
            "--add",
            "credential.https://someone@fixture.invalid/team.helper",
            "!exit 0",
        ])
        .await;
        assert!(f.plan().await.is_err());
    }
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn account_mode_without_extended_acl_grants_is_required() {
        let f = Fixture::new().await;
        let file = f.home.join(".git-credentials");
        fs::write(&file, "synthetic").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            std::process::Command::new("/bin/chmod")
                .args(["+a", "everyone allow read"])
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        let result = f.plan().await;
        assert!(
            std::process::Command::new("/bin/chmod")
                .arg("-N")
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        assert!(result.is_err());
        assert!(f.plan().await.is_ok());
    }
    #[test]
    fn disallow_embedded_and_insecure_transport_and_protocol_injection() {
        for url in [
            "http://fixture.invalid/a",
            "https://name@fixture.invalid/a",
            "https://fixture.invalid/a%0Apassword=x",
            "https://fixture.invalid/a?token=x",
            "https://fixture.invalid/a\r\nusername=x",
        ] {
            assert!(validate_http_remote(url).is_err());
        }
        assert!(validate_public_http_remote("http://fixture.invalid/pub").is_ok());
        assert!(!valid_field("one\npassword=two"));
    }
}
