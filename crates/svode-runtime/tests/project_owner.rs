//! Native common ownership fixtures, independent of Desktop and server
//! composition. Windows server composition is verified separately.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

use svode_runtime::identity::RuntimeHost;
use svode_runtime::local::{LocalError, LocalOwner, OwnerIdentity, Placement};

fn fixture_project(root: &Path) -> PathBuf {
    let project = root.join("project");
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(
        project.join(".svode/config.json"),
        r#"{"name":"Ownership fixture"}"#,
    )
    .unwrap();
    project
}

const ROLE_ENV: &str = "SVODE_COMMON_OWNER_TEST_ROLE";
const ROOT_ENV: &str = "SVODE_COMMON_OWNER_TEST_ROOT";

/// Can also be run explicitly on a physical host: hold with ROLE=hold and
/// a persistent disposable ROOT, run ROLE=observe against that root before
/// and after sleep/reboot, compare identity and the retained instance file.
#[tokio::test]
async fn common_owner_lifecycle_process() {
    let Ok(role) = std::env::var(ROLE_ENV) else {
        return;
    };
    let root = PathBuf::from(std::env::var_os(ROOT_ENV).unwrap());
    let host = RuntimeHost::open(&root.join("config")).unwrap();
    let owner = LocalOwner::embedded(&host).unwrap();
    let ready = root.join("owner.json");
    let project = root.join("project");

    if role == "hold" {
        let project = fixture_project(&root);
        let _lease = owner.claim_project(&project).unwrap();
        let pending = root.join("owner.pending");
        fs::write(&pending, serde_json::to_vec(&owner.identity()).unwrap()).unwrap();
        fs::rename(pending, &ready).unwrap();
        std::future::pending::<()>().await;
    } else if role == "observe" {
        let former: OwnerIdentity = serde_json::from_slice(&fs::read(&ready).unwrap()).unwrap();
        let alive = owner.instance_alive(former.instance_id);
        let project_owner = owner.project_owner(&project);
        let claim = owner.claim_project(&project);
        eprintln!(
            "former={former:?} alive={alive:?} project_owner={project_owner:?} claim={}",
            match claim {
                Ok(_) => "acquired".into(),
                Err(error) => error.to_string(),
            }
        );
    } else {
        panic!("unknown test role: {role}");
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn common_process_owns_physical_copy_and_crash_releases_same_evidence() {
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture_project(fixture.path());
    let independent_copy = fixture.path().join("another");
    fs::create_dir(&independent_copy).unwrap();
    let mut process = Process(
        Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "common_owner_lifecycle_process"])
            .env(ROLE_ENV, "hold")
            .env(ROOT_ENV, fixture.path())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let ready = fixture.path().join("owner.json");
    let former: OwnerIdentity = loop {
        if let Ok(bytes) = fs::read(&ready) {
            break serde_json::from_slice(&bytes).unwrap();
        }
        assert!(
            process.0.try_wait().unwrap().is_none(),
            "owner exited before claiming the project"
        );
        assert!(Instant::now() < deadline, "owner did not publish readiness");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(former.placement, Placement::Desktop);
    let host = RuntimeHost::open(&fixture.path().join("config")).unwrap();
    let observer = LocalOwner::embedded(&host).unwrap();
    assert_ne!(former.instance_id, observer.identity().instance_id);
    assert!(observer.instance_alive(former.instance_id).unwrap());
    assert_eq!(observer.project_owner(&project).unwrap(), Some(former));
    assert!(matches!(
        observer.claim_project(&project.join(".")),
        Err(LocalError::ProjectOwned(identity)) if identity == former
    ));
    #[cfg(windows)]
    {
        let case_alias = fixture.path().join("PROJECT");
        if case_alias.is_dir() {
            assert!(matches!(
                observer.claim_project(&case_alias),
                Err(LocalError::ProjectOwned(identity)) if identity == former
            ));
        }
    }
    let _separate = observer.claim_project(&independent_copy).unwrap();

    // Repeating the observation while the process is idle never times it out.
    std::thread::sleep(Duration::from_millis(30));
    assert!(observer.instance_alive(former.instance_id).unwrap());
    let instance_path = host
        .config_dir()
        .join(".rt")
        .join(format!("i-{}", former.instance_id.simple()));
    let same_file = same_file::Handle::from_path(&instance_path).unwrap();
    process.0.kill().unwrap();
    process.0.wait().unwrap();
    assert!(!observer.instance_alive(former.instance_id).unwrap());
    assert_eq!(observer.project_owner(&project).unwrap(), None);
    let new_lease = observer.claim_project(&project).unwrap();
    new_lease.validate(&project).unwrap();
    assert_eq!(
        same_file,
        same_file::Handle::from_path(&instance_path).unwrap()
    );
    // Missing evidence is not proof of a dead owner.
    assert!(observer.instance_alive(uuid::Uuid::new_v4()).is_err());
}

#[test]
fn common_project_hold_keeps_instance_live_until_last_consumer() {
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture_project(fixture.path());
    let config = fixture.path().join("config");
    let owner = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
    let contender = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
    let lease = owner.claim_project(&project).unwrap();
    let live_work_hold = lease.clone();
    let instance = owner.identity().instance_id;
    drop(owner);
    drop(lease);
    assert!(contender.instance_alive(instance).unwrap());
    assert!(matches!(
        contender.claim_project(&project),
        Err(LocalError::ProjectOwned(identity)) if identity.instance_id == instance
    ));
    drop(live_work_hold);
    assert!(!contender.instance_alive(instance).unwrap());
    assert_eq!(contender.project_owner(&project).unwrap(), None);
    assert!(contender.claim_project(&project).is_ok());
}

#[test]
fn common_leases_follow_renames_and_shared_aliases() {
    let fixture = tempfile::tempdir().unwrap();
    let project = fixture_project(fixture.path());
    let config = fixture.path().join("config");
    let owner = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
    let contender = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
    let first = owner.claim_project(&project).unwrap();
    let second = owner.claim_project(&project.join(".")).unwrap();
    let moved = fixture.path().join("renamed");
    fs::rename(&project, &moved).unwrap();
    fs::create_dir(&project).unwrap();
    assert!(matches!(
        first.validate(&project),
        Err(LocalError::WrongProject(_))
    ));
    first.validate(&moved).unwrap();
    assert!(matches!(
        contender.claim_project(&moved),
        Err(LocalError::ProjectOwned(_))
    ));
    let _new_folder = contender.claim_project(&project).unwrap();
    drop(first);
    assert!(matches!(
        contender.claim_project(&moved),
        Err(LocalError::ProjectOwned(_))
    ));
    drop(second);
    assert!(contender.claim_project(&moved).is_ok());
}
