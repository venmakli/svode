//! `svode project create` through the real binary outside any Project
//! (Stage 11 05): a Project-free command with a path relative to the
//! current directory, registered in the project list of the device, whose
//! JSON result without the envelope is the `structuredContent` of
//! `create_project`; later commands address the new Project from its
//! folder; existing and nested Projects, and an existing repository with a
//! remote whose write access is not verified, are refused before any write.
//! The envelope target names the path normalized, like the result.

#![cfg(unix)]

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::process::{BIN, TEST_IDENTIFIER, code, json_with, snapshot};
use serde_json::{Value, json};
use svode_core::project::registry;
use svode_tools::dispatch::call_tool;
use svode_tools::standalone::StandaloneHost;

fn has_git() -> bool {
    Command::new("git").arg("--version").output().is_ok()
}

/// A directory outside any Project with its own home, so the project list
/// of the device the commands register in is apart from the user's own.
struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    work: PathBuf,
    home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let work = base.join("work");
        let home = base.join("home");
        fs::create_dir_all(&work).unwrap();
        fs::create_dir_all(&home).unwrap();
        Self {
            _temp: temp,
            base,
            work,
            home,
        }
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("HOME", self.home.to_string_lossy().to_string()),
            (
                "XDG_CONFIG_HOME",
                self.home.join(".config").to_string_lossy().to_string(),
            ),
        ]
    }

    fn json(&self, cwd: &Path, args: &[&str]) -> (i32, Value) {
        let env = self.env();
        let env = env
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect::<Vec<_>>();
        json_with(cwd, args, None, &env)
    }

    fn human(&self, cwd: &Path, args: &[&str]) -> (i32, String) {
        let output = Command::new(BIN)
            .args(args)
            .current_dir(cwd)
            .env("SVODE_PRODUCT_IDENTIFIER", TEST_IDENTIFIER)
            .envs(self.env())
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
        )
    }

    /// The config directory of the device as the desktop app resolves it
    /// under this home.
    fn device(&self) -> PathBuf {
        let config = if cfg!(target_os = "macos") {
            self.home.join("Library/Application Support")
        } else {
            self.home.join(".config")
        };
        config.join(TEST_IDENTIFIER)
    }

    fn registered(&self) -> Vec<(String, String)> {
        if !registry::file(&self.device()).exists() {
            return Vec::new();
        }
        registry::read(&self.device())
            .unwrap()
            .spaces
            .into_iter()
            .map(|entry| (entry.id, entry.path))
            .collect()
    }
}

#[tokio::test]
async fn idle_topology_checks_ownership_without_requiring_unrelated_history() {
    use std::os::unix::fs::MetadataExt;
    use svode_core::routines::storage::database_path;
    use svode_runtime::{
        identity::RuntimeHost,
        local::{LocalOwner, server_lease_held},
    };

    let f = Fixture::new();
    let config = f.device();
    let host = RuntimeHost::open(&config).unwrap();
    registry::initialize_new_registry(&config).unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    owner
        .initialize_fresh_routine_discovery_for_test(&host)
        .unwrap();
    drop(owner);
    let anchor = config.join("routine-discovery-integrity-v1");
    let identity = config.join("runtime-identity.json");
    let evidence = |path: &Path| (fs::metadata(path).unwrap().ino(), fs::read(path).unwrap());
    let original = [evidence(&anchor), evidence(&identity)];
    assert!(!server_lease_held(&config).await.unwrap());
    let (exit, created) = f.json(&f.work, &["project", "create", "alpha"]);
    assert_eq!(exit, 0, "{created}");
    let alpha = f.work.join("alpha");
    assert_eq!(created["target"]["path"], alpha.to_str().unwrap());
    assert_eq!(created["session"]["addressing"], "per_command");
    let db = database_path(&alpha);
    let initial = evidence(&db);
    let (exit, space) = f.json(&alpha, &["space", "create", "child", "--name", "Child"]);
    assert_eq!(exit, 0, "{space}");
    assert_eq!(space["repositories"][0]["commit"]["by"], "manual");
    assert!(database_path(&alpha.join("child")).is_file());
    assert!(
        !Command::new("git")
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(&alpha)
            .output()
            .unwrap()
            .status
            .success()
    );
    let (exit, sibling) = f.json(&f.work, &["project", "create", "bravo"]);
    assert_eq!(exit, 0, "{sibling}");
    assert_eq!(evidence(&db), initial);
    assert_eq!([evidence(&anchor), evidence(&identity)], original);
    assert_eq!(f.registered().len(), 2);
    let registered = fs::read(registry::file(&config)).unwrap();
    let refused = || {
        let (exit, result) = f.json(&f.work, &["project", "create", "refused"]);
        assert_ne!(exit, 0, "{result}");
        assert_eq!(code(&result), "RUNTIME_UNAVAILABLE", "{result}");
        assert!(!f.work.join("refused").exists());
        assert_eq!(fs::read(registry::file(&config)).unwrap(), registered);
    };
    // A held election with no accepting Agent is not a cold invitation.
    let other = LocalOwner::elect_for_test(&host).unwrap();
    refused();
    drop(other);
    let saved = f.base.join("saved");
    for path in [
        &identity,
        &anchor,
        &config.join(".rt/d"),
        &f.work.join("bravo"),
    ] {
        fs::rename(path, &saved).unwrap();
        refused();
        assert!(!path.exists());
        fs::rename(&saved, path).unwrap();
    }
    fs::rename(&db, &saved).unwrap();
    let (exit, result) = f.json(&f.work, &["project", "create", "charlie"]);
    assert_eq!(exit, 0, "{result}");
    assert!(!db.exists());
    fs::write(&db, b"not a routine store").unwrap();
    let (exit, result) = f.json(&f.work, &["project", "create", "delta"]);
    assert_eq!(exit, 0, "{result}");
    assert_eq!(f.registered().len(), 4);
    assert_eq!(evidence(&saved), initial);
    assert_eq!(fs::read(&db).unwrap(), b"not a routine store");
    assert_eq!([evidence(&anchor), evidence(&identity)], original);
    assert!(!server_lease_held(&config).await.unwrap());
    assert!(!config.join(".rt/s").exists());
    assert!(!config.join(".rt/as").exists());
}

