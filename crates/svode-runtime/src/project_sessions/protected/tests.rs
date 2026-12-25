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
        let (mut runtime, lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), owner.clone(), guarantees())
                .unwrap();
        runtime.protected_session_idle_for_test(idle);
        // A complete catalogue does not require opening an operational store.
        let report = runtime.refresh_project_catalogue().await.unwrap();
        assert_ne!(
            report.state,
            crate::project_runtime::StartupRecoveryState::Unknown
        );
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

#[tokio::test]
async fn local_mcp_work_native_unregistered_exact_task_outlives_waiter_and_confirmed_stop() {
    use crate::channel::RequestAddress;
    use crate::lifecycle::Work;

    let f = Fixture::new(IDLE_CLOSE, false).await;
    let prepared = f.request(&f.root, None).await;
    let entry = Arc::downgrade(&prepared.lease().entry);
    let before = f.lifecycle.status().confirmation;
    let admitted = f
        .runtime
        .admit_local_mcp_request(&f.lifecycle, prepared, f.services.clone())
        .await
        .unwrap();
    assert!(entry.ptr_eq(&Arc::downgrade(&admitted.prepared().lease().entry)));
    assert_eq!(admitted.owner_project(), f.root);
    assert!(admitted.matches_work(&f.lifecycle));
    f.runtime
        .recheck_admitted_local_mcp_request(&f.lifecycle, &admitted)
        .await
        .unwrap();
    let visible = f.lifecycle.status();
    assert_eq!(visible.work.len(), 1);
    assert!(
        matches!(&visible.work[0].work, Work::Operation { operation, address: RequestAddress::Host } if operation == "local_mcp_request")
    );
    let encoded = serde_json::to_string(&visible).unwrap();
    assert!(!encoded.contains(f.root.to_str().unwrap()));
    assert!(!encoded.contains("projectId"));
    // The redacted public operation is not a generic Host bypass.
    assert!(f.lifecycle.admit(visible.work[0].work.clone()).is_err());
    assert!(!f.lifecycle.stop_if_idle());
    assert!(!f.lifecycle.stop_for_update(None));
    assert!(!f.lifecycle.stop_for_update(Some(&before)));

    // The actual task consumes the opaque admission. Losing the waiter
    // cannot drop its original request or manufacture a completed outcome.
    let (started, ready) = tokio::sync::oneshot::channel();
    let (finish, outcome) = tokio::sync::oneshot::channel::<()>();
    let task = tokio::spawn(async move {
        let _held = admitted;
        started.send(()).unwrap();
        outcome.await.unwrap();
    });
    ready.await.unwrap();
    drop(task); // detach the waiter; the accepted task is still alive
    assert_eq!(f.lifecycle.status().work, visible.work);
    assert_eq!(
        f.owner.project_owner(&f.root).unwrap(),
        Some(f.owner.identity())
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            f.runtime.sessions().close_at(&f.root)
        )
        .await
        .is_err()
    );
    assert_eq!(f.lifecycle.status().work, visible.work);
    assert!(
        entry
            .upgrade()
            .is_some_and(|entry| entry.protected_closing())
    );
    // Ordinary confirmed Stop/Update semantics are unchanged. Confirmation
    // closes new admission, but does not remove the actual task's Work.
    assert!(f.lifecycle.stop_for_update(Some(&visible.confirmation)));
    assert!(f.lifecycle.status().stopping);
    assert_eq!(f.lifecycle.status().work, visible.work);
    assert_eq!(
        f.owner.project_owner(&f.root).unwrap(),
        Some(f.owner.identity())
    );

    finish.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !f.lifecycle.status().work.is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    assert!(!f.lifecycle.has_pending_work());
    f.assert_no_effects().await;
}

