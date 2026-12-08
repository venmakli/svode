use super::*;
use crate::identity::RuntimeHost;
use crate::lifecycle::{
    BootStart, Guarantees, HostCondition, Lifecycle, LoginSurvival, OwnerAction, RuntimeMode,
    Supervisor,
};
use crate::local::LocalOwner;
use crate::mcp::context::{CallerPaths, resolve_context};
use std::os::unix::fs::PermissionsExt;
use svode_core::actors::resolver::ActorCatalogState;
use svode_core::git::{access::RepositoryAccessState, state::GitRuntime};
use svode_core::page::nonce::WriteNonceRegistry;
use svode_core::project::registry;

struct Fixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
    services: SharedProjectSessionServices,
}

fn guarantees() -> Guarantees {
    Guarantees {
        mode: RuntimeMode::OnDemand,
        supervisor: Supervisor::Detached,
        last_logout: LoginSurvival::Unknown,
        boot_start: BootStart::NotStarted,
        condition: HostCondition::NoUserManager,
        action: OwnerAction::ConfigureSupervisor,
    }
}

impl Fixture {
    async fn new(idle: Duration, registered: bool) -> Self {
        let temp = tempfile::Builder::new()
            .prefix("short-owner-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        std::fs::create_dir_all(root.join(".svode")).unwrap();
        std::fs::write(
            root.join(".svode/config.json"),
            r#"{"name":"Root","spaces":[{"id":"child","path":"child"}]}"#,
        )
        .unwrap();
        std::fs::create_dir_all(root.join("child/.svode")).unwrap();
        std::fs::write(root.join("child/.svode/config.json"), r#"{"name":"Child"}"#).unwrap();
        let host = Arc::new(RuntimeHost::open(&base.join("config")).unwrap());
        registry::write(host.config_dir(), &registry::ProjectRegistry::default()).unwrap();
        if registered {
            registry::add(host.config_dir(), "saved", root.to_str().unwrap()).unwrap();
        }
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        owner
            .initialize_fresh_routine_discovery_for_test(&host)
            .unwrap();
        let (mut runtime, lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), owner.clone(), guarantees())
                .unwrap();
        runtime.protected_session_idle_for_test(idle);
        // These unserved fixtures have no stores. Complete physical
        // inventory is known; no operational clean claim is manufactured.
        let report = runtime
            .recover_complete_startup_with_test_observation(None, &|| panic!("no markers"))
            .await
            .unwrap();
        assert_eq!(report.prior, Some(vec![]));
        let services = SharedProjectSessionServices {
            git: Arc::new(GitRuntime::without_cli()),
            access: Arc::new(RepositoryAccessState::new()),
            nonces: Arc::new(WriteNonceRegistry::new()),
            actors: Arc::new(ActorCatalogState::new()),
            access_store: host.config_dir().join("repository-access.json"),
        };
        Self {
            _temp: temp,
            root,
            host,
            owner,
            runtime,
            lifecycle,
            services,
        }
    }

    async fn claim(&self, project: &Path, cwd: Option<&Path>) -> PreparedLocalMcpClaim {
        let target = resolve_context(
            Some(self.host.config_dir()),
            CallerPaths {
                project_path: Some(project),
                caller_cwd: cwd,
            },
            || None,
        )
        .unwrap()
        .unwrap();
        self.runtime.prepare_local_mcp_claim(&target).await.unwrap()
    }

    async fn request(&self, project: &Path, cwd: Option<&Path>) -> PreparedLocalMcpRequest {
        self.runtime
            .prepare_local_mcp_request(self.claim(project, cwd).await, self.services.clone())
            .await
            .unwrap()
    }

    async fn assert_no_effects(&self) {
        assert!(self.lifecycle.status().work.is_empty());
        assert!(self.runtime.index().project_roots().await.is_empty());
        assert!(
            self.runtime
                .routines()
                .open_keys_for_project(&self.root)
                .await
                .is_empty()
        );
        for root in [&self.root, &self.root.join("child")] {
            assert!(!root.join(".svode/index.db").exists());
            assert!(!root.join(".svode/routines.db").exists());
        }
    }

    async fn await_retired(&self) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if self.runtime.sessions().projects().await.is_empty()
                    && self.owner.project_owner(&self.root).unwrap().is_none()
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn protected_short_native_same_entry_services_and_claim_survive_request_cache() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let registry_before = std::fs::read(registry::file(f.host.config_dir())).unwrap();
    let first = f.request(&f.root, None).await;
    let second = f.request(&f.root, Some(&f.root.join("child"))).await;
    assert!(!first.uses_served_index());
    assert!(first.same_entry(&second));
    assert_eq!(second.target().active_space_id.as_deref(), Some("child"));
    let session = first.lease().entry.session.as_ref().unwrap();
    assert!(first.shares_services(&f.runtime, &f.services));
    assert!(std::ptr::eq(
        session.routine_stores(),
        f.runtime.routines().as_ref()
    ));
    assert!(std::ptr::eq(session.git(), f.services.git.as_ref()));
    assert!(std::ptr::eq(session.nonces(), f.services.nonces.as_ref()));
    assert!(std::ptr::eq(session.actors(), f.services.actors.as_ref()));
    assert!(session.project().is_none()); // prepared construction opens nothing
    assert!(session.index().project_roots().await.is_empty());
    assert_eq!(f.runtime.sessions().projects().await, [f.root.clone()]);
    assert!(
        f.runtime
            .sessions()
            .get_or_create(&f.root, f.runtime.index())
            .await
            .is_none()
    );
    assert!(
        f.runtime
            .sessions()
            .existing(&f.root, f.runtime.index())
            .await
            .is_none()
    );
    let mut wrong = f.services.clone();
    wrong.access = Arc::new(RepositoryAccessState::new());
    assert!(
        f.runtime
            .prepare_local_mcp_request(f.claim(&f.root, None).await, wrong)
            .await
            .is_err()
    );
    f.runtime.recheck_local_mcp_request(&first).await.unwrap();
    f.runtime.recheck_local_mcp_request(&second).await.unwrap();
    drop((first, second));
    assert_eq!(
        f.owner.project_owner(&f.root).unwrap(),
        Some(f.owner.identity())
    );
    let next = f.request(&f.root, None).await;
    assert!(next.shares_services(&f.runtime, &f.services));
    drop(next);
    f.assert_no_effects().await;
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    assert_eq!(
        std::fs::read(registry::file(f.host.config_dir())).unwrap(),
        registry_before
    );
}

#[tokio::test]
async fn protected_short_native_timeout_and_actual_inflight_close_keep_original_entry() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let request = f.request(&f.root, None).await;
    let session = request.lease().entry.session.as_ref().unwrap().clone();
    // Existing core binding only reads the Space cache; no pool is opened.
    session.open_project(&f.root).await.unwrap();
    let block_close = session.index().pools.clone().lock_owned().await;
    assert!(!f.runtime.sessions().close_at(&f.root).await);
    assert!(request.lease().entry.protected_closing());
    assert_eq!(f.runtime.sessions().projects().await, [f.root.clone()]);
    f.runtime.recheck_local_mcp_request(&request).await.unwrap();
    assert!(
        f.runtime
            .prepare_local_mcp_request(f.claim(&f.root, None).await, f.services.clone())
            .await
            .is_err()
    );
    drop(request);
    // Even after the request ended, actual resource closure is blocked
    // by the existing index's lock. No replacement session may appear.
    assert_eq!(f.runtime.sessions().projects().await, [f.root.clone()]);
    assert_eq!(
        f.owner.project_owner(&f.root).unwrap(),
        Some(f.owner.identity())
    );
    assert!(
        f.runtime
            .prepare_local_mcp_request(f.claim(&f.root, None).await, f.services.clone())
            .await
            .is_err()
    );
    drop(block_close);
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    assert!(!session.index().is_project_open(&f.root).await);
    f.assert_no_effects().await;
}

