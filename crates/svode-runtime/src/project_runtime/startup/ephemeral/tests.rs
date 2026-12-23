use super::*;
use crate::lifecycle::{
    BootStart, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use crate::mcp::context::{CallerPaths, resolve_context};
use std::future::{Future, poll_fn};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::task::Poll;

struct Fixture {
    _temp: tempfile::TempDir,
    base: PathBuf,
    host: Arc<RuntimeHost>,
    owner: LocalOwner,
    runtime: ProjectRuntime,
    lifecycle: Lifecycle,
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
    fn new() -> Self {
        let temp = tempfile::Builder::new()
            .prefix("local-mcp-")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let base = temp.path().canonicalize().unwrap();
        let host = Arc::new(RuntimeHost::open(&base.join("config")).unwrap());
        registry::write(host.config_dir(), &registry::ProjectRegistry::default()).unwrap();
        let owner = LocalOwner::elect_for_test(&host).unwrap();
        let (runtime, lifecycle) =
            ProjectRuntime::prepared_startup_recovery(host.clone(), owner.clone(), guarantees())
                .unwrap();
        Self {
            _temp: temp,
            base,
            host,
            owner,
            runtime,
            lifecycle,
        }
    }

    async fn startup(&self) -> StartupRecoveryReport {
        self.runtime.refresh_project_catalogue().await.unwrap()
    }

    fn target(&self, root: &Path, cwd: Option<&Path>) -> ActiveProjectContext {
        resolve_context(
            Some(self.host.config_dir()),
            CallerPaths {
                project_path: Some(root),
                caller_cwd: cwd,
            },
            || None,
        )
        .unwrap()
        .unwrap()
    }

    async fn assert_no_effects(&self, roots: &[&Path]) {
        self.assert_no_open(roots, None).await;
    }

    async fn assert_no_open(&self, roots: &[&Path], registered: Option<&Path>) {
        assert!(self.lifecycle.status().work.is_empty());
        assert!(self.runtime.served_roots.lock().unwrap().is_empty());
        assert!(self.runtime.index().project_roots().await.is_empty());
        assert!(self.runtime.index_tasks.lock().unwrap().is_empty());
        for root in roots {
            assert!(!root.join(".svode/routines.db").exists());
            assert!(!root.join(".svode/index.db").exists());
            assert!(
                self.runtime
                    .routines()
                    .open_keys_for_project(root)
                    .await
                    .is_empty()
            );
            assert_eq!(
                self.runtime.claimed_project_for_path(root).as_deref(),
                registered
            );
            assert_eq!(
                self.runtime.hold_project(root).is_some(),
                registered == Some(*root)
            );
        }
    }
}

fn project(root: &Path, child: Option<&str>) {
    std::fs::create_dir_all(root.join(".svode")).unwrap();
    let spaces = child.map_or_else(Vec::new, |name| {
        std::fs::create_dir_all(root.join(name)).unwrap();
        vec![serde_json::json!({"id": name, "path": name})]
    });
    std::fs::write(
        root.join(".svode/config.json"),
        serde_json::to_vec(&serde_json::json!({"name": "Fixture", "spaces": spaces})).unwrap(),
    )
    .unwrap();
}

#[tokio::test]
async fn ephemeral_native_complete_empty_claim_shares_exact_generation_until_last_observation() {
    let f = Fixture::new();
    let root = f.base.join("outside-home");
    let child = root.join("child");
    let nested = root.join("nested");
    project(&root, Some("child"));
    project(&child, None);
    project(&nested, None);
    let root_target = f.target(&root, None);
    let child_target = f.target(&root, Some(&child));
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&child_target)
            .await
            .is_err()
    );
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert_eq!(f.startup().await.state, StartupRecoveryState::Clean);
    let before = std::fs::read(registry::file(f.host.config_dir())).unwrap();

    let first = f
        .runtime
        .prepare_local_mcp_claim(&root_target)
        .await
        .unwrap();
    let generation = first.lease.observe_generation();
    let second = f
        .runtime
        .prepare_local_mcp_claim(&child_target)
        .await
        .unwrap();
    assert!(first.is_ephemeral() && second.is_ephemeral());
    assert_eq!(first.owner_project(), root);
    assert_eq!(second.target().active_space_id.as_deref(), Some("child"));
    assert!(second.lease.matches_generation(&generation));
    assert_eq!(
        f.owner.project_owner(&root).unwrap(),
        Some(f.owner.identity())
    );
    assert_eq!(f.runtime.claims.lock().unwrap().len(), 1);
    f.runtime.recheck_local_mcp_claim(&first).unwrap();
    f.runtime.recheck_local_mcp_claim(&second).unwrap();

    // A ready child of this claimed source cannot become a second claim,
    // while a genuinely distinct nested source still follows explicit path.
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&child, None))
            .await
            .is_err()
    );
    let distinct = f
        .runtime
        .prepare_local_mcp_claim(&f.target(&nested, None))
        .await
        .unwrap();
    assert_eq!(distinct.owner_project(), nested);
    assert_eq!(f.runtime.claims.lock().unwrap().len(), 2);
    drop(distinct);
    assert!(f.owner.project_owner(&nested).unwrap().is_none());

    assert!(
        f.lifecycle
            .admit(Work::Operation {
                operation: "not admitted".into(),
                address: RequestAddress::Host
            })
            .is_err()
    );
    f.assert_no_effects(&[&root, &child, &nested]).await;
    assert_eq!(
        std::fs::read(registry::file(f.host.config_dir())).unwrap(),
        before
    );
    drop(first);
    assert!(f.runtime.claims.lock().unwrap().contains_key(&root));
    f.runtime.recheck_local_mcp_claim(&second).unwrap();
    drop(second);
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert!(f.owner.project_owner(&root).unwrap().is_none());
    assert!(f.owner.project_owner(&child).unwrap().is_none());
}

