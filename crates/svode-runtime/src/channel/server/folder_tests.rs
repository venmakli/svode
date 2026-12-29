use super::*;
use crate::ChannelCapability;
use crate::lifecycle::*;
use crate::local::LocalOwner;
use crate::project_runtime::ProjectRuntime;
use crate::registry::manual::LOCAL_PROJECT_OPEN;
use std::{fs, path::Path, sync::atomic::AtomicUsize};
use svode_core::{index::IndexKey, project::registry, routines::store_state::RoutineStoreState};
use svode_protocol::routing::names::OPEN_FOLDER_OPERATION;
use tokio::sync::Notify;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Pause {
    BeforeChange,
    Registration,
    Preparation,
    ReplaceSource,
    Stop,
}

#[tokio::test]
async fn registration_orders_new_folder_admission() {
    concurrent_open(Pause::Registration).await;
}

#[tokio::test]
async fn preparation_orders_new_folder_admission() {
    concurrent_open(Pause::Preparation).await;
}

#[tokio::test]
async fn folder_admission_rechecks_source_and_stop() {
    for pause in [Pause::BeforeChange, Pause::ReplaceSource, Pause::Stop] {
        concurrent_open(pause).await;
    }
}

async fn concurrent_open(pause: Pause) {
    tokio::time::timeout(std::time::Duration::from_secs(60), exercise_open(pause))
        .await
        .expect("folder admission did not finish");
}

