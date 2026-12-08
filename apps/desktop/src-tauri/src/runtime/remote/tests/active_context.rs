//! Actual local Desktop Home publication against the native accepting
//! runtime's internal candidate. Project setup and native transport are
//! real; only unrelated host notifications are no-ops.

use super::*;
use crate::mcp::active::ActiveProjectState;
use std::future::{Future, poll_fn};
use std::os::unix::fs::PermissionsExt;
use std::task::Poll;
use svode_core::git::access::RepositoryAccessState;
use svode_core::index::IndexKey;
use svode_core::routines::store_state::RoutineStoreState;
use svode_core::runtime::device::create_config_dir;
use svode_runtime::ChannelRegistry;
use svode_runtime::channel::{ChannelResources, serve_channel_with_registry};
use svode_runtime::lifecycle::{
    BootStart, Guarantees, HostCondition, LoginSurvival, OwnerAction, RuntimeMode, Supervisor,
};
use svode_runtime::local::{LocalStart, start_or_connect};
use svode_runtime::mcp::context::ActiveProjectContext;
use svode_runtime::project_runtime::{ProjectHost, ProjectRuntime, StartupRecoveryState};
use svode_runtime::signals::ProjectSignal;
use svode_runtime::subscriptions::SignalSubscriptions;

struct NoEffects;

impl ProjectHost for NoEffects {
    async fn repair_project(&self, _: &Path) {}
    async fn repair_scope(&self, _: &Path, _: &Path) {}
    async fn release_index_keys(&self, _: Vec<IndexKey>) {}
    async fn space_unready(&self, _: IndexKey) {}
    fn publish(&self, _: ProjectSignal) {}
    fn commit_creations(&self, _: &Path) {}
}

async fn assert_active(projects: &ProjectRuntime, root: &Path, space: Option<&str>) {
    let context = projects
        .current_local_mcp_active_context()
        .await
        .expect("published actual local selection");
    let path = |path: &Path| svode_core::system_path::user_facing_path(path);
    assert_eq!(context.project_path, path(root));
    assert_eq!(context.active_space_id.as_deref(), space);
    assert_eq!(
        context.active_space_path,
        path(&space.map_or_else(|| root.to_path_buf(), |id| root.join(id)))
    );
}

async fn assert_clear(projects: &ProjectRuntime) {
    assert!(projects.current_local_mcp_active_context().await.is_none());
}

/// Isolate the already-admitted project-window boundary: the existing
/// production route stores this native channel and its issued Space paths
/// after hydration. The real elected runtime has already opened the source;
/// we use a native JoinOnly channel rather than another product opening.
async fn admitted_window(
    routes: &RemoteRoutes,
    host: &RuntimeHost,
    label: &str,
    id: &str,
    root: &Path,
) -> Arc<RemoteProject> {
    let route = Arc::new(RemoteProject::local(
        root.to_owned(),
        root.canonicalize().unwrap(),
        host.local_project_address(id.to_owned()),
        routes.local_control.as_ref().unwrap().clone(),
        None,
    ));
    route.state.lock().await.client = Some(Arc::new(
        routes.join_local_channel().await.unwrap().unwrap(),
    ));
    let rows = svode_runtime::project_details::list_spaces(root).unwrap();
    route
        .install_spaces(&mut serde_json::to_value(rows).unwrap())
        .unwrap();
    routes.bind(label, route.clone());
    route
}