#[tokio::test]
async fn local_mcp_work_native_wrong_owner_services_registered_fence_and_stop_refuse() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let (_, foreign_lifecycle) =
        ProjectRuntime::prepared_startup_recovery(f.host.clone(), f.owner.clone(), guarantees())
            .unwrap();
    let prepared = f.request(&f.root, None).await;
    assert!(
        f.runtime
            .admit_local_mcp_request(&foreign_lifecycle, prepared, f.services.clone())
            .await
            .is_err()
    );
    assert!(foreign_lifecycle.status().work.is_empty());
    assert!(f.lifecycle.status().work.is_empty());

    let prepared = f.request(&f.root, None).await;
    let mut foreign_services = f.services.clone();
    foreign_services.nonces = Arc::new(WriteNonceRegistry::new());
    assert!(
        f.runtime
            .admit_local_mcp_request(&f.lifecycle, prepared, foreign_services)
            .await
            .is_err()
    );
    let prepared = f.request(&f.root, None).await;
    // A prepared cache/claim without admitted work is not ordinary Work.
    assert!(f.lifecycle.stop_if_idle());
    assert!(
        f.runtime
            .admit_local_mcp_request(&f.lifecycle, prepared, f.services.clone())
            .await
            .is_err()
    );
    assert!(f.lifecycle.status().work.is_empty());
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    f.assert_no_effects().await;

    // A verified registration permits one request without a Routine store.
    let registered = Fixture::new(IDLE_CLOSE, true).await;
    let prepared = registered.request(&registered.root, None).await;
    let admitted = registered
        .runtime
        .admit_local_mcp_request(&registered.lifecycle, prepared, registered.services.clone())
        .await
        .unwrap();
    assert_eq!(registered.lifecycle.status().work.len(), 1);
    drop(admitted);
    assert!(registered.lifecycle.status().work.is_empty());
    let prepared = registered.request(&registered.root, None).await;
    let path = registry::file(registered.host.config_dir());
    let before = std::fs::read(&path).unwrap();
    std::fs::write(&path, b"broken").unwrap();
    assert!(
        registered
            .runtime
            .admit_local_mcp_request(&registered.lifecycle, prepared, registered.services.clone())
            .await
            .is_err()
    );
    assert!(registered.lifecycle.status().work.is_empty());
    std::fs::write(path, before).unwrap();
    assert!(
        registered
            .runtime
            .sessions()
            .close_at(&registered.root)
            .await
    );
    assert_eq!(
        registered.owner.project_owner(&registered.root).unwrap(),
        Some(registered.owner.identity())
    );
    registered.assert_no_effects().await;
}

#[tokio::test]
async fn local_mcp_work_native_closing_request_cannot_become_admitted_work() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let prepared = f.request(&f.root, None).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            f.runtime.sessions().close_at(&f.root)
        )
        .await
        .is_err()
    );
    assert!(prepared.closing());
    assert!(
        f.runtime
            .admit_local_mcp_request(&f.lifecycle, prepared, f.services.clone())
            .await
            .is_err()
    );
    assert!(f.lifecycle.status().work.is_empty());
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    f.assert_no_effects().await;
}

