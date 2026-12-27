use super::*;
use crate::lifecycle::*;
use crate::project_runtime::{ProjectHost, ProjectRuntime};
use crate::project_runtime::{StartupRecoveryReport, StartupRecoveryState};
use std::{
    fs::{self, Permissions},
    os::unix::fs::PermissionsExt,
    path::PathBuf,
};
use svode_core::{
    git::access::RepositoryAccessState, index::IndexKey, project::registry,
    routines::storage::database_path,
};
struct NoEffects;
impl ProjectHost for NoEffects {
    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: crate::signals::ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

struct Fixture {
    root: tempfile::TempDir,
    config: PathBuf,
    project: PathBuf,
    project_id: String,
    host: RuntimeHost,
    owner: LocalOwner,
    lease: ProjectLease,
    runtime: ProjectRuntime,
}

impl Fixture {
    async fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("rd-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(root.path(), Permissions::from_mode(0o700)).unwrap();
        let base = root.path().canonicalize().unwrap();
        let config = base.join("cfg");
        let project = base.join("project");
        fs::create_dir_all(project.join("child/.svode")).unwrap();
        fs::create_dir_all(project.join(".svode")).unwrap();
        fs::write(
            project.join(".svode/config.json"),
            r#"{"name":"Project","spaces":[{"id":"child","path":"child"}]}"#,
        )
        .unwrap();
        fs::write(
            project.join("child/.svode/config.json"),
            r#"{"name":"Child"}"#,
        )
        .unwrap();
        let host = RuntimeHost::open(&config).unwrap();
        let project_id = registry::register(&config, &project).unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let lease = owner.claim_project(&project).unwrap();
        let runtime = ProjectRuntime::prepared_routines();
        runtime
            .open_claimed_project(&NoEffects, &project, lease.clone())
            .await
            .unwrap();
        runtime.await_index_tasks().await;
        // The actual prepared host's single verified owner, including
        // both per-Space stores (never a second SQLite pool for discovery).
        for (key, dir) in [
            (IndexKey::Root(project.clone()), project.clone()),
            (
                IndexKey::Space {
                    project: project.clone(),
                    space_id: "child".into(),
                },
                project.join("child"),
            ),
        ] {
            runtime
                .routines()
                .prepare_verified_initial(&key, &dir)
                .await
                .unwrap();
        }
        Self {
            root,
            config,
            project,
            project_id,
            host,
            owner,
            lease,
            runtime,
        }
    }
}

struct GlobalFixture {
    _root: tempfile::TempDir,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
}

impl GlobalFixture {
    async fn restart(f: Fixture) -> Self {
        Self::restart_with(f, |_| ()).await.0
    }

    async fn restart_with<T>(f: Fixture, after_close: impl FnOnce(&RuntimeHost) -> T) -> (Self, T) {
        let Fixture {
            root,
            config,
            host,
            owner,
            lease,
            runtime,
            ..
        } = f;
        runtime.close_all(&NoEffects).await;
        drop((runtime, lease, owner));
        let retained = after_close(&host);
        drop(host);
        (Self::open(root, &config).await, retained)
    }

    async fn open(root: tempfile::TempDir, config: &Path) -> Self {
        let host = Arc::new(RuntimeHost::open(config).unwrap());
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let (runtime, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            owner.clone(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Detached,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::NoUserManager,
                action: OwnerAction::ConfigureSupervisor,
            },
        )
        .unwrap();
        assert!(runtime.index().project_roots().await.is_empty());
        Self {
            _root: root,
            host,
            owner,
            runtime,
            lifecycle,
        }
    }

    fn work(&self, id: &str) -> Work {
        Work::Operation {
            operation: "fixture".into(),
            address: svode_protocol::RequestAddress::Project {
                project: self.host.local_project_address(id.to_owned()),
            },
        }
    }

