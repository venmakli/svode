use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use std::{env, fs};

use serde_json::{Value, json};
use svode_core::git::{cli::GitCli, ops};
use svode_core::project::registry::{self, RegistryError};
use svode_runtime::identity::{ProjectAddressError, RuntimeHost};
use uuid::Uuid;

#[test]
fn hosts_agree_on_first_start_and_keep_registry_addresses_across_restarts() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let config = root.join("installation");
    let project = root.join("project");
    let child = project.join("notes");
    fs::create_dir_all(child.join(".svode")).unwrap();
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(
        project.join(".svode/config.json"),
        r#"{"name":"Project","spaces":[{"id":"notes","path":"notes"}]}"#,
    )
    .unwrap();
    fs::write(child.join(".svode/config.json"), r#"{"name":"Notes"}"#).unwrap();
    registry::add(&config, "registry-entry", project.to_str().unwrap()).unwrap();
    let original_registry = fs::read(registry::file(&config)).unwrap();

    let mut processes = (0..4)
        .map(|index| start_host(root, root.join(format!("host-{index}.json"))))
        .collect::<Vec<_>>();
    wait_for(|| {
        processes
            .iter()
            .all(|(_, output)| output.with_extension("ready").exists())
    });
    fs::write(root.join("start"), []).unwrap();
    let embedded = RuntimeHost::open(&config).unwrap();
    assert_eq!(
        embedded.embedded_connection().identity(),
        embedded.identity().owner()
    );
    let address = embedded.local_project_address("registry-entry".into());
    let expected = inspect_host(&embedded);
    let mut instances = HashSet::from([expected["instanceId"].as_str().unwrap().to_owned()]);
    for (host, output) in &mut processes {
        assert!(host.wait().unwrap().success());
        let observed: Value = serde_json::from_slice(&fs::read(output).unwrap()).unwrap();
        for key in ["machine", "caller", "address", "project", "space"] {
            assert_eq!(observed[key], expected[key], "{key}");
        }
        assert!(instances.insert(observed["instanceId"].as_str().unwrap().to_owned()));
    }

    let mut foreign = address.clone();
    foreign.machine_id = Uuid::new_v4();
    assert!(matches!(
        embedded.resolve_project(&foreign),
        Err(ProjectAddressError::WrongMachine)
    ));
    let path_address = embedded.local_project_address(project.to_str().unwrap().into());
    assert!(matches!(
        embedded.resolve_project(&path_address),
        Err(ProjectAddressError::Registry(RegistryError::NotRegistered))
    ));
    assert!(
        embedded
            .resolve_space(&address, Some("not-registered"))
            .is_err()
    );
    assert_eq!(
        fs::read(registry::file(&config)).unwrap(),
        original_registry
    );

    let restarted = RuntimeHost::open(&config).unwrap();
    let restarted_address = restarted.local_project_address("registry-entry".into());
    assert_eq!(restarted_address, address);
    assert!(restarted.resolve_project(&address).is_ok());
    assert_ne!(
        restarted.identity().instance_id,
        embedded.identity().instance_id
    );
    registry::mutate(&config, |registry| {
        registry.spaces.push(registry.spaces[0].clone());
    })
    .unwrap();
    assert!(matches!(
        restarted.resolve_project(&address),
        Err(ProjectAddressError::Registry(RegistryError::Ambiguous))
    ));
}

fn start_host(root: &Path, output: PathBuf) -> (Child, PathBuf) {
    let child = Command::new(env::current_exe().unwrap())
        .args(["--ignored", "--exact", "independent_host_process"])
        .env("SVODE_IDENTITY_TEST_ROOT", root)
        .env("SVODE_IDENTITY_TEST_OUTPUT", &output)
        .spawn()
        .unwrap();
    (child, output)
}

#[test]
#[ignore = "started as an independent process by the first-start test"]
fn independent_host_process() {
    let root = PathBuf::from(env::var_os("SVODE_IDENTITY_TEST_ROOT").unwrap());
    let output = PathBuf::from(env::var_os("SVODE_IDENTITY_TEST_OUTPUT").unwrap());
    fs::write(output.with_extension("ready"), []).unwrap();
    wait_for(|| root.join("start").exists());
    let host = RuntimeHost::open(&root.join("installation")).unwrap();
    let result = serde_json::to_vec(&inspect_host(&host)).unwrap();
    fs::write(output, result).unwrap();
}

fn wait_for(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(
            Instant::now() < deadline,
            "host process did not reach the start barrier"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn inspect_host(host: &RuntimeHost) -> Value {
    let address = host.local_project_address("registry-entry".into());
    let project = host.resolve_project(&address).unwrap();
    let space = host.resolve_space(&address, Some("notes")).unwrap();
    json!({
        "machine": host.identity().machine,
        "instanceId": host.identity().instance_id,
        "caller": host.embedded_connection().identity(),
        "address": address,
        "project": project.path,
        "space": space.space_path,
    })
}

#[tokio::test]
async fn loading_identity_writes_only_installation_files_and_preserves_local_git_author() {
    let fixture = tempfile::tempdir().unwrap();
    let config = fixture.path().join("installation");
    let project = fixture.path().join("project");
    fs::create_dir(&project).unwrap();
    git(&project, &["init"]);
    git(
        &project,
        &["config", "--local", "user.name", "Local Git Author"],
    );
    git(
        &project,
        &["config", "--local", "user.email", "local@example.net"],
    );
    git(&project, &["config", "--local", "commit.gpgsign", "false"]);
    let git_config = project.join(".git/config");
    let original_git_config = fs::read(&git_config).unwrap();
    let cli = GitCli::detect().unwrap();
    fs::write(project.join("Page.md"), "before").unwrap();
    ops::add(&cli, &project, "Page.md").await.unwrap();
    assert!(ops::commit(&cli, &project, "Before").await.unwrap());
    let head = git(&project, &["rev-parse", "HEAD"]);
    let author = git(&project, &["log", "-1", "--format=%an <%ae>"]);
    registry::register(&config, &project).unwrap();

    let host = RuntimeHost::open(&config).unwrap();
    let project_id = host.projects().unwrap().spaces[0].id.clone();
    host.resolve_project(&host.local_project_address(project_id))
        .unwrap();
    assert_eq!(git(&project, &["status", "--porcelain"]), "");
    assert_eq!(git(&project, &["rev-parse", "HEAD"]), head);
    assert_eq!(fs::read(&git_config).unwrap(), original_git_config);

    fs::write(project.join("Page.md"), "after").unwrap();
    ops::add(&cli, &project, "Page.md").await.unwrap();
    assert!(ops::commit(&cli, &project, "After").await.unwrap());
    assert_eq!(author, "Local Git Author <local@example.net>");
    assert_eq!(git(&project, &["log", "-1", "--format=%an <%ae>"]), author);
}

fn git(project: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(project)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}