#[tokio::test]
async fn ephemeral_native_registered_root_and_ready_child_alias_use_same_existing_claim() {
    let f = Fixture::new();
    let root = f.base.join("registered");
    let child = root.join("child");
    let nested = root.join("distinct");
    let alias = f.base.join("alias");
    project(&root, Some("child"));
    project(&child, None);
    project(&nested, None);
    symlink(&root, &alias).unwrap();
    registry::add(f.host.config_dir(), "saved", alias.to_str().unwrap()).unwrap();
    assert_ne!(f.startup().await.state, StartupRecoveryState::Unknown);
    // The verified registration supplies one claim without opening a store.

    let registered_lease = f.runtime.claims.lock().unwrap()[&root]
        .lease
        .observe_generation();
    let root_target = f.target(&alias, Some(&alias.join("child")));
    let child_target = f.target(&alias.join("child"), None);
    let claim = f
        .runtime
        .prepare_local_mcp_claim(&root_target)
        .await
        .unwrap();
    let child_claim = f
        .runtime
        .prepare_local_mcp_claim(&child_target)
        .await
        .unwrap();
    assert!(!claim.is_ephemeral() && !child_claim.is_ephemeral());
    assert_eq!(claim.owner_project(), root);
    assert_eq!(child_claim.owner_project(), root);
    assert_eq!(claim.target().active_space_id.as_deref(), Some("child"));
    assert_eq!(
        child_claim.target().project_path,
        system_path::user_facing_path(&child)
    );
    assert_eq!(child_claim.target().active_space_id, None);
    assert!(claim.lease.matches_generation(&registered_lease));
    assert!(child_claim.lease.matches_generation(&registered_lease));
    assert_eq!(f.runtime.claims.lock().unwrap().len(), 1);
    assert!(f.owner.project_owner(&child).unwrap().is_none());
    let distinct = f
        .runtime
        .prepare_local_mcp_claim(&f.target(&nested, None))
        .await
        .unwrap();
    assert!(distinct.is_ephemeral());
    drop(distinct);

    let (foreign_runtime, _) =
        ProjectRuntime::prepared_startup_recovery(f.host.clone(), f.owner.clone(), guarantees())
            .unwrap();
    assert!(foreign_runtime.recheck_local_mcp_claim(&claim).is_err());
    f.runtime.recheck_local_mcp_claim(&child_claim).unwrap();
    drop((claim, child_claim));
    assert!(
        f.runtime.claims.lock().unwrap()[&root]
            .lease
            .matches_generation(&registered_lease)
    );
    f.assert_no_open(&[&root, &child, &nested], Some(&root))
        .await;
    assert_eq!(registry::read(f.host.config_dir()).unwrap().spaces.len(), 1);
}

#[tokio::test]
async fn ephemeral_native_wait_and_live_retarget_refuse_without_adopting_replacement() {
    let f = Fixture::new();
    let root = f.base.join("project");
    let parked = f.base.join("parked");
    project(&root, Some("child"));
    f.startup().await;
    let target = f.target(&root, None);
    let hold = f.runtime.lifecycle_gate(&root).lock_owned().await;
    let mut request = Box::pin(f.runtime.prepare_local_mcp_claim(&target));
    poll_fn(|cx| {
        assert!(request.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    std::fs::rename(&root, &parked).unwrap();
    project(&root, Some("child"));
    drop(hold);
    assert!(request.await.is_err());
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert!(f.owner.project_owner(&root).unwrap().is_none());
    assert!(f.owner.project_owner(&parked).unwrap().is_none());

    let claim = f
        .runtime
        .prepare_local_mcp_claim(&f.target(&root, Some(&root.join("child"))))
        .await
        .unwrap();
    let original = claim.lease.observe_generation();
    let old_child = f.base.join("old-child");
    std::fs::rename(root.join("child"), &old_child).unwrap();
    std::fs::create_dir(root.join("child")).unwrap();
    assert!(f.runtime.recheck_local_mcp_claim(&claim).is_err());
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&root, None))
            .await
            .is_err()
    );
    assert!(
        f.runtime.claims.lock().unwrap()[&root]
            .lease
            .matches_generation(&original)
    );
    std::fs::rename(&root, f.base.join("second-parked")).unwrap();
    project(&root, None);
    assert!(f.runtime.recheck_local_mcp_claim(&claim).is_err());
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&root, None))
            .await
            .is_err()
    );
    drop(claim);
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert!(
        f.owner
            .project_owner(&f.base.join("second-parked"))
            .unwrap()
            .is_none()
    );
    assert!(f.owner.project_owner(&root).unwrap().is_none());
}