#[tokio::test]
async fn local_mcp_work_native_map_wait_rechecks_original_source_and_election() {
    use std::future::{Future, poll_fn};
    use std::task::Poll;
    for mode in ["retarget", "election"] {
        let f = Fixture::new(IDLE_CLOSE, false).await;
        let prepared = f.request(&f.root, None).await;
        let map = f.runtime.sessions().inner.sessions.lock().await;
        let mut admission = Box::pin(f.runtime.admit_local_mcp_request(
            &f.lifecycle,
            prepared,
            f.services.clone(),
        ));
        poll_fn(|cx| {
            assert!(admission.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;
        let parked = f.root.with_file_name("parked");
        if mode == "retarget" {
            std::fs::rename(&f.root, &parked).unwrap();
            std::fs::create_dir_all(f.root.join(".svode")).unwrap();
            std::fs::write(
                f.root.join(".svode/config.json"),
                r#"{"name":"Replacement"}"#,
            )
            .unwrap();
        } else {
            std::fs::remove_file(f.host.config_dir().join(".rt/d")).unwrap();
        }
        drop(map);
        assert!(admission.await.is_err());
        assert!(f.lifecycle.status().work.is_empty());
        assert!(f.runtime.sessions().close_at(&f.root).await);
        if mode == "retarget" {
            assert!(f.owner.project_owner(&parked).unwrap().is_none());
        }
        assert!(f.owner.project_owner(&f.root).unwrap().is_none());
        f.assert_no_effects().await;
    }
}

#[tokio::test]
async fn local_mcp_work_native_retired_source_revokes_recheck_but_retains_actual_task_work() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let admitted = f
        .runtime
        .admit_local_mcp_request(
            &f.lifecycle,
            f.request(&f.root, None).await,
            f.services.clone(),
        )
        .await
        .unwrap();
    let (_, foreign_lifecycle) =
        ProjectRuntime::prepared_startup_recovery(f.host.clone(), f.owner.clone(), guarantees())
            .unwrap();
    assert!(
        f.runtime
            .recheck_admitted_local_mcp_request(&foreign_lifecycle, &admitted)
            .await
            .is_err()
    );
    let visible = f.lifecycle.status().work;
    let parked = f.root.with_file_name("parked");
    std::fs::rename(&f.root, &parked).unwrap();
    std::fs::create_dir_all(f.root.join(".svode")).unwrap();
    std::fs::write(
        f.root.join(".svode/config.json"),
        r#"{"name":"Replacement"}"#,
    )
    .unwrap();
    assert!(
        f.runtime
            .recheck_admitted_local_mcp_request(&f.lifecycle, &admitted)
            .await
            .is_err()
    );
    // Revocation neither releases the original physical claim nor claims
    // that the actual ordinary task has returned a successful outcome.
    assert_eq!(f.lifecycle.status().work, visible);
    assert!(f.lifecycle.has_pending_work());
    assert_eq!(
        f.owner.project_owner(&parked).unwrap(),
        Some(f.owner.identity())
    );
    assert!(f.owner.project_owner(&f.root).unwrap().is_none());
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            f.runtime.sessions().close_at(&f.root)
        )
        .await
        .is_err()
    );
    assert_eq!(f.lifecycle.status().work, visible);
    drop(admitted); // actual task end, not a readback or revoked proof
    assert!(f.lifecycle.status().work.is_empty());
    assert!(f.runtime.sessions().close_at(&f.root).await);
    assert!(f.owner.project_owner(&parked).unwrap().is_none());
    assert!(f.owner.project_owner(&f.root).unwrap().is_none());
    f.assert_no_effects().await;
}

async fn admit_source(f: &Fixture, cwd: Option<&Path>) -> AdmittedLocalMcpRequest {
    f.runtime
        .admit_local_mcp_request(
            &f.lifecycle,
            f.request(&f.root, cwd).await,
            f.services.clone(),
        )
        .await
        .unwrap()
}