#[tokio::test]
async fn protected_short_native_idle_waits_for_actual_active_request_then_retires() {
    let idle = Duration::from_millis(60);
    let f = Fixture::new(idle, false).await;
    let request = f.request(&f.root, None).await;
    tokio::time::sleep(idle * 3).await;
    assert!(!request.lease().entry.protected_closing());
    assert_eq!(f.runtime.sessions().projects().await, [f.root.clone()]);
    assert_eq!(
        f.owner.project_owner(&f.root).unwrap(),
        Some(f.owner.identity())
    );
    f.runtime.recheck_local_mcp_request(&request).await.unwrap();
    drop(request);
    f.await_retired().await;
    f.assert_no_effects().await;
}

#[tokio::test]
async fn protected_short_native_unserved_registered_child_alias_keeps_original_target() {
    let f = Fixture::new(IDLE_CLOSE, true).await;
    let child = f.root.join("child");
    let first = f.request(&f.root, Some(&child)).await;
    let alias = f.request(&child, None).await;
    assert!(first.same_entry(&alias));
    assert!(!alias.uses_served_index());
    assert_eq!(alias.owner_project(), f.root);
    assert_eq!(
        alias.target().project_path,
        svode_core::system_path::user_facing_path(&child)
    );
    assert!(alias.target().active_space_id.is_none());
    assert_eq!(f.runtime.sessions().projects().await, [f.root.clone()]);
    assert!(f.owner.project_owner(&child).unwrap().is_none());
    drop((first, alias));
    assert!(f.runtime.sessions().close_at(&f.root).await);
    assert_eq!(
        f.owner.project_owner(&f.root).unwrap(),
        Some(f.owner.identity())
    );
    f.assert_no_effects().await;
}

#[tokio::test]
async fn protected_short_native_foreign_and_retarget_never_rebind_cached_entry() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let request = f.request(&f.root, None).await;
    let (foreign, _) =
        ProjectRuntime::prepared_startup_recovery(f.host.clone(), f.owner.clone(), guarantees())
            .unwrap();
    assert!(foreign.recheck_local_mcp_request(&request).await.is_err());
    assert!(
        foreign
            .prepare_local_mcp_request(f.claim(&f.root, None).await, f.services.clone())
            .await
            .is_err()
    );

    let parked = f.root.with_file_name("parked");
    std::fs::rename(&f.root, &parked).unwrap();
    std::fs::create_dir_all(f.root.join(".svode")).unwrap();
    std::fs::write(
        f.root.join(".svode/config.json"),
        r#"{"name":"Replacement"}"#,
    )
    .unwrap();
    assert!(f.runtime.recheck_local_mcp_request(&request).await.is_err());
    let target = resolve_context(
        None,
        CallerPaths {
            project_path: Some(&f.root),
            caller_cwd: None,
        },
        || None,
    )
    .unwrap()
    .unwrap();
    assert!(f.runtime.prepare_local_mcp_claim(&target).await.is_err());
    drop(request);
    assert_eq!(f.runtime.sessions().projects().await, [f.root.clone()]);
    assert_eq!(
        f.owner.project_owner(&parked).unwrap(),
        Some(f.owner.identity())
    );
    assert!(f.owner.project_owner(&f.root).unwrap().is_none());
    assert!(f.runtime.sessions().close_at(&f.root).await);
    assert!(f.owner.project_owner(&parked).unwrap().is_none());
    assert!(f.owner.project_owner(&f.root).unwrap().is_none());
    f.assert_no_effects().await;
}