async fn exercise_open(pause: Pause) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
    let config = base.join("config");
    let root = base.join("project");
    fs::create_dir_all(root.join(".svode")).unwrap();
    fs::write(root.join(".svode/config.json"), r#"{"name":"Test"}"#).unwrap();
    let store = RoutineStoreState::new();
    store
        .get_or_create(&IndexKey::Root(root.clone()), &root)
        .await
        .unwrap();
    store.close_all().await;
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    registry::initialize_new_registry(&config).unwrap();
    let owner = LocalOwner::elect_for_test(&host).unwrap();
    let (projects, lifecycle) = ProjectRuntime::prepared_startup_recovery(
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
    assert_eq!(host.identity().instance_id, owner.identity().instance_id);
    let projects = Arc::new(projects);
    let reached = Arc::new(Notify::new());
    let resume = Arc::new(Notify::new());
    let prepared = Arc::new(Notify::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let capability = ChannelCapability {
        capability: LOCAL_PROJECT_OPEN.capability,
        select: LOCAL_PROJECT_OPEN.membership(),
        authorize_outcome: Box::new(|_| Box::pin(async { Ok(()) })),
        routine_outcome: None,
        dispatch: Box::new({
            let projects = projects.clone();
            let reached = reached.clone();
            let prepared = prepared.clone();
            let resume = resume.clone();
            let config = config.clone();
            let calls = calls.clone();
            let queue = Arc::new(tokio::sync::Mutex::new(()));
            move |_, request| {
                let projects = projects.clone();
                let reached = reached.clone();
                let resume = resume.clone();
                let config = config.clone();
                let calls = calls.clone();
                let queue = queue.clone();
                prepared.notify_one();
                Box::pin(async move {
                    let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
                    let _serial = queue.lock().await;
                    let path = Path::new(request.params["path"].as_str().unwrap())
                        .canonicalize()
                        .unwrap();
                    let barrier = async |at| {
                        if first && pause == at {
                            reached.notify_one();
                            resume.notified().await;
                        }
                    };
                    barrier(Pause::BeforeChange).await;
                    if first {
                        let mut change = projects
                            .begin_protected_topology(&path)
                            .await
                            .unwrap()
                            .unwrap();
                        change.claim_existing_root().unwrap();
                        barrier(Pause::Registration).await;
                        registry::register(&config, &path).unwrap();
                        change.finish().await.unwrap();
                    }
                    let change = projects
                        .begin_protected_topology(&path)
                        .await
                        .unwrap()
                        .unwrap();
                    if first && pause != Pause::Registration && pause != Pause::BeforeChange {
                        barrier(pause).await;
                    }
                    let id = registry::find_by_path(&config, &path).unwrap().id;
                    change.finish().await.unwrap();
                    Ok(ChannelReply {
                        encoded: serde_json::to_string(&id).unwrap(),
                        stop: None,
                    })
                })
            }
        }),
    };
    let registry = ChannelRegistry::new([capability]).with_lifecycle(lifecycle.clone());
    let stream = Arc::new(());
    let caller = Connection::accepted_local_interface(&host, &stream);
    let initial = Server {
        routine_confirmation: false,
        runtime: &host,
        caller: &caller,
        registry: &registry,
        may_serve: &|_, _, _| false,
        interests: None,
        streams: None,
    };
    let key = || OperationKey {
        key: Uuid::new_v4(),
        instance_id: host.identity().instance_id,
    };
    let open = |key, path: &Path| Request::Call {
        address: RequestAddress::Host,
        operation: OPEN_FOLDER_OPERATION.into(),
        params: Parameters::Inline(Map::from_iter([("path".into(), serde_json::json!(path))])),
        key: Some(key),
    };
    let first = key();
    let cancel = AtomicBool::new(true);
    assert!(matches!(
        initial.execute(open(first, &root), &cancel).await,
        Err(RuntimeError::Operation {code, ..}) if code == "project_startup_unverified"
    ));
    assert!(cancel.load(Ordering::Relaxed));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    prepared.notified().await;
    projects.prove_clean_startup().await.unwrap();
    // Disconnect the first requester after acceptance. The owner still holds its Work.
    tokio::select! {
        result = initial.execute(open(first, &root), &cancel) => panic!("early answer: {:?}", result.err()),
        _ = reached.notified() => {}
    }
    assert!(!cancel.load(Ordering::Relaxed));
    prepared.notified().await;
    drop(stream);
    let stream = Arc::new(());
    let caller = Connection::accepted_local_interface(&host, &stream);
    let server = Server {
        caller: &caller,
        ..initial
    };
    let second = key();
    #[cfg(unix)]
    let alias = {
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        alias
    };
    #[cfg(windows)]
    let alias = root.join(".");
    let cancel = AtomicBool::new(true);
    let mut pending = std::pin::pin!(server.execute(open(second, &alias), &cancel));
    // The dispatch closure builds the unpolled handler immediately before admission.
    // Poll this same future through that point, without yielding to another task.
    tokio::select! {
        biased;
        result = &mut pending => panic!("early {pause:?} answer: {:?}, handlers: {}", result.err(), calls.load(Ordering::SeqCst)),
        _ = prepared.notified() => {}
    }
    let accepted = pause == Pause::BeforeChange;
    assert_eq!(lifecycle.status().work.len(), if accepted { 2 } else { 1 });
    let outcome = |key| {
        host.outcomes
            .find(&caller, key, &RequestAddress::Host, OPEN_FOLDER_OPERATION)
    };
    assert_eq!(outcome(second).is_some(), accepted);
    assert_eq!(cancel.load(Ordering::Relaxed), !accepted);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(matches!(
        server.execute(open(first, &config), &cancel).await,
        Err(RuntimeError::OperationKeyMismatch)
    ));
    resume.notify_one();
    let first_result = outcomes::wait(outcome(first).unwrap());
    let id = if pause == Pause::ReplaceSource {
        let id = first_result.await.unwrap();
        fs::rename(&root, base.join("old")).unwrap();
        fs::create_dir(&root).unwrap();
        assert!(
            matches!(pending.await, Err(RuntimeError::Operation {code, ..}) if code == "project_startup_unverified")
        );
        id
    } else if pause == Pause::Stop {
        let id = first_result.await.unwrap();
        assert!(lifecycle.stop_if_idle());
        assert!(matches!(
            pending.await,
            Err(RuntimeError::RuntimeUnavailable)
        ));
        id
    } else {
        // Keep polling both connections. During registration, the second
        // request is first in line for the scan before preparation starts.
        let (id, other) = tokio::join!(first_result, pending);
        let id = id.unwrap();
        let Response::Encoded(other) = other.unwrap() else {
            panic!()
        };
        assert_eq!(id, other);
        let entries = registry::read(&config).unwrap().spaces;
        assert_eq!(entries.len(), 1);
        assert_eq!(id, serde_json::to_string(&entries[0].id).unwrap());
        assert_eq!(Path::new(&entries[0].path).canonicalize().unwrap(), root);
        assert_eq!(owner.project_owner(&alias).unwrap(), Some(owner.identity()));
        assert!(projects.index().project_roots().await.is_empty());
        id
    };
    let Response::Encoded(replay) = server.execute(open(first, &root), &cancel).await.unwrap()
    else {
        panic!()
    };
    assert_eq!(id, replay);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        if matches!(pause, Pause::Stop | Pause::ReplaceSource) {
            1
        } else {
            2
        }
    );
}
