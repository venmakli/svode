use super::*;
use svode_core::system_path::user_facing_path;
use svode_protocol::routing::names::{LOCAL_SELECT_OPERATION, OPEN_FOLDER_OPERATION};
use svode_runtime::local::{OwnerIdentity, control::request_stop};

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_local_folder_requests_preserve_one_registration_and_owner() {
    timeout(Duration::from_secs(90), exercise_folder_pairs())
        .await
        .expect("concurrent folder requests complete");
}

async fn exercise_folder_pairs() {
    let installation = Installation::isolated();
    let config = installation.config();
    let fixture = tempfile::tempdir().unwrap();
    let control = LocalControl::new(config, "concurrent-folder");
    #[cfg(unix)]
    let (mut server, first) = start_empty_demand(&installation).await;
    #[cfg(windows)]
    let (mut server, first) = {
        registry::initialize_new_registry(config).unwrap();
        installation.seed_server_profile().await;
        let child = installation.command().spawn().unwrap();
        (child, ready(&control).await)
    };
    let second = control.join_only().await.unwrap().unwrap();
    assert_eq!(first.hello().instance_id, second.hello().instance_id);
    let owner = OwnerIdentity {
        instance_id: first.hello().instance_id,
        placement: Placement::Standalone,
    };
    let observer = LocalOwner::embedded(&RuntimeHost::open(config).unwrap()).unwrap();
    for (case, left_alias, right_alias) in [
        ("folder-first", false, true),
        ("alias-first", true, false),
        ("same-path", false, false),
    ] {
        // Each pair starts with a new unregistered physical directory.
        let folder = fixture.path().join(case);
        #[cfg(unix)]
        make_project(&folder, case, None);
        #[cfg(windows)]
        make_project(&folder, case);
        let keep = folder.join("Keep.md");
        fs::write(&keep, case).unwrap();
        let canonical = folder.canonicalize().unwrap();
        let store = svode_core::routines::store_state::RoutineStoreState::new();
        store
            .get_or_create(
                &svode_core::index::IndexKey::Root(canonical.clone()),
                &canonical,
            )
            .await
            .unwrap();
        store.close_all().await;

        let path = user_facing_path(&canonical);
        let direct = Path::new(&path);
        #[cfg(unix)]
        let alias = {
            let link = fixture.path().join(format!("{case}-link"));
            std::os::unix::fs::symlink(direct, &link).unwrap();
            link
        };
        // Windows accepts both the local drive path and its verbatim form
        // without granting the test account symlink privileges.
        #[cfg(windows)]
        let alias = canonical;
        assert_ne!(direct.as_os_str(), alias.as_os_str());
        // Compare the actual device/inode or volume/file ID. Release this
        // temporary claim before either client asks the server to open.
        observer
            .claim_project(direct)
            .unwrap()
            .validate(&alias)
            .unwrap();
        let before = registry::read(config).unwrap().spaces.len();
        let left = if left_alias { alias.as_path() } else { direct };
        let right = if right_alias { alias.as_path() } else { direct };
        // Poll the two clients in the specified order. The runtime barrier
        // tests cover exact scheduling inside the server.
        let (a, b) = tokio::join!(biased; open_folder(&first, left), open_folder(&second, right));
        let a = a.unwrap_or_else(|e| panic!("{case} first request: {e:?}"));
        let b = b.unwrap_or_else(|e| panic!("{case} second request: {e:?}"));
        let entry = registry::find_by_path(config, direct).unwrap();
        assert_eq!(registry::read(config).unwrap().spaces.len(), before + 1);
        assert_eq!(entry.path, path);
        for reply in [a, b] {
            assert_eq!(reply["id"], entry.id);
            assert_eq!(reply["path"], path);
        }
        for spelling in [direct, alias.as_path()] {
            assert_eq!(observer.project_owner(spelling).unwrap(), Some(owner));
            assert!(
                matches!(observer.claim_project(spelling), Err(LocalError::ProjectOwned(id)) if id == owner)
            );
        }
        assert_eq!(fs::read(&keep).unwrap(), case.as_bytes());
        assert!(!folder.join(".svode/index.db").try_exists().unwrap());

        let address = ProjectAddress {
            machine_id: first.hello().machine.id,
            project_id: entry.id,
        };
        let selected = first
            .call_keyed(
                RequestAddress::Host,
                LOCAL_SELECT_OPERATION,
                object(json!({"address": address, "expectedPath": path, "recordOpen": true})),
                first.operation_key(),
            )
            .await
            .unwrap();
        assert_eq!(selected, json!({"outcome": "opened", "address": address}));
        let page = second
            .call(
                RequestAddress::Space {
                    project: address,
                    space_id: None,
                },
                "read_page",
                object(json!({"path": "Keep.md"})),
            )
            .await
            .unwrap();
        assert_eq!(page["body"], case);
        assert_eq!(fs::read(&keep).unwrap(), case.as_bytes());
    }
    assert!(matches!(
        request_stop(&first, None).await.unwrap(),
        StopOutcome::Stopping
    ));
    assert!(server.wait().await.unwrap().success());
}

async fn open_folder(client: &ChannelClient, path: &Path) -> Result<Value, ChannelError> {
    client
        .call_keyed(
            RequestAddress::Host,
            OPEN_FOLDER_OPERATION,
            object(json!({"path": path})),
            client.operation_key(),
        )
        .await
}