#[tokio::test]
async fn current_short_source_native_unregistered_root_and_child_use_actual_short_and_shared_store()
{
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let registry_before = std::fs::read(registry::file(f.host.config_dir())).unwrap();
    std::fs::write(f.root.join("root-note.md"), "# Root note\n").unwrap();
    std::fs::write(f.root.join("child/child-note.md"), "# Child note\n").unwrap();
    std::fs::write(f.root.join("child/schema.yaml"), "columns: []\nviews: []\n").unwrap();
    let root = admit_source(&f, None).await;
    let child = admit_source(&f, Some(&f.root.join("child"))).await;
    assert!(root.prepared().same_entry(child.prepared()));
    let session = root.prepared().lease().entry.session.as_ref().unwrap();
    assert!(session.project().is_none());
    assert!(
        f.runtime
            .routines()
            .open_keys_for_project(&f.root)
            .await
            .is_empty()
    );
    let result = f
        .runtime
        .prepare_admitted_local_mcp_source(&f.lifecycle, &root)
        .await
        .unwrap();
    let root_key = IndexKey::Root(f.root.clone());
    assert_eq!(result.key, root_key);
    assert_eq!(result.space_dir, f.root);
    assert!(result.freshness.verified_at.is_some());
    assert!(
        f.runtime
            .routines()
            .open_keys_for_project(&f.root)
            .await
            .is_empty()
    );
    assert!(!f.root.join(".svode/routines.db").exists());
    assert!(!f.root.join("child/.svode/routines.db").exists());
    assert!(!f.root.join("child/.svode/index.db").exists());

    let child_result = f
        .runtime
        .prepare_admitted_local_mcp_source(&f.lifecycle, &child)
        .await
        .unwrap();
    let child_key = IndexKey::Space {
        project: f.root.clone(),
        space_id: "child".into(),
    };
    assert_eq!(child_result.key, child_key);
    assert_eq!(child_result.space_dir, f.root.join("child"));
    assert!(!f.root.join("child/.svode/routines.db").exists());
    for request in [&root, &child] {
        let source = f
            .runtime
            .guard_admitted_local_mcp_key(&f.lifecycle, request, None)
            .await
            .unwrap();
        f.runtime
            .prepare_guarded_local_mcp_source(&source, IndexPreparation::WithProjection)
            .await
            .unwrap();
    }
    let actual = f.runtime.routines().open_keys_for_project(&f.root).await;
    assert_eq!(actual.len(), 2);
    assert!(actual.contains(&root_key) && actual.contains(&child_key));
    for (key, file) in [(&root_key, "root-note.md"), (&child_key, "child-note.md")] {
        let pool = session.index().existing_pool(key).await.unwrap();
        let files =
            sqlx::query_scalar::<_, String>("SELECT file_path FROM pages ORDER BY file_path")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(files, [file]);
    }
    // An independent read-only test observer confirms that the actual
    // shared operational store, not an index-only substitute, was
    // reconciled from this child-owned index. No automatic event is made.
    let operational = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(f.root.join("child/.svode/routines.db"))
            .read_only(true)
            .create_if_missing(false),
    )
    .await
    .unwrap();
    let owners: Vec<String> =
        sqlx::query_scalar("SELECT owner_path FROM routine_owner_roots ORDER BY owner_path")
            .fetch_all(&operational)
            .await
            .unwrap();
    let baseline: Vec<String> = sqlx::query_scalar(
        "SELECT entry_path FROM routine_observation_baseline ORDER BY entry_path",
    )
    .fetch_all(&operational)
    .await
    .unwrap();
    assert_eq!(owners, ["."]);
    assert_eq!(baseline, ["child-note.md"]);
    let queued: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM routine_event_queue")
        .fetch_one(&operational)
        .await
        .unwrap();
    assert_eq!(queued, 0);
    operational.close().await;
    assert!(f.runtime.index().project_roots().await.is_empty());
    // Neither ordinary scope nor a raw key can use the current short
    // cache, even while this real request/claim exists.
    assert!(
        f.runtime
            .routines()
            .get_or_create(&root_key, &f.root)
            .await
            .is_err()
    );
    assert_eq!(
        std::fs::read(registry::file(f.host.config_dir())).unwrap(),
        registry_before
    );
    let index_pool = session.index().existing_pool(&root_key).await.unwrap();
    drop((root, child));
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    assert!(index_pool.is_closed());
    assert_eq!(
        f.runtime
            .routines()
            .open_keys_for_project(&f.root)
            .await
            .len(),
        2
    );
    assert!(f.lifecycle.status().work.is_empty());
    // The one placement owner (not short close) drains its shared cache.
    f.runtime.routines().close_all().await;
    assert!(
        f.runtime
            .routines()
            .open_keys_for_project(&f.root)
            .await
            .is_empty()
    );
}

#[tokio::test]
async fn current_short_source_native_unknown_history_allows_search_but_refuses_mutation() {
    for mode in ["lost", "corrupt"] {
        let f = Fixture::new(IDLE_CLOSE, false).await;
        let admitted = admit_source(&f, None).await;
        let db = f.root.join(".svode/routines.db");
        if mode == "lost" {
            svode_core::routines::authority::mark_storage_ready(&f.root).unwrap();
        } else {
            std::fs::write(&db, b"not sqlite").unwrap();
        }
        let local = f.root.join(".svode/local.json");
        let before_db = std::fs::read(&db).ok();
        let before_local = std::fs::read(&local).ok();
        let result = f
            .runtime
            .prepare_admitted_local_mcp_source(&f.lifecycle, &admitted)
            .await
            .unwrap();
        assert!(result.freshness.verified_at.is_some());
        assert!(f.root.join(".svode/index.db").exists());
        let source = f
            .runtime
            .guard_admitted_local_mcp_key(&f.lifecycle, &admitted, None)
            .await
            .unwrap();
        assert!(
            f.runtime
                .prepare_guarded_local_mcp_source(&source, IndexPreparation::WithProjection)
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&db).ok(), before_db);
        assert_eq!(std::fs::read(&local).ok(), before_local);
        assert!(
            f.runtime
                .routines()
                .open_keys_for_project(&f.root)
                .await
                .is_empty()
        );
        assert!(f.lifecycle.has_pending_work());
        drop(admitted);
        assert!(f.runtime.sessions().close_at(&f.root).await);
        f.await_retired().await;
    }
}