/// A result with its id, its folder and the initial branch, which follows
/// the Git config of the user, replaced.
fn comparable(mut value: Value, folder: &Path) -> Value {
    let id = value["project"]["id"].as_str().unwrap().to_string();
    value["repositories"][0]["initialBranch"] = Value::Null;
    let text = value
        .to_string()
        .replace(&id, "<id>")
        .replace(folder.to_str().unwrap(), "<folder>");
    serde_json::from_str(&text).unwrap()
}

#[tokio::test]
async fn a_project_created_outside_a_project_is_registered_and_later_commands_address_it() {
    if !has_git() {
        return;
    }
    let fixture = Fixture::new();
    let (exit, value) = fixture.json(
        &fixture.work,
        &["project", "create", "./acme", "--name", "Acme"],
    );
    assert_eq!(exit, 0, "{value}");
    assert_eq!(value["ok"], true);
    let acme = fixture.work.join("acme");
    let path = acme.to_string_lossy().to_string();
    assert_eq!(value["project"]["path"], path);
    assert_eq!(
        value["target"]["path"], path,
        "the target names it normalized"
    );
    assert_eq!(value["project"]["name"], "Acme");
    assert_eq!(value["session"]["addressing"], "per_command");
    assert!(
        value["session"]["hint"]
            .as_str()
            .unwrap()
            .contains(&format!("--project {path}")),
        "{value}"
    );
    let id = value["project"]["id"].as_str().unwrap().to_string();
    assert_eq!(fixture.registered(), [(id, path.clone())]);
    assert!(acme.join(".svode/config.json").is_file());
    assert!(
        !Command::new("git")
            .args(["rev-parse", "--verify", "HEAD"])
            .current_dir(&acme)
            .output()
            .unwrap()
            .status
            .success(),
        "the creation commits nothing"
    );

    // The JSON result without the envelope is the shared result of the
    // capability on the same input.
    let twin = fixture.base.join("twin");
    fs::create_dir_all(&twin).unwrap();
    let host = StandaloneHost::new("test").with_project_list_dir(twin.join("device"));
    let shared = call_tool(
        &host,
        None,
        "create_project",
        json!({ "path": twin.join("acme"), "name": "Acme" }),
    )
    .await
    .structured_content
    .unwrap();
    let mut own = value.clone();
    for key in ["schemaVersion", "ok", "target"] {
        own.as_object_mut().unwrap().remove(key);
    }
    assert_eq!(
        comparable(own, &acme),
        comparable(shared, &twin.join("acme"))
    );

    // Later commands address the new Project from its folder or by
    // `--project`.
    let (exit, listed) = fixture.json(&acme, &["page", "list"]);
    assert_eq!(exit, 0, "{listed}");
    assert_eq!(
        listed["target"]["projectPath"],
        svode_core::system_path::user_facing_path(&acme)
    );
    let (exit, info) = fixture.json(&fixture.work, &["--project", "acme", "project", "info"]);
    assert_eq!(exit, 0, "{info}");
    assert_eq!(info["projectName"], "Acme");

    let (exit, human) = fixture.human(&fixture.work, &["project", "create", "other"]);
    assert_eq!(exit, 0, "{human}");
    assert!(human.starts_with("Created project other at "), "{human}");
    for line in [
        "projectId ",
        &format!("path {}", fixture.work.join("other").display()),
        "repository . (new): commit manual",
        "next Each svode command addresses the project of its directory",
        "settings Svode Desktop → Settings → Git / Storage",
        ".svode/config.json",
    ] {
        assert!(human.contains(line), "{line}: {human}");
    }
    assert_eq!(fixture.registered().len(), 2);
}