#[tokio::test]
async fn ephemeral_native_foreign_owner_and_changed_complete_registry_are_refused() {
    let f = Fixture::new();
    let root = f.base.join("project");
    project(&root, None);
    f.startup().await;
    let target = f.target(&root, None);
    let foreign_host = RuntimeHost::open(f.host.config_dir()).unwrap();
    let foreign = LocalOwner::embedded(&foreign_host).unwrap();
    let lease = foreign.claim_project(&root).unwrap();
    assert!(
        matches!(f.runtime.prepare_local_mcp_claim(&target).await, Err(ProjectStartupError::Ownership(crate::local::LocalError::ProjectOwned(owner))) if owner == foreign.identity())
    );
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert_eq!(
        f.owner.project_owner(&root).unwrap(),
        Some(foreign.identity())
    );
    drop(lease);

    let hold = f.runtime.lifecycle_gate(&root).lock_owned().await;
    let mut request = Box::pin(f.runtime.prepare_local_mcp_claim(&target));
    poll_fn(|cx| {
        assert!(request.as_mut().poll(cx).is_pending());
        Poll::Ready(())
    })
    .await;
    registry::add(f.host.config_dir(), "now-saved", root.to_str().unwrap()).unwrap();
    drop(hold);
    assert!(request.await.is_err());
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert!(f.owner.project_owner(&root).unwrap().is_none());
    f.assert_no_effects(&[&root]).await;
}

#[tokio::test]
async fn ephemeral_native_unknown_complete_inventory_and_ambiguous_ready_overlap_deny() {
    let f = Fixture::new();
    let root = f.base.join("project");
    project(&root, Some("child"));
    let child = root.join("child");
    project(&child, None);
    // The candidate is a different project that contains a registered
    // root as a ready direct source; no unique owner for both.
    registry::add(f.host.config_dir(), "child", child.to_str().unwrap()).unwrap();
    assert_ne!(f.startup().await.state, StartupRecoveryState::Unknown);

    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&root, None))
            .await
            .is_err()
    );
    assert!(!f.runtime.claims.lock().unwrap().contains_key(&root));
    registry::remove(f.host.config_dir(), "child").unwrap();
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&root, None))
            .await
            .is_err()
    );
    std::fs::remove_file(registry::file(f.host.config_dir())).unwrap();
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&root, None))
            .await
            .is_err()
    );
    assert_eq!(f.startup().await.state, StartupRecoveryState::Unknown);
    assert!(
        f.runtime
            .prepare_local_mcp_claim(&f.target(&root, None))
            .await
            .is_err()
    );
    assert!(!f.runtime.claims.lock().unwrap().contains_key(&root));
}

#[tokio::test]
async fn ephemeral_native_live_ready_source_blocks_later_registered_recovery_claim() {
    let f = Fixture::new();
    let root = f.base.join("project");
    let child = root.join("child");
    project(&root, Some("child"));
    project(&child, None);
    f.startup().await;
    let claim = f
        .runtime
        .prepare_local_mcp_claim(&f.target(&root, Some(&child)))
        .await
        .unwrap();
    let original = claim.lease.observe_generation();
    registry::add(f.host.config_dir(), "child", child.to_str().unwrap()).unwrap();
    let address = f.host.local_project_address("child".into());
    assert!(f.runtime.claim_startup_project(&address).await.is_err());
    assert!(f.runtime.recheck_local_mcp_claim(&claim).is_err());
    assert!(
        f.runtime.claims.lock().unwrap()[&root]
            .lease
            .matches_generation(&original)
    );
    assert!(f.owner.project_owner(&child).unwrap().is_none());
    drop(claim);
    assert!(f.runtime.claims.lock().unwrap().is_empty());
    assert!(f.owner.project_owner(&root).unwrap().is_none());
    // Only after the original prepared hold retires can the existing
    // registered recovery claim path retain the newly registered child.
    f.runtime.claim_startup_project(&address).await.unwrap();
    assert!(f.runtime.claims.lock().unwrap().contains_key(&child));
    f.assert_no_effects(&[&root, &child]).await;
}
