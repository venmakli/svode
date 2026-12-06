#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;

    use tempfile::TempDir;

    use crate::actor_observation::ActorObservation;
    use svode_core::actors::resolver::ActorCatalogState;
    use svode_core::git::actor_sources::ActorSources;
    use svode_core::git::cli::GitCli;

    // Independent native watcher fixtures should not contend for their
    // initial subscriptions and Git source resolution. Each test still
    // exercises its own real concurrent observers/processes. In the full
    // suite readiness can also wait for the common Git process semaphore;
    // the initial handshake is not a user-facing latency assertion.
    static OBSERVATION_FIXTURES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    const OBSERVER_READY: std::time::Duration = std::time::Duration::from_secs(20);

    fn git(path: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(args)
            .current_dir(path)
            .env("LC_ALL", "C")
            .output()
            .expect("run git");
        assert!(
            output.status.success(),
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn init_repo(name: &str, email: &str) -> TempDir {
        let temp = tempfile::tempdir().expect("temp repository");
        git(temp.path(), &["init", "--quiet"]);
        git(temp.path(), &["config", "user.name", name]);
        git(temp.path(), &["config", "user.email", email]);
        temp
    }

    fn commit(path: &Path, file: &str, contents: &str, message: &str) {
        fs::write(path.join(file), contents).expect("write commit file");
        git(path, &["add", file]);
        git(path, &["commit", "--quiet", "-m", message]);
    }

    #[tokio::test]
    async fn overlapping_observations_recover_and_release_without_duplicate_generation() {
        let _fixture = OBSERVATION_FIXTURES.lock().await;
        use std::sync::mpsc;
        use std::time::Duration;
        let repo = init_repo("Root", "root@example.test");
        commit(repo.path(), "one.txt", "one", "one");
        let inline = repo.path().join("inline");
        fs::create_dir(&inline).unwrap();
        let independent = init_repo("Other", "other@example.test");
        let cli = GitCli::detect().unwrap();
        let state = Arc::new(ActorCatalogState::new());
        let initial = state.snapshot(&cli, repo.path()).await.unwrap();
        let other = state.snapshot(&cli, independent.path()).await.unwrap();
        let (tx, rx) = mpsc::channel();
        let start = |path: PathBuf| {
            let state = state.clone();
            let tx = tx.clone();
            ActorObservation::start(
                cli.clone(),
                path,
                move |repository| {
                    let _ = state.mark_repository_dirty(repository);
                    let _ = tx.send(());
                },
                |_| {},
            )
            .unwrap()
        };
        let first = start(repo.path().to_path_buf());
        let second = start(inline.clone());
        rx.recv_timeout(OBSERVER_READY).unwrap();
        rx.recv_timeout(OBSERVER_READY).unwrap();
        git(
            repo.path(),
            &["config", "user.email", "overlap@example.test"],
        );
        // Managed invalidation plus two observer echoes still produces one publication.
        state.mark_repository_dirty(repo.path()).unwrap();
        let managed = state.snapshot(&cli, repo.path()).await.unwrap();
        assert_eq!(managed.generation(), initial.generation() + 1);
        rx.recv_timeout(Duration::from_secs(8)).unwrap();
        while rx.recv_timeout(Duration::from_millis(500)).is_ok() {}
        assert!(Arc::ptr_eq(
            &managed,
            &state.snapshot(&cli, &inline).await.unwrap()
        ));
        assert!(Arc::ptr_eq(
            &other,
            &state.snapshot(&cli, independent.path()).await.unwrap()
        ));
        drop(first);
        drop(second);
        while rx.try_recv().is_ok() {}
        git(repo.path(), &["config", "user.email", "gap@example.test"]);
        assert!(rx.recv_timeout(Duration::from_millis(500)).is_err());
        let restored = start(repo.path().to_path_buf());
        rx.recv_timeout(OBSERVER_READY).unwrap();
        assert_eq!(
            state.snapshot(&cli, &inline).await.unwrap().current_email(),
            Some("gap@example.test")
        );
        // Invalid gitfile/metadata resolution retains the cache and recovers under the same owner.
        let gitdir = repo.path().join(".git");
        let saved = repo.path().join("saved-git");
        fs::rename(&gitdir, &saved).unwrap();
        rx.recv_timeout(Duration::from_secs(8)).unwrap();
        assert!(state.snapshot(&cli, repo.path()).await.is_err());
        fs::rename(&saved, &gitdir).unwrap();
        git(
            repo.path(),
            &["config", "user.email", "recovered@example.test"],
        );
        rx.recv_timeout(Duration::from_secs(8)).unwrap();
        assert_eq!(
            state
                .snapshot(&cli, repo.path())
                .await
                .unwrap()
                .current_email(),
            Some("recovered@example.test")
        );
        drop(restored);
    }

    #[tokio::test]
    async fn observed_submodule_sources_refresh_catalog_and_activity() {
        let _fixture = OBSERVATION_FIXTURES.lock().await;
        use std::sync::mpsc;
        use std::time::Duration;

        let parent = init_repo("Parent", "parent@example.test");
        commit(parent.path(), "root.txt", "root", "root");
        let remote = init_repo("Child", "child@example.test");
        commit(remote.path(), "child.txt", "child", "child");
        git(
            parent.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                remote.path().to_str().unwrap(),
                "child",
            ],
        );
        let child = fs::canonicalize(parent.path().join("child")).unwrap();
        git(&child, &["config", "user.name", "Child"]);
        git(&child, &["config", "user.email", "child@example.test"]);
        git(
            parent.path(),
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                remote.path().to_str().unwrap(),
                "sibling",
            ],
        );
        let sibling = parent.path().join("sibling");
        let cli = GitCli::detect().unwrap();
        let state = Arc::new(ActorCatalogState::new());
        let parent_snapshot = state.snapshot(&cli, parent.path()).await.unwrap();
        let initial = state.snapshot(&cli, &child).await.unwrap();
        let sibling_snapshot = state.snapshot(&cli, &sibling).await.unwrap();
        let sibling_sources = ActorSources::resolve(&cli, &sibling).await.unwrap();
        let (tx, rx) = mpsc::channel();
        let observed_state = state.clone();
        let observation = ActorObservation::start(
            cli.clone(),
            child.clone(),
            move |repository| {
                observed_state.mark_repository_dirty(repository).unwrap();
                tx.send(repository.to_path_buf()).unwrap();
            },
            |_| {},
        )
        .unwrap();
        assert_eq!(rx.recv_timeout(OBSERVER_READY).unwrap(), child);
        let sources = ActorSources::resolve(&cli, &child).await.unwrap();
        let parent_sources = ActorSources::resolve(&cli, parent.path()).await.unwrap();
        let child_config = sources
            .watch_paths()
            .into_iter()
            .map(|(path, _)| path.join("config"))
            .find(|path| path.is_file() && sources.contains(path) && !parent_sources.contains(path))
            .unwrap();
        assert!(!parent_sources.contains(&child_config));
        assert!(!sibling_sources.contains(&child_config));

        // Every mutation must produce an actual OS observation before the cache is read.
        let wait = || {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(8))
                    .expect("source event"),
                child
            );
            while rx.recv_timeout(Duration::from_millis(500)).is_ok() {}
        };
        git(&child, &["config", "user.email", "external@example.test"]);
        git(
            &child,
            &["commit", "--allow-empty", "-m", "attached external"],
        );
        wait();
        let attached = state.snapshot(&cli, &child).await.unwrap();
        assert_eq!(attached.current_email(), Some("external@example.test"));
        assert_eq!(attached.generation(), initial.generation() + 1);
        assert_eq!(
            state
                .activity(&cli, &child, "external@example.test", None, None, None)
                .await
                .unwrap()
                .commit_count,
            1
        );
        git(&child, &["checkout", "--detach", "--quiet"]);
        git(
            &child,
            &["commit", "--allow-empty", "-m", "detached external"],
        );
        wait();
        let detached = state.snapshot(&cli, &child).await.unwrap();
        assert!(detached.generation() > attached.generation());

        git(
            remote.path(),
            &["config", "user.email", "fetched@example.test"],
        );
        git(
            remote.path(),
            &["commit", "--allow-empty", "-m", "remote author"],
        );
        git(&child, &["fetch", "origin"]);
        wait();
        let fetched = state.snapshot(&cli, &child).await.unwrap();
        assert!(
            fetched
                .candidates()
                .iter()
                .any(|item| item.email == "fetched@example.test")
        );
        git(&child, &["pack-refs", "--all", "--prune"]);
        wait();
        let packed = state.snapshot(&cli, &child).await.unwrap();
        assert_eq!(packed.generation(), fetched.generation());
        let replacement = child_config.with_extension("replacement");
        fs::write(&replacement, fs::read(&child_config).unwrap()).unwrap();
        fs::rename(replacement, &child_config).unwrap();
        wait();
        assert_eq!(
            state.snapshot(&cli, &child).await.unwrap().generation(),
            packed.generation()
        );

        let head = cli
            .exec(&child, &["rev-parse", "HEAD"])
            .await
            .unwrap()
            .stdout;
        let shallow = child_config.with_file_name("shallow");
        fs::write(&shallow, head).unwrap();
        wait();
        assert!(
            state
                .snapshot(&cli, &child)
                .await
                .unwrap()
                .catalog()
                .shallow
        );
        fs::remove_file(shallow).unwrap();
        wait();
        assert!(
            !state
                .snapshot(&cli, &child)
                .await
                .unwrap()
                .catalog()
                .shallow
        );
        assert!(Arc::ptr_eq(
            &parent_snapshot,
            &state.snapshot(&cli, parent.path()).await.unwrap()
        ));
        assert!(Arc::ptr_eq(
            &sibling_snapshot,
            &state.snapshot(&cli, &sibling).await.unwrap()
        ));
        drop(observation);
        git(&child, &["config", "user.email", "gap@example.test"]);
        assert_eq!(
            state.snapshot(&cli, &child).await.unwrap().current_email(),
            Some("gap@example.test")
        );
    }

    #[tokio::test]
    async fn git_operations_outside_svode_signal_a_state_change() {
        let _fixture = OBSERVATION_FIXTURES.lock().await;
        use std::sync::mpsc;
        use std::time::Duration;

        let repo = init_repo("Root", "root@example.test");
        commit(repo.path(), "one.txt", "one", "one");
        let expected = fs::canonicalize(repo.path()).unwrap();
        let cli = GitCli::detect().unwrap();
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let observation = ActorObservation::start(
            cli,
            repo.path().to_path_buf(),
            move |_| {
                let _ = ready_tx.send(());
            },
            move |repository| {
                let _ = tx.send(repository.to_path_buf());
            },
        )
        .unwrap();
        // The first resolution of the sources: the observation is ready.
        ready.recv_timeout(OBSERVER_READY).unwrap();
        let drain = || while rx.recv_timeout(Duration::from_millis(500)).is_ok() {};
        let wait = |operation: &str| {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(8))
                    .unwrap_or_else(|_| panic!("no state change after {operation}")),
                expected
            );
            drain();
        };
        drain();

        // A terminal commit, reset and checkout, and an index change alone.
        commit(repo.path(), "two.txt", "two", "two");
        wait("commit");
        git(repo.path(), &["reset", "--soft", "HEAD~1"]);
        wait("reset");
        git(repo.path(), &["reset", "--quiet"]);
        wait("unstaging");
        git(repo.path(), &["checkout", "--quiet", "-b", "other"]);
        wait("checkout");
        drop(observation);
    }

    /// DF-289 R1: an event of the Git directory itself, a lock file Git never
    /// renamed into place and a watcher error make the observation compare
    /// the state, which did not change, so no state change is signalled.
    #[tokio::test]
    async fn events_without_a_state_change_signal_nothing() {
        let _fixture = OBSERVATION_FIXTURES.lock().await;
        use std::sync::mpsc;
        use std::time::Duration;

        let repo = init_repo("Root", "root@example.test");
        commit(repo.path(), "one.txt", "one", "one");
        let cli = GitCli::detect().unwrap();
        let (seen_tx, seen) = mpsc::channel();
        let (changed_tx, changed) = mpsc::channel();
        let observation = ActorObservation::start(
            cli,
            repo.path().to_path_buf(),
            move |_| {
                let _ = seen_tx.send(());
            },
            move |_| {
                let _ = changed_tx.send(());
            },
        )
        .unwrap();
        let drain =
            |rx: &mpsc::Receiver<_>| while rx.recv_timeout(Duration::from_millis(500)).is_ok() {};
        // The first resolution of the sources: the observation is ready.
        seen.recv_timeout(OBSERVER_READY).unwrap();
        drain(&seen);
        drain(&changed);
        // The observation hears each event (it reaches the Human Actors
        // inputs) and signals no state change for it.
        let quiet = |event: &str| {
            seen.recv_timeout(Duration::from_secs(8))
                .unwrap_or_else(|_| panic!("the observation did not hear {event}"));
            drain(&seen);
            assert!(
                changed.recv_timeout(Duration::from_secs(1)).is_err(),
                "{event} signalled a state change"
            );
        };

        let git_dir = repo.path().join(".git");
        // The same permissions again: an attribute event of the directory.
        let permissions = fs::metadata(&git_dir).unwrap().permissions();
        fs::set_permissions(&git_dir, permissions).unwrap();
        quiet("an event of the Git directory");

        let lock = git_dir.join("refs/heads/lock-probe.lock");
        fs::write(&lock, "pending").unwrap();
        fs::write(git_dir.join("index.lock"), "pending").unwrap();
        fs::remove_file(git_dir.join("index.lock")).unwrap();
        fs::remove_file(&lock).unwrap();
        quiet("a lock file without its target replaced");

        observation.inject_watcher_error();
        quiet("a watcher error");

        // A real change still signals.
        commit(repo.path(), "two.txt", "two", "two");
        assert!(changed.recv_timeout(Duration::from_secs(8)).is_ok());
        drop(observation);
    }

    /// An agent or the terminal finishing a merge Svode stopped at (Stage 11
    /// 1.12) signals a state change without window focus, so the Dialog
    /// reads the repository again and its merge stop clears.
    #[tokio::test]
    async fn a_merge_finished_outside_svode_signals_a_state_change() {
        let _fixture = OBSERVATION_FIXTURES.lock().await;
        use std::sync::mpsc;
        use std::time::Duration;

        let repo = init_repo("Root", "root@example.test");
        commit(repo.path(), "page.md", "base\n", "base");
        git(repo.path(), &["checkout", "--quiet", "-b", "incoming"]);
        commit(repo.path(), "page.md", "incoming\n", "incoming");
        git(repo.path(), &["checkout", "--quiet", "-"]);
        commit(repo.path(), "page.md", "mine\n", "mine");
        let merge = Command::new("git")
            .args(["merge", "--no-edit", "incoming"])
            .current_dir(repo.path())
            .output()
            .expect("run git merge");
        assert!(!merge.status.success(), "the merge must stop at a conflict");
        assert!(repo.path().join(".git/MERGE_HEAD").exists());

        let expected = fs::canonicalize(repo.path()).unwrap();
        let cli = GitCli::detect().unwrap();
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready) = mpsc::channel();
        let observation = ActorObservation::start(
            cli,
            repo.path().to_path_buf(),
            move |_| {
                let _ = ready_tx.send(());
            },
            move |repository| {
                let _ = tx.send(repository.to_path_buf());
            },
        )
        .unwrap();
        // The first resolution of the sources: the observation is ready.
        ready.recv_timeout(OBSERVER_READY).unwrap();
        let drain = || while rx.recv_timeout(Duration::from_millis(500)).is_ok() {};
        let wait = |operation: &str| {
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(8))
                    .unwrap_or_else(|_| panic!("no state change after {operation}")),
                expected
            );
            drain();
        };
        drain();

        // Resolving the path changes the index; the merge commit then ends
        // the merge with no other change of the working copy.
        fs::write(repo.path().join("page.md"), "mine\nincoming\n").unwrap();
        git(repo.path(), &["add", "page.md"]);
        wait("resolving the path");
        git(repo.path(), &["commit", "--quiet", "--no-edit"]);
        assert!(!repo.path().join(".git/MERGE_HEAD").exists());
        wait("the merge commit");
        drop(observation);
    }

    /// DF-363: the stop returns while a resolution waits for its Git process,
    /// the stopped observation signals nothing once that process returns, and
    /// a new observation of the same Space neither waits for nor hears it.
    #[cfg(unix)]
    #[tokio::test]
    async fn stopping_during_a_resolution_neither_waits_nor_signals_afterwards() {
        let _fixture = OBSERVATION_FIXTURES.lock().await;
        use std::sync::mpsc;
        use std::time::Duration;

        let repo = init_repo("Root", "root@example.test");
        commit(repo.path(), "one.txt", "one", "one");
        let cli = GitCli::detect().unwrap();
        let bin = tempfile::tempdir().expect("fake git directory");
        let hold = bin.path().join("hold");
        let entered = bin.path().join("entered");
        let finished = bin.path().join("finished");
        fs::write(&hold, "").unwrap();
        // Git that does not start until the test removes the hold file; the
        // read of the SSH settings of the user (DF-378) passes at once.
        let fake = bin.path().join("git");
        svode_testkit::write_executable(
            &fake,
            format!(
                "#!/bin/sh\n[ \"$1\" = config ] && exec '{git}' \"$@\"\ntouch '{entered}'\nwhile [ -e '{hold}' ]; do sleep 0.05; done\n'{git}' \"$@\"\nstatus=$?\ntouch '{finished}'\nexit $status\n",
                entered = entered.display(),
                hold = hold.display(),
                git = cli.git_path().display(),
                finished = finished.display(),
            ),
        )
        .unwrap();
        let appears = |path: &Path| {
            let deadline = std::time::Instant::now() + Duration::from_secs(8);
            while !path.exists() {
                assert!(
                    std::time::Instant::now() < deadline,
                    "{} did not appear",
                    path.display()
                );
                std::thread::sleep(Duration::from_millis(20));
            }
        };

        let (stale_tx, stale) = mpsc::channel();
        let changed_tx = stale_tx.clone();
        let observation = ActorObservation::start(
            GitCli::for_test(fake),
            repo.path().to_path_buf(),
            move |_| {
                let _ = stale_tx.send("invalidate");
            },
            move |_| {
                let _ = changed_tx.send("changed");
            },
        )
        .unwrap();
        appears(&entered);

        // The stop must return while the resolution still waits.
        let (stopped_tx, stopped) = mpsc::channel();
        std::thread::spawn(move || {
            drop(observation);
            let _ = stopped_tx.send(());
        });
        if stopped.recv_timeout(Duration::from_secs(1)).is_err() {
            // Let the waiting stop finish instead of leaving it behind.
            fs::remove_file(&hold).unwrap();
            panic!("the stop waited for the resolution of the observation");
        }

        // A new observation of the same Space starts while the old one still
        // waits, and signals on its own.
        let (fresh_tx, fresh) = mpsc::channel();
        let (fresh_changed_tx, fresh_changed) = mpsc::channel();
        let restarted = ActorObservation::start(
            cli,
            repo.path().to_path_buf(),
            move |_| {
                let _ = fresh_tx.send(());
            },
            move |_| {
                let _ = fresh_changed_tx.send(());
            },
        )
        .unwrap();
        fresh.recv_timeout(OBSERVER_READY).unwrap();
        assert!(!finished.exists(), "the old resolution must still wait");

        // The old resolution returns now; its observation stays silent.
        fs::remove_file(&hold).unwrap();
        appears(&finished);
        assert!(
            stale.recv_timeout(Duration::from_secs(1)).is_err(),
            "the stopped observation signalled"
        );

        // The new observation keeps signalling state changes.
        while fresh_changed
            .recv_timeout(Duration::from_millis(500))
            .is_ok()
        {}
        commit(repo.path(), "two.txt", "two", "two");
        fresh_changed.recv_timeout(Duration::from_secs(8)).unwrap();
        assert!(
            stale.try_recv().is_err(),
            "the stopped observation signalled"
        );
        drop(restarted);
    }
}