    async fn assert_no_ordinary_open(&self) {
        assert!(self.runtime.index().project_roots().await.is_empty());
        assert!(self.lifecycle.status().work.is_empty());
    }
}

#[tokio::test]
async fn topology_and_current_project_readers_do_not_fence_each_other() {
    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    let path = project.with_file_name("other");
    let change = startup
        .runtime
        .begin_protected_topology(&path)
        .await
        .unwrap()
        .unwrap();

    // The independent project remains usable throughout the topology change.
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let reader = scope.spawn(|| {
            start.wait();
            (0..32).all(|_| startup.runtime.startup_allows_path(&project))
        });
        start.wait();
        let current = (0..16).all(|_| change.space_creation_current(None));
        let admitted = reader.join().unwrap();
        assert!(current && admitted, "topology={current} reader={admitted}");
    });

    assert!(change.space_creation_current(None));
    drop(change);
    assert!(startup.runtime.startup_allows_path(&project));
    assert!(!path.exists());
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn idle_topology_ignores_database_replacement() {
    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    let db = database_path(&project);
    let original = db.with_extension("original");
    fs::rename(&db, &original).unwrap();
    fs::copy(&original, &db).unwrap();
    assert!(
        startup
            .runtime
            .begin_protected_topology(&project)
            .await
            .is_ok()
    );
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn topology_rejects_replaced_child_even_if_registration_matches() {
    let fixture = Fixture::new().await;
    let project = fixture.project.clone();
    let startup = GlobalFixture::restart(fixture).await;
    startup.runtime.prove_clean_startup().await.unwrap();
    let mut change = startup
        .runtime
        .begin_protected_topology(&project)
        .await
        .unwrap()
        .unwrap();
    let destination = project.join("next");
    fs::create_dir_all(destination.join(".svode")).unwrap();
    fs::write(destination.join(".svode/config.json"), r#"{"name":"Next"}"#).unwrap();
    let mut config = svode_core::space_config::read(&project).unwrap();
    config.spaces.as_mut().unwrap()[0].path = "next".into();
    change.check_space_config(&config).unwrap();
    svode_core::space_config::write(&project, &config).unwrap();
    fs::rename(&destination, project.join("retained")).unwrap();
    fs::create_dir_all(destination.join(".svode")).unwrap();
    fs::write(destination.join(".svode/config.json"), r#"{"name":"Next"}"#).unwrap();
    assert!(change.finish().await.is_err());
    assert!(!database_path(&destination).exists());
    assert!(project.join("retained/.svode/config.json").exists());
    assert!(!startup.runtime.startup_allows_path(&project));
}

fn state(report: &StartupRecoveryReport, id: &str) -> StartupRecoveryState {
    report
        .projects
        .iter()
        .find(|project| project.address.project_id == id)
        .unwrap()
        .state
}

async fn add_clean(f: &Fixture, id: &str) -> PathBuf {
    let project = f.project.with_file_name(id);
    fs::create_dir_all(project.join(".svode")).unwrap();
    fs::write(project.join(".svode/config.json"), r#"{"name":"Clean"}"#).unwrap();
    registry::add(&f.config, id, project.to_str().unwrap()).unwrap();
    let claim = f.owner.claim_project(&project).unwrap();
    f.runtime
        .open_claimed_project(&NoEffects, &project, claim)
        .await
        .unwrap();
    f.runtime.await_index_tasks().await;
    f.runtime
        .routines()
        .prepare_verified_initial(&IndexKey::Root(project.clone()), &project)
        .await
        .unwrap();
    project
}

#[tokio::test]
async fn complete_startup_unavailable_preserves_claims_and_rejects_replacement_on_return() {
    use crate::mcp::context::{CallerPaths, resolve_context};

    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let active = f.project.clone();
    let folder = add_clean(&f, "disk").await;
    let parked = folder.with_file_name("offline");
    let config = f.config.clone();
    let registry_bytes = fs::read(registry::file(&config)).unwrap();
    let startup = GlobalFixture::restart(f).await;
    let scan = || startup.runtime.refresh_project_catalogue();
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    let database = fs::read(database_path(&folder)).unwrap();
    fs::rename(&folder, &parked).unwrap();
    // Disjoint projects keep using their own verified claims.
    drop(startup.lifecycle.admit(startup.work(&id)).unwrap());
    assert!(startup.lifecycle.admit(startup.work("disk")).is_err());
    let report = scan().await.unwrap();
    assert_eq!(state(&report, "disk"), StartupRecoveryState::Blocked);
    assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
    drop(startup.lifecycle.admit(startup.work(&id)).unwrap());
    let context = |path: &Path| {
        resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(path),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap()
    };
    let retained = startup
        .runtime
        .prepare_local_mcp_claim(&context(&active))
        .await
        .unwrap();
    assert!(!retained.is_ephemeral());
    assert!(
        startup
            .runtime
            .prepare_local_mcp_claim(&context(&parked))
            .await
            .is_err()
    );
    assert_eq!(
        startup.owner.project_owner(&parked).unwrap(),
        Some(startup.owner.identity())
    );
    assert!(
        startup
            .runtime
            .begin_protected_topology(&folder)
            .await
            .is_err()
    );
    assert!(!startup.lifecycle.stop_if_idle());
    assert!(
        !startup
            .lifecycle
            .stop_for_update(Some(&startup.lifecycle.status().confirmation))
    );
    // A copy of every logical record is not the former physical claim.
    fs::create_dir_all(folder.join(".svode")).unwrap();
    for name in ["config.json", "local.json", "routines.db"] {
        fs::copy(
            parked.join(".svode").join(name),
            folder.join(".svode").join(name),
        )
        .unwrap();
    }
    assert!(startup.runtime.recheck_local_mcp_claim(&retained).is_err());
    assert!(startup.lifecycle.admit(startup.work("disk")).is_err());
    for _ in 0..2 {
        assert!(scan().await.unwrap().state == StartupRecoveryState::Unknown);
        assert!(startup.lifecycle.admit(startup.work("disk")).is_err());
        assert!(!startup.lifecycle.stop_if_idle());
        assert_eq!(
            startup.owner.project_owner(&parked).unwrap(),
            Some(startup.owner.identity())
        );
    }
    fs::rename(&folder, folder.with_file_name("copy")).unwrap();
    fs::rename(&parked, &folder).unwrap();
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    drop(startup.lifecycle.admit(startup.work("disk")).unwrap());
    assert_eq!(fs::read(database_path(&folder)).unwrap(), database);
    assert_eq!(fs::read(registry::file(&config)).unwrap(), registry_bytes);
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn complete_startup_unavailable_does_not_forget_a_verified_registry_after_failed_observation()
{
    for malformed in [true, false] {
        let f = Fixture::new().await;
        let config = f.config.clone();
        let active = f.project.clone();
        let id = f.project_id.clone();
        let absent = active.with_file_name("absent");
        let file = active.join(".svode/config.json");
        let bytes = fs::read(&file).unwrap();
        registry::add(&config, "disk", absent.to_str().unwrap()).unwrap();
        let startup = GlobalFixture::restart(f).await;
        if malformed {
            fs::write(&file, b"{").unwrap();
        } else {
            std::os::unix::fs::symlink(absent.with_file_name("not-mounted"), &absent).unwrap();
        }
        let scan = || startup.runtime.refresh_project_catalogue();
        assert!(scan().await.unwrap().state == StartupRecoveryState::Unknown);
        assert!(startup.runtime.startup_catalogue_available());
        if malformed {
            fs::write(&file, &bytes).unwrap();
        } else {
            fs::remove_file(&absent).unwrap();
        }
        registry::remove(&config, "disk").unwrap();
        for _ in 0..2 {
            assert!(scan().await.unwrap().state == StartupRecoveryState::Unknown);
            assert!(!startup.runtime.startup_catalogue_available());
            assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
            assert!(!startup.lifecycle.stop_if_idle());
        }
        registry::add(&config, "disk", absent.to_str().unwrap()).unwrap();
        let report = scan().await.unwrap();
        assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
        assert_eq!(state(&report, "disk"), StartupRecoveryState::Blocked);
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_unavailable_preserves_observed_space_before_any_clean_publication() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let child = f.project.join("child");
    let parked = f.project.with_file_name("original-child");
    let dangling = f.project.with_file_name("disk");
    std::os::unix::fs::symlink(dangling.with_file_name("not-mounted"), &dangling).unwrap();
    registry::add(&f.config, "disk", dangling.to_str().unwrap()).unwrap();
    let startup = GlobalFixture::restart(f).await;
    let scan = || startup.runtime.refresh_project_catalogue();
    assert!(scan().await.unwrap().state == StartupRecoveryState::Unknown);
    fs::remove_file(dangling).unwrap();
    fs::rename(&child, &parked).unwrap();
    fs::create_dir_all(child.join(".svode")).unwrap();
    for name in ["config.json", "local.json", "routines.db"] {
        fs::copy(
            parked.join(".svode").join(name),
            child.join(".svode").join(name),
        )
        .unwrap();
    }
    assert!(scan().await.unwrap().state == StartupRecoveryState::Unknown);
    assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
    assert!(!startup.lifecycle.stop_if_idle());
    fs::rename(&child, child.with_file_name("replacement")).unwrap();
    fs::rename(&parked, &child).unwrap();
    let report = scan().await.unwrap();
    assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn complete_startup_unavailable_ready_space_overlap_stays_blocked_after_independent_return() {
    let f = Fixture::new().await;
    let disk = add_clean(&f, "disk").await;
    let parked = disk.with_file_name("offline");
    let id = f.project_id.clone();
    let child = f.project.join("child");
    registry::add(&f.config, "second-owner", child.to_str().unwrap()).unwrap();
    let startup = GlobalFixture::restart(f).await;
    let db = fs::read(database_path(&child)).unwrap();
    let authority = fs::read(child.join(".svode/local.json")).unwrap();
    fs::rename(&disk, &parked).unwrap();
    for attempt in 0..3 {
        if attempt == 1 {
            fs::rename(&parked, &disk).unwrap();
        }
        let report = startup.runtime.refresh_project_catalogue().await.unwrap();
        assert_eq!(report.state, StartupRecoveryState::Blocked);
        for address in [id.as_str(), "second-owner"] {
            assert_eq!(state(&report, address), StartupRecoveryState::Blocked);
            assert!(startup.lifecycle.admit(startup.work(address)).is_err());
        }
        assert_eq!(
            startup.lifecycle.admit(startup.work("disk")).is_ok(),
            attempt > 0
        );
        assert!(!startup.lifecycle.stop_if_idle());
        assert_eq!(fs::read(database_path(&child)).unwrap(), db);
        assert_eq!(
            fs::read(child.join(".svode/local.json")).unwrap(),
            authority
        );
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_unavailable_dangling_alias_invalid_registration_and_race_fail_closed() {
    for case in [
        "dangling",
        "ancestor",
        "relative",
        "duplicate",
        "changed",
        "not-dir",
        "physical",
    ] {
        let f = Fixture::new().await;
        let id = f.project_id.clone();
        let other = f.project.with_file_name("other");
        let path = match case {
            "dangling" => {
                std::os::unix::fs::symlink(other.with_file_name("nonexistent"), &other).unwrap();
                other
            }
            "ancestor" => {
                std::os::unix::fs::symlink(&f.project, &other).unwrap();
                other.join("absent")
            }
            "relative" => PathBuf::from("unknown/relative"),
            "not-dir" => {
                fs::write(&other, b"file").unwrap();
                other.join("absent")
            }
            "physical" => {
                std::os::unix::fs::symlink(&f.project, &other).unwrap();
                other
            }
            "duplicate" => {
                registry::add(&f.config, "ambiguous", other.to_str().unwrap()).unwrap();
                other
            }
            _ => other,
        };
        registry::add(&f.config, "missing", path.to_str().unwrap()).unwrap();
        let root = f.project.clone();
        let startup = GlobalFixture::restart(f).await;
        let (_, guard) = startup.runtime.observation_gate(&root).await;
        let attempt = startup.runtime.refresh_project_catalogue();
        tokio::pin!(attempt);
        if case == "changed" {
            std::future::poll_fn(|cx| {
                assert!(std::future::Future::poll(attempt.as_mut(), cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            fs::create_dir(&path).unwrap();
        }
        drop(guard);
        let report = attempt.await.unwrap();
        assert!(report.state == StartupRecoveryState::Unknown, "{case}");
        assert!(startup.lifecycle.admit(startup.work(&id)).is_err());
        assert!(!startup.lifecycle.stop_if_idle());
        assert_eq!(
            startup.runtime.startup_catalogue_available(),
            !matches!(case, "relative" | "duplicate")
        );
        startup.assert_no_ordinary_open().await;
    }
}

#[tokio::test]
async fn complete_startup_native_verified_empty_is_not_missing_or_unknown_installation() {
    for mode in ["empty", "missing-registry", "alias", "missing-root"] {
        let f = Fixture::new().await;
        let original = f.project.clone();
        let config = f.config.clone();
        let id = f.project_id.clone();
        if matches!(mode, "empty" | "missing-registry") {
            registry::remove(&config, &id).unwrap();
        } else if mode == "alias" {
            registry::add(&config, "alias", original.to_str().unwrap()).unwrap();
        } else {
            registry::add(
                &config,
                "missing",
                original.with_file_name("unavailable").to_str().unwrap(),
            )
            .unwrap();
        }
        let (startup, ()) = GlobalFixture::restart_with(f, |_| {
            if mode == "missing-registry" {
                fs::remove_file(registry::file(&config)).unwrap();
            }
        })
        .await;
        let report = startup.runtime.refresh_project_catalogue().await.unwrap();
        if mode == "empty" {
            assert_eq!(report.state, StartupRecoveryState::Clean);

            assert!(report.projects.is_empty());
            assert!(!startup.lifecycle.has_pending_work());
            assert!(startup.lifecycle.stop_if_idle());
        } else if mode == "missing-root" {
            assert_eq!(state(&report, "missing"), StartupRecoveryState::Blocked);
            assert_eq!(state(&report, &id), StartupRecoveryState::Clean);
            drop(startup.lifecycle.admit(startup.work(&id)).unwrap());
            assert!(startup.lifecycle.admit(startup.work("missing")).is_err());
            assert!(startup.lifecycle.has_pending_work());
            assert!(!startup.lifecycle.stop_if_idle());
        } else {
            assert_eq!(report.state, StartupRecoveryState::Unknown);

            assert!(startup.lifecycle.has_pending_work());
            assert!(!startup.lifecycle.stop_if_idle());
        }
        // Missing/aliased registry cannot authorize arbitrary reads; a
        // known available root may still be retained without opening it.
        assert_eq!(
            startup.runtime.owns_project(&original),
            mode == "missing-root"
        );
        if mode != "missing-root" {
            assert!(
                startup
                    .runtime
                    .routines()
                    .open_keys_for_project(&original)
                    .await
                    .is_empty()
            );
        }
        assert_eq!(registry::file(&config).exists(), mode != "missing-registry");
        startup.assert_no_ordinary_open().await;
    }
}
#[tokio::test]
async fn protected_short_native_registered_open_and_retire_drain_exact_short_or_served_entry() {
    use crate::mcp::context::{CallerPaths, resolve_context};
    use svode_core::{
        actors::resolver::ActorCatalogState, git::state::GitRuntime,
        page::nonce::WriteNonceRegistry, runtime::session::SharedProjectSessionServices,
    };

    // Existing actual prepared registered-store fixture. The short
    // selection itself never opens an index or operational store.
    let f = Fixture::new().await;
    let root = f.project.clone();
    let child = root.join("child");
    let startup = GlobalFixture::restart(f).await;
    assert_eq!(
        startup
            .runtime
            .refresh_project_catalogue()
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    let services = SharedProjectSessionServices {
        git: Arc::new(GitRuntime::without_cli()),
        access: Arc::new(RepositoryAccessState::new()),
        nonces: Arc::new(WriteNonceRegistry::new()),
        actors: Arc::new(ActorCatalogState::new()),
        access_store: startup.host.config_dir().join("repository-access.json"),
    };
    let target = |path: &Path| {
        resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(path),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap()
    };
    let claim = startup
        .runtime
        .prepare_local_mcp_claim(&target(&root))
        .await
        .unwrap();
    let short = startup
        .runtime
        .prepare_local_mcp_request(claim, services.clone())
        .await
        .unwrap();
    assert!(!short.uses_served_index());
    assert!(short.shares_services(&startup.runtime, &services));
    assert!(startup.runtime.index().project_roots().await.is_empty());

    // The existing actual ordinary open must not create/replace its index
    // while the short request still owns it, even after bounded timeout.
    assert!(
        startup
            .runtime
            .open_claimed_project(
                &NoEffects,
                &root,
                startup.owner.claim_project(&root).unwrap()
            )
            .await
            .is_err()
    );
    assert!(startup.runtime.index().project_roots().await.is_empty());
    startup
        .runtime
        .recheck_local_mcp_request(&short)
        .await
        .unwrap();
    drop(short);
    startup.runtime.sessions().close(&root).await;
    startup
        .runtime
        .open_claimed_project(
            &NoEffects,
            &root,
            startup.owner.claim_project(&root).unwrap(),
        )
        .await
        .unwrap();
    startup.runtime.await_index_tasks().await;
    assert!(startup.runtime.index().is_project_open(&root).await);

    let root_claim = startup
        .runtime
        .prepare_local_mcp_claim(&target(&root))
        .await
        .unwrap();
    let child_claim = startup
        .runtime
        .prepare_local_mcp_claim(&target(&child))
        .await
        .unwrap();
    let first = startup
        .runtime
        .prepare_local_mcp_request(root_claim, services.clone())
        .await
        .unwrap();
    let second = startup
        .runtime
        .prepare_local_mcp_request(child_claim, services.clone())
        .await
        .unwrap();
    assert!(first.uses_served_index() && second.uses_served_index());
    assert!(first.same_entry(&second));
    assert!(second.shares_services(&startup.runtime, &services));
    assert_eq!(second.owner_project(), root);
    assert_eq!(
        second.target().project_path,
        svode_core::system_path::user_facing_path(&child)
    );

    // No service/cache/store retirement while an accepted prepared
    // served-index holder is still active.
    startup
        .runtime
        .close_project(&NoEffects, &root, false)
        .await;
    assert!(startup.runtime.index().is_project_open(&root).await);
    assert!(startup.runtime.owns_project(&root));
    startup
        .runtime
        .recheck_local_mcp_request(&second)
        .await
        .unwrap();
    drop((first, second));
    // Closing the entry is not closing the already served owner.
    startup.runtime.sessions().close(&root).await;
    assert!(startup.runtime.index().is_project_open(&root).await);
    assert!(
        !startup
            .runtime
            .routines()
            .open_keys_for_project(&root)
            .await
            .is_empty()
    );
    startup
        .runtime
        .close_project(&NoEffects, &root, false)
        .await;
    assert!(!startup.runtime.index().is_project_open(&root).await);
    assert!(startup.lifecycle.status().work.is_empty());
}

#[tokio::test]
async fn local_mcp_work_native_registered_alias_and_distinct_nested_source_share_existing_retirement_fence()
 {
    use crate::error::AppError;
    use crate::mcp::context::{CallerPaths, resolve_context};
    use svode_core::{
        actors::resolver::ActorCatalogState, git::state::GitRuntime,
        page::nonce::WriteNonceRegistry, runtime::session::SharedProjectSessionServices,
    };
    use svode_protocol::RequestAddress;

    let f = Fixture::new().await;
    let root = f.project.clone();
    let child = root.join("child");
    let nested = root.join("distinct");
    fs::create_dir_all(nested.join(".svode")).unwrap();
    fs::write(nested.join(".svode/config.json"), r#"{"name":"Distinct"}"#).unwrap();
    let id = f.project_id.clone();
    let startup = GlobalFixture::restart(f).await;
    assert_eq!(
        startup
            .runtime
            .refresh_project_catalogue()
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    let services = SharedProjectSessionServices {
        git: Arc::new(GitRuntime::without_cli()),
        access: Arc::new(RepositoryAccessState::new()),
        nonces: Arc::new(WriteNonceRegistry::new()),
        actors: Arc::new(ActorCatalogState::new()),
        access_store: startup.host.config_dir().join("repository-access.json"),
    };
    let address = startup.host.local_project_address(id.clone());
    for (target_root, registered) in [(&child, true), (&nested, false)] {
        let target = resolve_context(
            Some(startup.host.config_dir()),
            CallerPaths {
                project_path: Some(target_root),
                caller_cwd: None,
            },
            || None,
        )
        .unwrap()
        .unwrap();
        let prepare = || async {
            let claim = startup
                .runtime
                .prepare_local_mcp_claim(&target)
                .await
                .unwrap();
            startup
                .runtime
                .prepare_local_mcp_request(claim, services.clone())
                .await
                .unwrap()
        };
        let prepared = prepare().await;
        let retiring = startup
            .lifecycle
            .begin_project_retirement(address.clone(), &root)
            .unwrap();
        assert!(
            startup
                .runtime
                .admit_local_mcp_request(&startup.lifecycle, prepared, services.clone())
                .await
                .is_err()
        );
        assert_eq!(startup.lifecycle.status().work.len(), 1); // only existing retirement
        drop(retiring);
        let admitted = startup
            .runtime
            .admit_local_mcp_request(&startup.lifecycle, prepare().await, services.clone())
            .await
            .unwrap();
        let visible = startup.lifecycle.status().work;
        assert_eq!(visible.len(), 1);
        let Work::Operation {
            operation,
            address: actual,
        } = &visible[0].work
        else {
            panic!("ordinary Operation")
        };
        assert_eq!(operation, "local_mcp_request");
        if registered {
            assert_eq!(
                actual,
                &RequestAddress::Project {
                    project: address.clone()
                }
            );
            assert_eq!(admitted.owner_project(), root);
            assert!(startup.owner.project_owner(&child).unwrap().is_none());
        } else {
            assert_eq!(actual, &RequestAddress::Host);
            assert_eq!(admitted.owner_project(), target_root);
            assert!(
                !serde_json::to_string(&visible)
                    .unwrap()
                    .contains(target_root.to_str().unwrap())
            );
        }
        assert_eq!(
            admitted.target().project_path,
            svode_core::system_path::user_facing_path(target_root)
        );
        startup
            .runtime
            .recheck_admitted_local_mcp_request(&startup.lifecycle, &admitted)
            .await
            .unwrap();
        let Err(AppError::ProjectLiveWork { work }) = startup
            .lifecycle
            .begin_project_retirement(address.clone(), &root)
        else {
            panic!("the same accepted physical Work must fence retirement")
        };
        assert_eq!(work, visible);
        drop(admitted);
        assert!(startup.lifecycle.status().work.is_empty());
        let owner_root = if registered { &root } else { &nested };
        startup.runtime.sessions().close(owner_root).await;
        if !registered {
            assert!(startup.owner.project_owner(&nested).unwrap().is_none());
        }
        drop(
            startup
                .lifecycle
                .begin_project_retirement(address.clone(), &root)
                .unwrap(),
        );
    }
    assert!(startup.runtime.owns_project(&root));
    assert!(!database_path(&nested).exists());
    assert!(!nested.join(".svode/index.db").exists());
    startup.assert_no_ordinary_open().await;
}

#[tokio::test]
async fn current_short_source_native_registered_alias_reads_physical_index_without_opening_history()
{
    use crate::mcp::context::{CallerPaths, resolve_context};
    use svode_core::{
        actors::resolver::ActorCatalogState, git::state::GitRuntime,
        page::nonce::WriteNonceRegistry, runtime::session::SharedProjectSessionServices,
    };

    let f = Fixture::new().await;
    let root = f.project.clone();
    let child = root.join("child");
    let (startup, ()) = GlobalFixture::restart_with(f, |_| {
        fs::remove_file(database_path(&child)).unwrap();
        fs::write(child.join("needle.md"), "---\ntitle: Needle\n---\n").unwrap();
    })
    .await;
    assert_eq!(
        startup
            .runtime
            .refresh_project_catalogue()
            .await
            .unwrap()
            .state,
        StartupRecoveryState::Clean
    );
    let services = SharedProjectSessionServices {
        git: Arc::new(GitRuntime::without_cli()),
        access: Arc::new(RepositoryAccessState::new()),
        nonces: Arc::new(WriteNonceRegistry::new()),
        actors: Arc::new(ActorCatalogState::new()),
        access_store: startup.host.config_dir().join("repository-access.json"),
    };
    let search = || {
        startup.runtime.read_project_knowledge_with_services(
            &root,
            Some(services.clone()),
            None,
            Some("Needle"),
            None,
            None,
            None,
            None,
            None,
            Default::default(),
        )
    };
    let closed = search().await.unwrap();
    assert_eq!(closed.search_items.len(), 1, "{closed:?}");
    assert_eq!(
        closed.search_items[0].source.space_id.as_deref(),
        Some("child")
    );
    assert!(!database_path(&child).exists());
    let target = resolve_context(
        Some(startup.host.config_dir()),
        CallerPaths {
            project_path: Some(&child),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    let admit = || async {
        let claim = startup
            .runtime
            .prepare_local_mcp_claim(&target)
            .await
            .unwrap();
        let prepared = startup
            .runtime
            .prepare_local_mcp_request(claim, services.clone())
            .await
            .unwrap();
        startup
            .runtime
            .admit_local_mcp_request(&startup.lifecycle, prepared, services.clone())
            .await
            .unwrap()
    };
    let key = IndexKey::Space {
        project: root.clone(),
        space_id: "child".into(),
    };
    let before_keys = startup
        .runtime
        .routines()
        .open_keys_for_project(&root)
        .await;
    assert!(before_keys.is_empty());
    let short = admit().await;
    assert!(!short.prepared().uses_served_index());
    assert_eq!(
        short.target().project_path,
        svode_core::system_path::user_facing_path(&child)
    );
    let result = startup
        .runtime
        .prepare_admitted_local_mcp_source(&startup.lifecycle, &short)
        .await
        .unwrap();
    assert_eq!(result.key, key);
    assert_eq!(result.space_dir, child);
    assert!(result.freshness.verified_at.is_some());
    assert!(startup.runtime.index().project_roots().await.is_empty());
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&child)
            .await
            .is_empty()
    );
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&root)
            .await
            .is_empty()
    );
    drop(short);
    startup.runtime.sessions().close(&root).await;
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&root)
            .await
            .is_empty()
    );

    startup
        .runtime
        .open_claimed_project(
            &NoEffects,
            &root,
            startup.owner.claim_project(&root).unwrap(),
        )
        .await
        .unwrap();
    startup.runtime.await_index_tasks().await;
    let open = search().await.unwrap();
    assert_eq!(open.search_items.len(), 1, "{open:?}");
    assert_eq!(open.search_items[0].node_id, closed.search_items[0].node_id);
    assert!(!database_path(&child).exists());
    let served = admit().await;
    assert!(served.prepared().uses_served_index());
    let served_pool = startup.runtime.index().existing_pool(&key).await.unwrap();
    let served_freshness = startup
        .runtime
        .index()
        .freshness(std::slice::from_ref(&key))
        .await
        .unwrap();
    let result = startup
        .runtime
        .prepare_admitted_local_mcp_source(&startup.lifecycle, &served)
        .await
        .unwrap();
    assert_eq!(result.key, key);
    assert_eq!(result.space_dir, child);
    assert_eq!(result.freshness.verified_at, served_freshness.verified_at);
    assert!(
        startup
            .runtime
            .routines()
            .open_keys_for_project(&child)
            .await
            .is_empty()
    );
    drop(served);
    startup.runtime.sessions().close(&root).await;
    assert!(!served_pool.is_closed());
    startup
        .runtime
        .close_project(&NoEffects, &root, false)
        .await;
    assert!(served_pool.is_closed());
    assert!(startup.lifecycle.status().work.is_empty());
}

#[cfg(any(target_os = "macos", windows))]
#[tokio::test]
async fn passive_observation_cannot_clear_the_recovery_fence() {
    let startup = GlobalFixture::restart(Fixture::new().await).await;
    for inventory in [false, true] {
        let snapshot = startup.lifecycle.passive_snapshot(0, inventory);
        assert!(snapshot.recovery);
        assert_eq!(
            snapshot.counts,
            crate::local::observation::WorkSummary::Detailed(Default::default())
        );
        assert!(!startup.lifecycle.stop_if_idle());
    }
    startup.assert_no_ordinary_open().await;
    startup.runtime.prove_clean_startup().await.unwrap();
    assert!(!startup.lifecycle.passive_snapshot(0, false).recovery);
}

#[tokio::test]
async fn unavailable_project_keeps_actual_work_while_independent_project_opens() {
    let f = Fixture::new().await;
    let id = f.project_id.clone();
    let project = f.project.clone();
    let parked = project.with_file_name("offline");
    let safe = add_clean(&f, "safe").await;
    let server = GlobalFixture::restart(f).await;
    let scan = || server.runtime.refresh_project_catalogue();
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    let lease = server.owner.claim_project(&project).unwrap();
    server
        .runtime
        .open_claimed_project(&NoEffects, &project, lease)
        .await
        .unwrap();
    server.runtime.await_index_tasks().await;
    let work = server.lifecycle.admit(server.work(&id)).unwrap();
    let before = server.lifecycle.status().work;
    let store = fs::read(database_path(&project)).unwrap();
    fs::rename(&project, &parked).unwrap();
    for _ in 0..2 {
        let report = scan().await.unwrap();
        assert_eq!(state(&report, &id), StartupRecoveryState::Blocked);
        assert_eq!(state(&report, "safe"), StartupRecoveryState::Clean);
        assert!(server.runtime.startup_allows_path(&safe));
        drop(server.lifecycle.admit(server.work("safe")).unwrap());
        assert!(server.lifecycle.admit(server.work(&id)).is_err());
        assert_eq!(server.lifecycle.status().work, before);
        assert_eq!(fs::read(database_path(&parked)).unwrap(), store);
    }
    let independent = server.owner.claim_project(&safe).unwrap();
    server
        .runtime
        .open_claimed_project(&NoEffects, &safe, independent)
        .await
        .unwrap();
    server.runtime.await_index_tasks().await;
    assert_eq!(server.lifecycle.status().work, before);
    fs::rename(&parked, &project).unwrap();
    assert_eq!(scan().await.unwrap().state, StartupRecoveryState::Clean);
    drop(work);
    server.runtime.close_all(&NoEffects).await;
    server.assert_no_ordinary_open().await;
}
