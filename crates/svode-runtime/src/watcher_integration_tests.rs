use serde_json::Value;
use svode_core::git::GitError;
use svode_core::space_config::{self, SpaceConfig, SpaceRef};
use svode_tools::host::ContentRelocation;
use tokio::sync::mpsc::{self, UnboundedReceiver};

use super::*;
use crate::signals::{ProjectSignal, SignalScope};
use crate::subscriptions::{SignalSubscriber, SignalSubscriptions};

#[derive(Clone, Default)]
struct TestHost(Arc<TestPlacement>);

#[derive(Default)]
struct TestPlacement {
    projects: ProjectRuntime,
    nonces: WriteNonceRegistry,
    actors: ActorCatalogState,
    signals: SignalSubscriptions,
    install: Mutex<Option<Box<dyn FnOnce() -> Result<(), AppError> + Send>>>,
}

impl ProjectHost for TestHost {
    async fn repair_project(&self, _project: &Path) {}
    async fn repair_scope(&self, _project: &Path, _dir: &Path) {}
    async fn release_index_keys(&self, _keys: Vec<IndexKey>) {}
    async fn space_unready(&self, _key: IndexKey) {}

    fn publish(&self, signal: ProjectSignal) {
        self.publish_signal(&Signal::Project(signal));
    }

    fn commit_creations(&self, _project: &Path) {}
}

impl WatchHost for TestHost {
    fn project_runtime(&self) -> &ProjectRuntime {
        &self.0.projects
    }

    fn write_nonces(&self) -> &WriteNonceRegistry {
        &self.0.nonces
    }

    fn actor_catalog(&self) -> &ActorCatalogState {
        &self.0.actors
    }

    fn watch_git_cli(&self) -> Result<GitCli, AppError> {
        let install = self.0.install.lock().unwrap().take();
        if let Some(install) = install {
            install()?;
        }
        detected_cli().ok_or_else(|| GitError::GitNotFound.into())
    }

    fn publish_signal(&self, signal: &Signal) {
        self.0.signals.publish(signal);
    }

    fn context_targets(&self, _path: &Path) -> Vec<(String, String)> {
        Vec::new()
    }

    fn has_byte_sources(&self) -> bool {
        false
    }

    fn collect_byte_source_changes(
        &self,
        _observation: ByteSourceObservation<'_>,
        _changes: &mut ByteSourceChanges,
    ) {
    }

    fn publish_byte_source_changes(&self, _changes: ByteSourceChanges) {}
}

impl TestHost {
    fn connect(&self, label: &str) -> (Arc<SignalSubscriber>, UnboundedReceiver<Value>) {
        let (send, receive) = mpsc::unbounded_channel();
        let executor = tokio::runtime::Handle::current();
        let (id, _) = self.0.signals.connect(&executor, label, move |signal| {
            let _ = send.send(serde_json::to_value(signal).unwrap());
        });
        (self.0.signals.subscriber(label, id).unwrap(), receive)
    }

    fn disconnect(&self, label: &str) {
        let executor = tokio::runtime::Handle::current();
        self.0.signals.disconnect(&executor, label);
    }

    async fn watch(
        &self,
        connection: Arc<SignalSubscriber>,
        space: &str,
        active: bool,
    ) -> Result<(), AppError> {
        let host = self.clone();
        let space = space.to_owned();
        let executor = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || connection.watch(host, executor, space, active))
            .await
            .unwrap()
    }

    fn watch_count(&self, space: &str) -> usize {
        self.0
            .projects
            .watchers()
            .handles
            .lock()
            .unwrap()
            .get(space)
            .map_or(0, |watch| watch.ref_count)
    }
}