#[test]
fn first_registration_stays_private_under_a_group_writable_umask() {
    use std::os::unix::fs::PermissionsExt;

    if !has_git() {
        return;
    }
    let fixture = Fixture::new();
    let create = |name: &str| {
        // Only the child process changes its umask.
        let output = Command::new("/bin/sh")
            .args(["-c", "umask 0002; exec \"$@\"", "project-create-umask"])
            .arg(BIN)
            .args(["project", "create", name, "--json"])
            .current_dir(&fixture.work)
            .env("SVODE_PRODUCT_IDENTIFIER", TEST_IDENTIFIER)
            .env_remove(common::process::ROUTINE_CALLER_TOKEN)
            .env("GIT_TERMINAL_PROMPT", "0")
            .envs(fixture.env())
            .output()
            .unwrap();
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        (output.status.code().unwrap(), reply)
    };

    let dir = fixture.device();
    let mode = || fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
    assert!(!dir.exists());
    let (exit, first) = create("first");
    assert_eq!(exit, 0, "{first}");
    assert_eq!(mode(), 0o700);
    let (exit, second) = create("second");
    assert_eq!(exit, 0, "{second}");
    assert_eq!(fixture.registered().len(), 2);

    fs::set_permissions(&dir, fs::Permissions::from_mode(0o775)).unwrap();
    let before = snapshot(&fixture.base);
    let (exit, denied) = create("third");
    assert_eq!(exit, 1, "{denied}");
    assert_eq!(code(&denied), "RUNTIME_UNAVAILABLE");
    assert_eq!(mode(), 0o775);
    assert_eq!(snapshot(&fixture.base), before);
}

#[test]
fn an_existing_or_nested_project_is_refused_before_any_write() {
    let fixture = Fixture::new();
    let (exit, value) = fixture.json(&fixture.work, &["project", "create", "acme"]);
    assert_eq!(exit, 0, "{value}");
    let acme = fixture.work.join("acme");
    let before = snapshot(&fixture.base);
    let registered = fixture.registered();

    let (exit, taken) = fixture.json(&fixture.work, &["project", "create", "acme"]);
    assert_eq!(exit, 1, "{taken}");
    assert_eq!(code(&taken), "PROJECT_ALREADY_EXISTS");

    let (exit, nested) = fixture.json(&acme, &["project", "create", "./docs/notes"]);
    assert_eq!(exit, 1, "{nested}");
    assert_eq!(code(&nested), "PROJECT_NESTED");
    assert_eq!(nested["error"]["project"], acme.to_string_lossy().as_ref());
    assert!(
        nested["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("svode space create"),
        "{nested}"
    );
    assert_eq!(
        nested["error"]["target"]["path"],
        acme.join("docs/notes").to_string_lossy().as_ref()
    );

    assert_eq!(snapshot(&fixture.base), before);
    assert_eq!(fixture.registered(), registered);
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}");
}

/// The current behavior for an existing repository with a remote and no
/// access evidence on the device: the Stage 9 mutation policy refuses it,
/// and since `git access verify` needs a Project, the hint names the step
/// that is reachable: Open folder in the desktop app, or the user.
#[test]
fn an_existing_repository_with_an_unverified_remote_is_refused_with_a_reachable_hint() {
    if !has_git() {
        return;
    }
    let fixture = Fixture::new();
    let code_dir = fixture.work.join("code");
    let remote = fixture.base.join("remote.git");
    fs::create_dir_all(&code_dir).unwrap();
    git(
        &fixture.base,
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    git(&code_dir, &["init", "-q"]);
    git(&code_dir, &["config", "user.email", "agent@example.com"]);
    git(&code_dir, &["config", "user.name", "Agent"]);
    git(&code_dir, &["config", "commit.gpgsign", "false"]);
    fs::write(code_dir.join("main.rs"), "fn main() {}\n").unwrap();
    git(&code_dir, &["add", "-A"]);
    git(&code_dir, &["commit", "-qm", "Code"]);
    git(
        &code_dir,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&code_dir, &["push", "-q", "-u", "origin", "HEAD"]);
    let before = snapshot(&fixture.base);

    let (exit, refused) = fixture.json(&fixture.work, &["project", "create", "code"]);
    assert_eq!(exit, 1, "{refused}");
    assert_eq!(code(&refused), "REPOSITORY_ACCESS_DENIED");
    let error = &refused["error"];
    assert_eq!(error["status"], "unknown", "{error}");
    assert_eq!(error["reason"], "not_checked", "{error}");
    assert_eq!(
        error["hint"],
        "Write access to this Git repository is not verified on this device. Create the project in Svode Desktop with Open folder, which creates and registers it there, or ask the user."
    );

    assert_eq!(snapshot(&fixture.base), before);
    assert!(fixture.registered().is_empty());
}