#[tokio::test]
async fn native_desktop_active_context_follows_retained_home_and_exact_window_lifetime() {
    tokio::time::timeout(Duration::from_secs(60), async {
        let fixture = tempfile::Builder::new()
            .prefix("sv-active-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = fixture.path().canonicalize().unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        let config = base.join("config");
        create_config_dir(&config).unwrap();
        let first_root = base.join("first");
        let second_root = base.join("second");
        let unselected = base.join("unselected");
        for root in [&first_root, &second_root, &unselected] {
            scaffold::scaffold(root, "Fixture", "", "", scaffold::Storage::Own).unwrap();
            fs::set_permissions(root.join(".svode"), fs::Permissions::from_mode(0o700)).unwrap();
        }
        let child = first_root.join("child");
        scaffold::scaffold(&child, "Child", "", "", scaffold::Storage::Own).unwrap();
        let path = |p: &Path| svode_core::system_path::user_facing_path(p);
        let first_config_path = first_root.join(".svode/config.json");
        let mut config_value: Value =
            serde_json::from_slice(&fs::read(&first_config_path).unwrap()).unwrap();
        config_value["spaces"] = json!([{"id":"child","path":"child"}]);
        fs::write(
            first_config_path,
            serde_json::to_vec(&config_value).unwrap(),
        )
        .unwrap();
        for (id, root) in [("first", &first_root), ("second", &second_root)] {
            registry::add(&config, id, root.to_str().unwrap()).unwrap();
        }
        // The isolated startup owner has a real prior continuity anchor.
        let previous = Arc::new(RuntimeHost::open(&config).unwrap());
        let LocalStart::Serve(listener) = start_or_connect(previous.clone()).await.unwrap() else {
            panic!("native fixture election")
        };
        let owner = listener.owner().clone();
        drop(listener);
        owner
            .initialize_fresh_routine_discovery_for_test(&previous)
            .unwrap();
        drop((owner, previous));
        let previous = RoutineStoreState::new();
        for root in [&first_root, &second_root] {
            previous
                .get_or_create(&IndexKey::Root(root.clone()), root)
                .await
                .unwrap();
        }
        previous
            .get_or_create(
                &IndexKey::Space {
                    project: first_root.clone(),
                    space_id: "child".into(),
                },
                &child,
            )
            .await
            .unwrap();
        previous.close_all().await;
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
            panic!("native fixture election")
        };
        let (projects, lifecycle) = ProjectRuntime::prepared_startup_recovery(
            host.clone(),
            listener.owner().clone(),
            Guarantees {
                mode: RuntimeMode::OnDemand,
                supervisor: Supervisor::Foreground,
                last_logout: LoginSurvival::Unknown,
                boot_start: BootStart::NotStarted,
                condition: HostCondition::ForegroundProcess,
                action: OwnerAction::ConnectExplicitly,
            },
        )
        .unwrap();
        let report = projects
            .recover_complete_startup(&RepositoryAccessState::default(), None)
            .await
            .unwrap();
        assert_eq!(report.state, StartupRecoveryState::Clean, "{report:?}");
        for root in [&first_root, &second_root] {
            let claim = listener.owner().claim_project(root).unwrap();
            projects
                .open_claimed_project(&NoEffects, root, claim)
                .await
                .unwrap();
        }
        assert!(
            projects
                .index()
                .key_for_project_space_id(&first_root, Some("child"))
                .await
                .is_ok()
        );
        let projects = Arc::new(projects);
        let accept_count = Arc::new(AtomicU64::new(0));
        let server = tokio::spawn({
            let projects = projects.clone();
            let host = host.clone();
            let lifecycle = lifecycle.clone();
            let count = accept_count.clone();
            let signals = Arc::new(SignalSubscriptions::default());
            async move {
                loop {
                    let (stream, caller) = listener.accept().await.unwrap();
                    count.fetch_add(1, Ordering::SeqCst);
                    let projects = projects.clone();
                    let host = host.clone();
                    let signals = signals.clone();
                    let lifecycle = lifecycle.clone();
                    tokio::spawn(async move {
                        serve_channel_with_registry(
                            stream,
                            &host,
                            &caller,
                            |_, owner| {
                                assert!(owner.is_none());
                                ChannelRegistry::new([])
                                    .with_lifecycle(lifecycle)
                                    .with_project_catalogue(host.clone())
                                    .with_local_automation(host.clone())
                                    .with_local_mcp_active_context(
                                        host.clone(),
                                        projects.clone(),
                                        &caller,
                                    )
                            },
                            "native-desktop-active-fixture",
                            |_, _, _| true,
                            ChannelResources {
                                signals: Some(&signals),
                                streams: None,
                                allow_owner_devices: false,
                            },
                        )
                        .await
                        .unwrap();
                    });
                }
            }
        });

        let routes = RemoteRoutes::client_only(config.clone());
        let active = ActiveProjectState::new();
        let first = admitted_window(&routes, &host, "left", "first", &first_root).await;
        let second = admitted_window(&routes, &host, "right", "second", &second_root).await;
        let initial_count = accept_count.load(Ordering::SeqCst);
        let registry_before = fs::read(registry::file(&config)).unwrap();
        let first_config = fs::read(first_root.join(".svode/config.json")).unwrap();
        let before_roots = projects.index().project_roots().await;
        let before_stores = projects.routines().open_keys_for_project(&first_root).await;

        routes
            .set_prepared_mcp_context(
                &active,
                "left",
                false,
                &path(&first_root),
                Some("child".into()),
                None,
            )
            .unwrap();
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        // A window set does not start, join or publish via its own channel.
        assert_clear(&projects).await;
        assert_eq!(accept_count.load(Ordering::SeqCst), initial_count);
        routes
            .retain_local_home(local::LocalHostIntent::JoinOnly, &active, |_| {})
            .await
            .unwrap();
        assert_active(&projects, &first_root, Some("child")).await;
        let initial_home = routes.retained_local_home().await.unwrap();
        let count = accept_count.load(Ordering::SeqCst);
        assert_eq!(count, initial_count + 1);

        routes
            .set_prepared_mcp_context(&active, "right", false, &path(&second_root), None, None)
            .unwrap();
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_active(&projects, &second_root, None).await;
        active.focus_window("left");
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_active(&projects, &first_root, Some("child")).await;
        // Clear a normal local window: the established fallback is right.
        routes.clear_prepared_mcp_context(&active, "left", false);
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_active(&projects, &second_root, None).await;

        // No prepared source from a remote route even on the same machine.
        let copy = routes.prepare_copy(
            second.address.clone(),
            Arc::new(|| panic!("active projection must not connect a saved copy")),
        );
        let remote = routes.project_copy(&copy).unwrap();
        // The local clear above reset the aggregate to ordinary fallback.
        // Native focus on this same just-retargeted window is still known.
        active.invalidate_window("left", true);
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_clear(&projects).await;
        routes.bind("foreign", remote.clone());
        active.focus_window("foreign");
        assert!(
            routes
                .set_prepared_mcp_context(&active, "foreign", false, &remote.root_key(), None, None)
                .is_err()
        );
        routes.clear_prepared_mcp_context(&active, "foreign", false);
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert!(active.get().is_none());
        assert_clear(&projects).await;
        active.focus_window("right");
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_active(&projects, &second_root, None).await;

        // Closed/replaced Home clears the exact accepted stream; setting
        // while detached stays local, and actual retain republishes latest.
        routes.detach_local_home().await;
        tokio::time::timeout(Duration::from_secs(5), async {
            while projects.current_local_mcp_active_context().await.is_some() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(routes.retained_local_home().await.is_none());
        routes
            .set_prepared_mcp_context(
                &active,
                "left",
                false,
                &path(&first_root),
                Some("child".into()),
                None,
            )
            .unwrap();
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_eq!(accept_count.load(Ordering::SeqCst), count);
        routes
            .retain_local_home(local::LocalHostIntent::JoinOnly, &active, |_| {})
            .await
            .unwrap();
        assert_active(&projects, &first_root, Some("child")).await;
        let new_home = routes.retained_local_home().await.unwrap();
        assert!(!Arc::ptr_eq(&initial_home, &new_home));
        assert_eq!(accept_count.load(Ordering::SeqCst), count + 1);

        // Disconnect the still-bound selected route while Home stays live.
        // The actual connection-state consumer advances this same selection's
        // revision, so the projection can no longer retain stale authority.
        first
            .state
            .lock()
            .await
            .client
            .as_ref()
            .unwrap()
            .disconnect();
        assert!(active.refresh_prepared_route("left", &first));
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_clear(&projects).await;
        assert!(active.refresh_prepared_route("left", &first));
        first.state.lock().await.client = Some(Arc::new(
            routes.join_local_channel().await.unwrap().unwrap(),
        ));
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_active(&projects, &first_root, Some("child")).await;

        // Compete focus/removal with a publisher already awaiting this
        // route's native state lock. No queued task may restore the old one.
        {
            let route_lock = first.state.lock().await;
            active.focus_window("left");
            let publish = routes.publish_prepared_mcp_context(&active);
            tokio::pin!(publish);
            poll_fn(|cx| {
                assert!(publish.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
            routes.detach_window("left");
            active.remove_window("left");
            drop(route_lock);
            publish.await.unwrap();
        }
        assert_active(&projects, &second_root, None).await;
        assert!(!active.refresh_prepared_route("left", &first));
        assert!(
            routes
                .set_prepared_mcp_context(&active, "left", false, &path(&first_root), None, None)
                .is_err()
        );
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_active(&projects, &second_root, None).await;

        // Retarget a current local label without the normal renderer clear:
        // the weak/current route fence prevents reusing its old typed entry.
        routes.bind("right", remote.clone());
        active.focus_window("right");
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_clear(&projects).await;
        assert!(
            routes
                .set_prepared_mcp_context(&active, "right", false, &path(&second_root), None, None)
                .is_err()
        );
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_clear(&projects).await;
        assert_eq!(fs::read(registry::file(&config)).unwrap(), registry_before);
        assert_eq!(
            fs::read(first_root.join(".svode/config.json")).unwrap(),
            first_config
        );
        assert_eq!(projects.index().project_roots().await, before_roots);
        let current_stores = projects.routines().open_keys_for_project(&first_root).await;
        assert_eq!(
            current_stores
                .into_iter()
                .collect::<std::collections::HashSet<_>>(),
            before_stores.into_iter().collect()
        );
        assert!(
            routes
                .set_prepared_mcp_context(&active, "right", false, &path(&unselected), None, None)
                .is_err()
        );
        routes.publish_prepared_mcp_context(&active).await.unwrap();
        assert_clear(&projects).await;
        assert!(!projects.owns_project(&unselected));
        assert!(!unselected.join(".svode/index.db").exists());
        assert!(!unselected.join(".svode/routines.db").exists());
        assert!(lifecycle.status().work.is_empty());
        routes.detach_local_home().await;
        drop(routes);
        projects.close_all(&NoEffects).await;
        server.abort();
    })
    .await
    .expect("native active context scenario");
}

#[test]
fn existing_active_window_focus_and_fallback_remain_unchanged() {
    let active = ActiveProjectState::new();
    let context = |project: &str| ActiveProjectContext {
        project_path: project.into(),
        active_space_id: None,
        active_space_path: project.into(),
    };
    active.set(context("fallback"));
    assert_eq!(active.get().unwrap().project_path, "fallback");
    active.set_for_window("left", context("first"));
    active.set_for_window("right", context("second"));
    assert_eq!(active.get().unwrap().project_path, "second");
    active.focus_window("left");
    assert_eq!(active.get().unwrap().project_path, "first");
    active.focus_window("unbound");
    assert!(active.get().is_none());
    active.focus_window("left");
    active.clear_window("left");
    assert_eq!(active.get().unwrap().project_path, "second");
    active.remove_window("right");
    assert!(active.get().is_none());
    assert!(
        active.prepared_selection().1.is_none(),
        "embedded paths cannot publish"
    );
}