#[tokio::test]
async fn current_short_source_native_rechecks_after_existing_index_pool_lock_wait() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let admitted = admit_source(&f, None).await;
    f.runtime
        .prepare_admitted_local_mcp_source(&f.lifecycle, &admitted)
        .await
        .unwrap();
    let session = admitted.prepared().lease().entry.session.as_ref().unwrap();
    let lock = session.index().pools.lock().await;
    let mut waiting = Box::pin(
        f.runtime
            .prepare_admitted_local_mcp_source(&f.lifecycle, &admitted),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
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
    drop(lock);
    assert!(waiting.await.is_err());
    assert!(!f.root.join(".svode/index.db").exists());
    assert!(!f.root.join(".svode/routines.db").exists());
    assert!(f.lifecycle.has_pending_work());
    assert_eq!(
        f.owner.project_owner(&parked).unwrap(),
        Some(f.owner.identity())
    );
    drop(admitted);
    assert!(f.runtime.sessions().close_at(&f.root).await);
    assert!(f.owner.project_owner(&parked).unwrap().is_none());
    f.runtime.routines().close_all().await;
}

#[tokio::test]
async fn current_short_source_native_replaced_storage_during_pool_wait_is_not_adopted() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let admitted = admit_source(&f, None).await;
    f.runtime
        .prepare_admitted_local_mcp_source(&f.lifecycle, &admitted)
        .await
        .unwrap();
    let session = admitted.prepared().lease().entry.session.as_ref().unwrap();
    let lock = session.index().pools.lock().await;
    let mut waiting = Box::pin(
        f.runtime
            .prepare_admitted_local_mcp_source(&f.lifecycle, &admitted),
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(50), &mut waiting)
            .await
            .is_err()
    );
    let storage = f.root.join(".svode");
    let parked = f.root.with_file_name("parked-storage");
    std::fs::rename(&storage, &parked).unwrap();
    std::fs::create_dir(&storage).unwrap();
    std::fs::copy(parked.join("config.json"), storage.join("config.json")).unwrap();
    drop(lock);
    assert!(waiting.await.is_err());
    assert!(!storage.join("index.db").exists());
    assert!(!storage.join("routines.db").exists());
    assert!(!storage.join("local.json").exists());
    assert!(f.lifecycle.has_pending_work());
    drop(admitted);
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    f.runtime.routines().close_all().await;
}

#[tokio::test]
async fn current_short_source_native_active_request_finishes_on_same_closing_entry() {
    let f = Fixture::new(IDLE_CLOSE, false).await;
    let admitted = admit_source(&f, None).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            f.runtime.sessions().close_at(&f.root)
        )
        .await
        .is_err()
    );
    assert!(admitted.prepared().closing());
    // This is the original admitted task, not a fresh request sneaking
    // into a closing entry. Its real source remains owned throughout.
    let result = f
        .runtime
        .prepare_admitted_local_mcp_source(&f.lifecycle, &admitted)
        .await
        .unwrap();
    assert_eq!(result.key, IndexKey::Root(f.root.clone()));
    assert!(f.lifecycle.has_pending_work());
    assert!(
        f.runtime
            .prepare_local_mcp_request(f.claim(&f.root, None).await, f.services.clone())
            .await
            .is_err()
    );
    drop(admitted);
    assert!(f.runtime.sessions().close_at(&f.root).await);
    f.await_retired().await;
    assert!(f.lifecycle.status().work.is_empty());
    f.runtime.routines().close_all().await;
}