async fn wait_for(
    receiver: &mut UnboundedReceiver<Value>,
    name: &str,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let mut last_seen = None;
    tokio::time::timeout(Duration::from_secs(12), async {
        loop {
            let signal = receiver.recv().await.expect("signal connection open");
            if signal["name"] == name && predicate(&signal["payload"]) {
                break signal["payload"].clone();
            }
            last_seen = Some(signal);
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no matching {name}; last signal: {last_seen:?}"))
}

async fn wait_for_observer(root: &Path, receiver: &mut UnboundedReceiver<Value>) {
    tokio::time::timeout(Duration::from_secs(10), async {
        for attempt in 1.. {
            let filename = format!("watcher-ready-{attempt}.md");
            std::fs::write(root.join(&filename), "Observer readiness.").unwrap();
            if tokio::time::timeout(Duration::from_millis(600), async {
                while let Some(signal) = receiver.recv().await {
                    if signal["name"] == "file:created" && signal["payload"]["path"] == filename {
                        break;
                    }
                }
            })
            .await
            .is_ok()
            {
                return;
            }
        }
    })
    .await
    .expect("the native watcher delivered a readiness event");
}

async fn wait_for_holds(host: &TestHost, space: &str, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while host.watch_count(space) != count {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("watch leases converge");
}

fn init_project() -> (tempfile::TempDir, PathBuf) {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().canonicalize().unwrap();
    let result = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&root)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    space_config::write(&root, &SpaceConfig::named("Project")).unwrap();
    (temporary, root)
}

#[tokio::test]
async fn two_clients_share_a_watch_and_peek_receives_changes_without_holding_it() {
    let (_temporary, root) = init_project();
    let source = root.join("note.md");
    std::fs::write(&source, "---\ntitle: Note\n---\nBefore\n").unwrap();

    let host = TestHost::default();
    host.0.projects.open_project(&host, &root).await.unwrap();
    let space = user_facing_path(&root);
    let (home, mut home_rx) = host.connect("home");
    home.set_signal_interest(
        SignalScope::Project {
            project: space.clone(),
        },
        true,
    )
    .unwrap();
    let (peek, mut peek_rx) = host.connect("peek");
    host.watch(peek, &space, false).await.unwrap();
    assert_eq!(host.watch_count(&space), 0);

    let (first, mut first_rx) = host.connect("first");
    let (second, mut second_rx) = host.connect("second");
    let (first_start, second_start) = tokio::join!(
        host.watch(first.clone(), &space, true),
        host.watch(second.clone(), &space, true),
    );
    first_start.unwrap();
    second_start.unwrap();
    host.watch(first, &space, true).await.unwrap();
    assert_eq!(host.watch_count(&space), 2);
    wait_for_observer(&root, &mut first_rx).await;

    host.0
        .nonces
        .with_source_publication_async(|| {
            let saved = svode_core::page::store::write_under_name_lock(
                &space,
                "note.md",
                "Saved in Svode\n",
                None,
                None,
                None,
                None,
                None,
                None,
                true,
                None,
                None,
            )?;
            host.0.nonces.register(
                &root,
                "note.md",
                saved.source_version.as_deref().unwrap(),
                "edit-1".into(),
            );
            Ok(())
        })
        .await
        .unwrap();
    for receiver in [&mut first_rx, &mut second_rx, &mut peek_rx] {
        let watched = wait_for(receiver, "file:changed", |signal| {
            signal["path"] == "note.md" && signal["writeNonce"] == "edit-1"
        })
        .await;
        assert_eq!(watched["space"], space);
    }
    assert!(
        !std::iter::from_fn(|| home_rx.try_recv().ok()).any(|signal| {
            signal["name"]
                .as_str()
                .is_some_and(|name| name.starts_with("file:"))
        })
    );

    host.disconnect("first");
    wait_for_holds(&host, &space, 1).await;
    std::fs::write(&source, "Saved by another process").unwrap();
    for receiver in [&mut second_rx, &mut peek_rx] {
        wait_for(receiver, "file:changed", |signal| {
            signal["path"] == "note.md" && signal.get("writeNonce").is_none()
        })
        .await;
    }
    let reopened = std::fs::read_to_string(&source).unwrap();
    assert_eq!(reopened, "Saved by another process");

    // MCP uses the same signal sink as the watcher; passive peek follows the map.
    host.publish_signal(&Signal::relocation(space.clone(), None));
    let map = [ContentRelocation {
        from: "note.md".into(),
        to: "Archive/note.md".into(),
        converted: false,
    }];
    host.publish_signal(&Signal::relocation(space.clone(), Some(&map)));
    for receiver in [&mut second_rx, &mut peek_rx] {
        wait_for(receiver, "content:relocation", |payload| {
            payload["phase"] == "started"
        })
        .await;
        wait_for(receiver, "content:relocation", |payload| {
            payload["phase"] == "finished" && payload["relocations"][0]["to"] == "Archive/note.md"
        })
        .await;
    }

    host.watch(second, &space, false).await.unwrap();
    assert_eq!(host.watch_count(&space), 0);
    host.disconnect("peek");
    host.disconnect("second");
    host.disconnect("home");
    host.0.projects.close_all(&host).await;
}

#[tokio::test]
async fn external_replacement_in_the_autosave_batch_reaches_both_clients() {
    use svode_core::page::dates::SystemGitDateExecutor;
    use svode_core::page::write::{PageRuntime, PageWrite, write};

    let (_temporary, root) = init_project();
    let source = root.join("Note.md");
    std::fs::write(&source, "Original").unwrap();
    let host = TestHost::default();
    host.0.projects.open_project(&host, &root).await.unwrap();
    let space = user_facing_path(&root);
    let (writer, mut writer_rx) = host.connect("writer");
    let (reader, mut reader_rx) = host.connect("reader");
    for client in [writer, reader] {
        host.watch(client, &space, false).await.unwrap();
    }
    let saved = write(
        PageWrite {
            space: &space,
            path: "Note.md",
            content: "Saved",
            title: None,
            icon: None,
            extra: None,
            metadata: None,
            field_batch: None,
            skip_rename: true,
            project: Some(&space),
            source_version: None,
        },
        PageRuntime {
            index: host.0.projects.index(),
            updates: host.0.projects.index_updates(),
            nonces: host.write_nonces(),
            git_dates: None::<&SystemGitDateExecutor>,
        },
        |paths| async { Ok::<_, svode_core::page::PageError>(paths) },
    )
    .await
    .unwrap();

    let replacement = root.join("Note.qa-tmp");
    std::fs::write(&replacement, "External").unwrap();
    std::fs::rename(&replacement, &source).unwrap();
    let rename = |from, to| {
        Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(from)
            .add_path(to)
    };
    let events = [
        rename(
            root.join(".Note.md.0123456789abcdefghijklmnop.tmp"),
            source.clone(),
        ),
        rename(replacement, source.clone()),
    ];
    let observer = host.clone();
    let executor = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        process_events(
            &events,
            &AtomicBool::new(false),
            &space,
            &observer,
            &executor,
            &mut false,
            &mut 0,
        );
    })
    .await
    .unwrap();
    for receiver in [&mut writer_rx, &mut reader_rx] {
        let signal = wait_for(receiver, "file:changed", |signal| {
            signal["path"] == "Note.md"
        })
        .await;
        assert_ne!(
            signal["writeNonce"], saved.result.write_nonce,
            "the writer would discard the external version"
        );
        assert!(signal.get("writeNonce").is_none());
    }
    assert_eq!(std::fs::read_to_string(source).unwrap(), "External");
}

#[tokio::test]
async fn observer_reconciles_schema_and_registered_spaces_in_the_same_owner() {
    let (_temporary, root) = init_project();
    let host = TestHost::default();
    host.0.projects.open_project(&host, &root).await.unwrap();

    let issued = user_facing_path(&root);
    let (connection, mut signals) = host.connect("root");
    connection
        .set_signal_interest(
            SignalScope::Project {
                project: issued.clone(),
            },
            true,
        )
        .unwrap();
    host.watch(connection, &issued, true).await.unwrap();
    wait_for_observer(&root, &mut signals).await;

    std::fs::write(root.join("schema.yaml"), "columns: []").unwrap();
    wait_for(&mut signals, "file:created", |payload| {
        payload["path"] == "schema.yaml" && payload["affectsTree"] == true
    })
    .await;

    let child = root.join("child");
    space_config::write(&child, &SpaceConfig::named("Child")).unwrap();
    let mut config = SpaceConfig::named("Project");
    config.spaces = Some(vec![SpaceRef {
        id: "child".into(),
        path: "child".into(),
        repo: None,
        extensions: Default::default(),
    }]);
    space_config::write(&root, &config).unwrap();
    wait_for(&mut signals, "space:added", |payload| {
        payload["spaceId"] == "child" && payload["status"] == "ready"
    })
    .await;
    assert_eq!(
        host.0.projects.index().key_for_space_dir(&child).await,
        Some(IndexKey::Space {
            project: root,
            space_id: "child".into(),
        }),
    );

    host.disconnect("root");
    wait_for_holds(&host, &issued, 0).await;
    host.0.projects.close_all(&host).await;
}

#[tokio::test]
async fn failed_activation_restores_passive_interest_and_failed_first_watch_leaves_none() {
    let (_temporary, root) = init_project();
    let missing = user_facing_path(&root.join("missing"));
    let host = TestHost::default();
    let (passive, mut passive_rx) = host.connect("passive");
    let (failed, mut failed_rx) = host.connect("failed");
    host.watch(passive.clone(), &missing, false).await.unwrap();
    for client in [passive, failed] {
        assert!(matches!(
            host.watch(client, &missing, true).await,
            Err(AppError::FileNotFound(path)) if path == missing
        ));
    }
    assert_eq!(host.watch_count(&missing), 0);
    host.publish_signal(&Signal::relocation(missing, None));
    assert_eq!(
        passive_rx.try_recv().unwrap()["payload"]["phase"],
        "started"
    );
    assert!(failed_rx.try_recv().is_err());
}

fn fail_observation_runtime() {
    crate::actor_observation::RUNTIME_ERROR.set(Some(std::io::Error::other(
        "injected descriptor exhaustion",
    )));
}

#[tokio::test]
async fn runtime_failure_restores_passive_interest_and_retry_observes_git() {
    let (_first, first) = init_project();
    let (_second, second) = init_project();
    let a = user_facing_path(&first);
    let b = user_facing_path(&second);
    let host = TestHost::default();
    let (client, mut events) = host.connect("client");
    host.watch(client.clone(), &b, true).await.unwrap();
    host.watch(client.clone(), &a, false).await.unwrap();
    *host.0.install.lock().unwrap() = Some(Box::new(|| {
        fail_observation_runtime();
        Ok(())
    }));
    let error = host.watch(client.clone(), &a, true).await.unwrap_err();
    assert!(
        matches!(error, AppError::Watcher(reason) if reason.contains("injected descriptor exhaustion"))
    );
    assert_eq!(host.watch_count(&a), 0);
    host.publish_signal(&Signal::relocation(a.clone(), None));
    assert_eq!(events.try_recv().unwrap()["payload"]["phase"], "started");
    assert_eq!(host.watch_count(&b), 1);
    wait_for_observer(&second, &mut events).await;

    client
        .set_signal_interest(SignalScope::Project { project: a.clone() }, true)
        .unwrap();
    host.watch(client.clone(), &a, true).await.unwrap();
    assert_eq!(host.watch_count(&a), 1);
    // Initial resolution signals readiness after the Git sources are watched.
    let ready = wait_for(&mut events, "actors:invalidated", |signal| {
        signal["repositoryId"].is_string()
    })
    .await;
    let result = std::process::Command::new("git")
        .args(["config", "--local", "user.email", "retry@example.test"])
        .current_dir(&first)
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    wait_for(&mut events, "actors:invalidated", |signal| {
        signal["repositoryId"] == ready["repositoryId"]
    })
    .await;
    client.unwatch(&a);
    assert_eq!(host.watch_count(&a), 0);
    assert_eq!(host.watch_count(&b), 1);
    host.disconnect("client");
    wait_for_holds(&host, &b, 0).await;
}

#[tokio::test]
async fn queued_changes_from_a_closed_project_cannot_reopen_its_stores() {
    let (_first, first) = init_project();
    let (_second, second) = init_project();
    let host = TestHost::default();
    for path in [&first, &second] {
        host.0.projects.open_project(&host, path).await.unwrap();
    }

    let first_space = user_facing_path(&first);
    let second_space = user_facing_path(&second);
    let (connection, mut signals) = host.connect("client");
    host.watch(connection.clone(), &first_space, true)
        .await
        .unwrap();
    host.watch(connection, &second_space, true).await.unwrap();
    wait_for_observer(&second, &mut signals).await;

    let queued = Event::new(EventKind::Create(CreateKind::File)).add_path(first.join("Late.md"));
    let old_watch = host.0.projects.watchers().handles.lock().unwrap()[&first_space]
        .stopped
        .clone();
    host.0.projects.close_project(&host, &first, false).await;
    assert!(old_watch.load(Ordering::Acquire));
    assert_eq!(host.watch_count(&first_space), 0);
    assert_eq!(host.watch_count(&second_space), 1);

    let executor = tokio::runtime::Handle::current();
    let observer = host.clone();
    let retired_space = first_space.clone();
    tokio::task::spawn_blocking(move || {
        process_events(
            &[queued],
            &old_watch,
            &retired_space,
            &observer,
            &executor,
            &mut false,
            &mut 0,
        )
    })
    .await
    .unwrap();
    assert!(
        host.0
            .projects
            .index()
            .existing_pool(&IndexKey::Root(first))
            .await
            .is_none()
    );
    assert!(
        !std::iter::from_fn(|| signals.try_recv().ok())
            .any(|signal| { signal["payload"]["space"] == first_space })
    );

    std::fs::write(second.join("Still.md"), "The other service is open.").unwrap();
    wait_for(&mut signals, "file:created", |payload| {
        payload["path"] == "Still.md"
    })
    .await;
    host.disconnect("client");
    host.0.projects.close_all(&host).await;
}

#[tokio::test]
async fn a_removed_child_keeps_its_watch_while_another_project_serves_it() {
    let (_temporary, parent) = init_project();
    let child = parent.join("child");
    space_config::write(&child, &SpaceConfig::named("Child")).unwrap();
    let mut config = SpaceConfig::named("Project");
    config.spaces = Some(vec![SpaceRef {
        id: "child".into(),
        path: "child".into(),
        repo: None,
        extensions: Default::default(),
    }]);
    space_config::write(&parent, &config).unwrap();

    let host = TestHost::default();
    for root in [&parent, &child] {
        host.0.projects.open_project(&host, root).await.unwrap();
    }
    let parent_space = user_facing_path(&parent);
    let child_space = user_facing_path(&child);
    let (connection, _) = host.connect("both");
    host.watch(connection.clone(), &parent_space, true)
        .await
        .unwrap();
    host.watch(connection, &child_space, true).await.unwrap();

    space_config::write(&parent, &SpaceConfig::named("Project")).unwrap();
    host.0
        .projects
        .reconcile_spaces(&host, &parent, true)
        .await
        .unwrap();
    assert_eq!(host.watch_count(&child_space), 1);

    host.0.projects.close_project(&host, &child, false).await;
    assert_eq!(host.watch_count(&child_space), 0);
    assert_eq!(host.watch_count(&parent_space), 1);
    host.disconnect("both");
    host.0.projects.close_all(&host).await;
}

#[tokio::test]
async fn blocked_project_does_not_hold_other_watches_or_survive_cancellation() {
    let (_first, first) = init_project();
    let (_second, second) = init_project();
    let host = TestHost::default();
    let a = user_facing_path(&first);
    let b = user_facing_path(&second);
    let _held = host.0.projects.observation_gate(&first).await;
    for action in ["unwatch", "passive", "replace", "disconnect"] {
        let (client, mut rx) = host.connect("client");
        host.watch(client.clone(), &b, true).await.unwrap();
        let pending = {
            let (host, client, a) = (host.clone(), client.clone(), a.clone());
            tokio::spawn(async move { host.watch(client, &a, true).await })
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                host.publish_signal(&Signal::relocation(a.clone(), None));
                if rx.try_recv().is_ok() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("pending interest receives events");
        tokio::time::timeout(Duration::from_secs(5), async {
            let (owner, other) = (client.clone(), b.clone());
            tokio::task::spawn_blocking(move || owner.unwatch(&other))
                .await
                .unwrap();
            assert_eq!(host.watch_count(&b), 0);
            host.watch(client.clone(), &b, true).await.unwrap();
            assert_eq!(host.watch_count(&b), 1);
            match action {
                "unwatch" => client.unwatch(&a),
                "passive" => host.watch(client.clone(), &a, false).await.unwrap(),
                "replace" => {
                    let (new, mut events) = host.connect("client");
                    host.watch(new, &b, true).await.unwrap();
                    host.publish_signal(&Signal::relocation(b.clone(), None));
                    events.try_recv().unwrap();
                }
                _ => host.disconnect("client"),
            }
            pending.await.unwrap().unwrap();
            assert_eq!(host.watch_count(&a), 0);
            assert_eq!(host.watch_count(&b), usize::from(action != "disconnect"));
            host.publish_signal(&Signal::relocation(a.clone(), None));
            assert_eq!(rx.try_recv().is_ok(), action == "passive");
            host.disconnect("client");
            wait_for_holds(&host, &b, 0).await;
        })
        .await
        .expect("cleanup before project unlock");
    }
}

#[tokio::test]
async fn superseded_install_cannot_overwrite_a_passive_interest() {
    let (_temporary, root) = init_project();
    let space = user_facing_path(&root);
    for (fail, replace) in [(false, false), (true, false), (false, true), (true, true)] {
        let host = TestHost::default();
        let (client, events) = host.connect("client");
        let (arrived, started) = tokio::sync::oneshot::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        *host.0.install.lock().unwrap() = Some(Box::new(move || {
            arrived.send(()).unwrap();
            paused.recv_timeout(Duration::from_secs(10)).unwrap();
            if fail {
                fail_observation_runtime();
            }
            Ok(())
        }));
        let install = {
            let (host, client, space) = (host.clone(), client.clone(), space.clone());
            tokio::spawn(async move { host.watch(client, &space, true).await })
        };
        tokio::time::timeout(Duration::from_secs(5), started)
            .await
            .unwrap()
            .unwrap();
        let (client, mut events) = if replace {
            let replacement = host.connect("client");
            assert!(!client.is_connected());
            replacement
        } else {
            (client, events)
        };
        client.set_passive_file_interest(&space, true);
        resume.send(()).unwrap();
        install.await.unwrap().unwrap();
        assert_eq!(host.watch_count(&space), 0);
        host.publish_signal(&Signal::relocation(space.clone(), None));
        events.try_recv().unwrap();
        client.set_passive_file_interest(&space, false);
        host.publish_signal(&Signal::relocation(space.clone(), None));
        assert!(events.try_recv().is_err());
    }
}
