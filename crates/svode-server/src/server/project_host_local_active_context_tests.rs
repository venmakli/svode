use super::*;
use svode_core::routines::store_state::RoutineStoreState;
use svode_core::runtime::identity::DeviceIdentity;
use svode_runtime::channel::{ClientClass, ClientHello};
use svode_runtime::identity::ProjectAddress;
use svode_runtime::project_runtime::{
    LocalMcpActiveContextUpdate, PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT, StartupRecoveryState,
};
use svode_runtime::{Capability, Projection};
use tokio::{net::UnixStream, task::JoinHandle};

fn set(
    revision: u64,
    project: ProjectAddress,
    space_id: Option<&str>,
) -> LocalMcpActiveContextUpdate {
    LocalMcpActiveContextUpdate::Set {
        revision,
        project,
        space_id: space_id.map(str::to_owned),
    }
}

async fn publish(
    client: &ChannelClient,
    update: LocalMcpActiveContextUpdate,
) -> Result<Value, ChannelError> {
    client
        .call(
            RequestAddress::Host,
            PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT,
            object(serde_json::to_value(update).unwrap()),
        )
        .await
}

fn denied(result: Result<Value, ChannelError>) {
    assert!(
        matches!(
            result,
            Err(ChannelError::Operation(RuntimeError::AddressDenied))
        ),
        "{result:?}"
    );
}

fn desktop_hello() -> ClientHello {
    ClientHello {
        client_class: ClientClass::Desktop,
        ..hello()
    }
}

// Actual accept precedes Hello. A pre-existing connection with delayed
// Hello must keep its original native acceptance generation.
pub(super) async fn accepted_interface(f: &RecoveryClaimFixture) -> (UnixStream, JoinHandle<()>) {
    accepted_interface_with_provenance(f, true).await
}

async fn accepted_interface_with_provenance(
    f: &RecoveryClaimFixture,
    native_provenance: bool,
) -> (UnixStream, JoinHandle<()>) {
    let io = local::connect(&f.config).await.unwrap();
    let (accepted_io, caller) = f.listener.accept().await.unwrap();
    // Negative fixture: discard the actual accepted witness while
    // retaining the same identity, projection and native byte stream.
    let caller = if native_provenance {
        caller
    } else {
        svode_runtime::Connection::authenticated(Projection::Interface, caller.identity())
    };
    let host = f.host.clone();
    let placement = f.placement.clone();
    let lifecycle = f.lifecycle.clone();
    let access = ProjectAccess::new(placement.clone(), f.listener.owner().clone());
    let server = tokio::spawn(async move {
        serve_channel_with_registry(
            accepted_io,
            &host,
            &caller,
            |subscriber, owner_device| {
                let identity = owner_device.unwrap_or_else(|| caller.identity());
                let registry = ClientPlacement::registry(
                    placement.clone(),
                    subscriber,
                    lifecycle,
                    owner_device.is_none().then(|| access.clone()),
                    Some(access),
                    if owner_device.is_some() {
                        CallerAuthority::OwnerDevice
                    } else {
                        CallerAuthority::Local
                    },
                    identity.device_id.to_string(),
                    identity,
                );
                match owner_device {
                    Some(owner) => registry.with_owner_profile(host.clone(), owner),
                    None => placement.with_local_mcp_active_context(
                        registry
                            .with_project_catalogue(host.clone())
                            .with_local_automation(host.clone()),
                        &caller,
                    ),
                }
            },
            "active-context-fixture",
            |_, _, entry| placement.serves(Path::new(&entry.path)),
            ChannelResources {
                signals: Some(placement.signals()),
                streams: Some(&placement),
                allow_owner_devices: true,
            },
        )
        .await
        .unwrap();
    });
    (io, server)
}

pub(super) async fn connect_interface(f: &RecoveryClaimFixture) -> (ChannelClient, JoinHandle<()>) {
    let (io, server) = accepted_interface(f).await;
    let client = ChannelClient::connect(io, desktop_hello()).await.unwrap();
    assert_eq!(client.hello().projection, Projection::Interface);
    assert!(
        client
            .hello()
            .capabilities
            .contains(&Capability::LocalMcpActiveContext)
    );
    (client, server)
}

async fn close(client: ChannelClient, server: JoinHandle<()>) {
    client.close().await.unwrap();
    server.await.unwrap();
}

async fn assert_context(f: &RecoveryClaimFixture, root: &Path, space: Option<&str>) {
    let context = f
        .placement
        .projects()
        .current_local_mcp_active_context()
        .await
        .expect("current local active context");
    assert_eq!(
        context.project_path,
        svode_core::system_path::user_facing_path(root)
    );
    assert_eq!(context.active_space_id.as_deref(), space);
    assert_eq!(
        context.active_space_path,
        svode_core::system_path::user_facing_path(
            &space.map_or_else(|| root.to_path_buf(), |id| root.join(id))
        )
    );
}

async fn no_context(f: &RecoveryClaimFixture) {
    assert!(
        f.placement
            .projects()
            .current_local_mcp_active_context()
            .await
            .is_none()
    );
}

pub(super) async fn clean_open_project(f: &RecoveryClaimFixture) -> PathBuf {
    // Explicit setup of the actual served root and ready child; the
    // projection itself must never create any source, store or Work.
    let child = f.project.join("child");
    scaffold::scaffold(&child, "Child", "", "", scaffold::Storage::Own).unwrap();
    let config = f.project.join(".svode/config.json");
    let mut value: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    value["spaces"] = json!([{"id":"child","path":"child"}]);
    fs::write(&config, serde_json::to_vec(&value).unwrap()).unwrap();
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    previous
        .get_or_create(
            &IndexKey::Space {
                project: f.project.clone(),
                space_id: "child".into(),
            },
            &child,
        )
        .await
        .unwrap();
    previous.close_all().await;
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Clean, "{report:?}");
    no_context(f).await;
    assert!(!f.placement.serves(&f.project));
    assert!(!f.project.join(".svode/index.db").exists());
    let (unserved, server) = connect_interface(f).await;
    denied(
        publish(
            &unserved,
            set(1, f.host.local_project_address("unopened".into()), None),
        )
        .await,
    );
    denied(
        publish(
            &unserved,
            set(
                2,
                f.host.local_project_address("unopened".into()),
                Some("child"),
            ),
        )
        .await,
    );
    no_context(f).await;
    close(unserved, server).await;
    assert!(!f.placement.serves(&f.project));
    assert!(!f.project.join(".svode/index.db").exists());
    assert!(f.lifecycle.status().work.is_empty());
    let claim = f.listener.owner().claim_project(&f.project).unwrap();
    f.placement
        .projects()
        .open_claimed_project(&f.placement, &f.project, claim)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        while !f.lifecycle.status().work.is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(
        f.placement
            .projects()
            .index()
            .key_for_project_space_id(&f.project, Some("child"))
            .await
            .is_ok()
    );
    child
}

#[tokio::test]
async fn actual_native_local_active_projection_survives_unchanged_unavailable_retry() {
    use svode_runtime::project_open::LOCAL_RECHECK_OPERATION;
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let absent = f.project.with_file_name("absent");
    registry::add(&f.config, "disk", absent.to_str().unwrap()).unwrap();
    let previous = RoutineStoreState::new();
    previous
        .get_or_create(&IndexKey::Root(f.project.clone()), &f.project)
        .await
        .unwrap();
    previous.close_all().await;
    let report = f.placement.recover_prepared_startup().await.unwrap();
    assert_eq!(report.state, StartupRecoveryState::Blocked);
    let projects = f.placement.projects();
    let claim = f.listener.owner().claim_project(&f.project).unwrap();
    projects
        .open_claimed_project(&f.placement, &f.project, claim)
        .await
        .unwrap();
    let (client, server) = connect_interface(&f).await;
    publish(
        &client,
        set(1, f.host.local_project_address("unopened".into()), None),
    )
    .await
    .unwrap();
    let target = projects.current_local_mcp_active_context().await.unwrap();
    let accepted = projects.prepare_local_mcp_claim(&target).await.unwrap();
    for _ in 0..2 {
        client
            .call(RequestAddress::Host, LOCAL_RECHECK_OPERATION, Map::new())
            .await
            .unwrap();
        assert_context(&f, &f.project, None).await;
        projects.recheck_local_mcp_claim(&accepted).unwrap();
        assert!(!absent.exists());
    }

    // Replacing an old Routine anchor cannot invalidate a live project lease.
    let anchor = f.config.join("routine-discovery-integrity-v1");
    let old = anchor.with_extension("old");
    fs::rename(&anchor, &old).unwrap();
    fs::copy(&old, &anchor).unwrap();
    client
        .call(RequestAddress::Host, LOCAL_RECHECK_OPERATION, Map::new())
        .await
        .unwrap();
    assert_context(&f, &f.project, None).await;
    projects.recheck_local_mcp_claim(&accepted).unwrap();
    close(client, server).await;
}

#[tokio::test]
async fn actual_native_local_active_projection_generation_and_revision() {
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let child = clean_open_project(&f).await;
    let address = f.host.local_project_address("unopened".into());
    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    let config_before = fs::read(f.project.join(".svode/config.json")).unwrap();
    let index_roots = f.placement.projects().index().project_roots().await;
    let routine_keys = f
        .placement
        .projects()
        .routines()
        .open_keys_for_project(&f.project)
        .await
        .into_iter()
        .collect::<std::collections::HashSet<_>>();

    // Delayed Hello on an older actual accept cannot win over newer accept.
    let (delayed_io, delayed_server) = accepted_interface(&f).await;
    let (first, first_server) = connect_interface(&f).await;
    assert_eq!(
        publish(&first, set(1, address.clone(), None))
            .await
            .unwrap(),
        Value::Null
    );
    assert_context(&f, &f.project, None).await;
    let delayed = ChannelClient::connect(delayed_io, desktop_hello())
        .await
        .unwrap();
    denied(publish(&delayed, set(99, address.clone(), Some("child"))).await);
    assert_context(&f, &f.project, None).await;
    close(delayed, delayed_server).await;

    let (background, background_server) = connect_interface(&f).await;
    assert_context(&f, &f.project, None).await;
    denied(publish(&background, set(1, address.clone(), Some("missing"))).await);
    assert_context(&f, &f.project, None).await;
    assert_eq!(
        publish(&first, set(2, address.clone(), Some("child")))
            .await
            .unwrap(),
        Value::Null
    );
    assert_context(&f, &f.project, Some("child")).await;
    denied(publish(&first, set(1, address.clone(), None)).await);
    denied(publish(&first, set(2, address.clone(), None)).await);
    assert_context(&f, &f.project, Some("child")).await;

    // A newer valid revision reporting an invalid source removes only its
    // own previous selection; old stale revisions cannot bring it back.
    denied(publish(&first, set(3, address.clone(), Some("missing"))).await);
    no_context(&f).await;
    denied(publish(&first, set(2, address.clone(), None)).await);
    // Concurrent revisions cannot finish in stale order. The most recent
    // revision is the only possible final selection on this connection.
    let (earlier, later) = tokio::join!(
        publish(&first, set(4, address.clone(), Some("child"))),
        publish(&first, set(5, address.clone(), None))
    );
    if earlier.is_err() {
        denied(earlier);
    }
    later.unwrap();
    assert_context(&f, &f.project, None).await;

    // A new valid publisher may switch selection. Closing older publisher
    // cannot erase the new one, and the remaining old connection cannot
    // resurrect even after a clear or disconnect.
    publish(&background, set(2, address.clone(), Some("child")))
        .await
        .unwrap();
    assert_context(&f, &f.project, Some("child")).await;
    denied(publish(&first, set(99, address.clone(), None)).await);
    close(first, first_server).await;
    assert_context(&f, &f.project, Some("child")).await;

    let (clearer, clearer_server) = connect_interface(&f).await;
    publish(&clearer, LocalMcpActiveContextUpdate::Clear { revision: 1 })
        .await
        .unwrap();
    no_context(&f).await;
    denied(publish(&background, set(100, address.clone(), None)).await);
    close(clearer, clearer_server).await;
    denied(publish(&background, set(101, address.clone(), None)).await);
    no_context(&f).await;
    close(background, background_server).await;

    let (new, new_server) = connect_interface(&f).await;
    publish(&new, set(1, address.clone(), Some("child")))
        .await
        .unwrap();
    assert_context(&f, &f.project, Some("child")).await;
    let (inactive, inactive_server) = connect_interface(&f).await;
    close(new, new_server).await;
    no_context(&f).await;
    publish(&inactive, set(1, address.clone(), None))
        .await
        .unwrap();
    assert_context(&f, &f.project, None).await;

    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert_eq!(
        fs::read(f.project.join(".svode/config.json")).unwrap(),
        config_before
    );
    assert_eq!(
        f.placement.projects().index().project_roots().await,
        index_roots
    );
    assert_eq!(
        f.placement
            .projects()
            .routines()
            .open_keys_for_project(&f.project)
            .await
            .into_iter()
            .collect::<std::collections::HashSet<_>>(),
        routine_keys
    );
    assert!(
        f.listener
            .owner()
            .project_owner(&f.replacement)
            .unwrap()
            .is_none()
    );
    assert!(!f.replacement.join(".svode/index.db").exists());
    assert!(!database_path(&f.replacement).exists());
    assert!(database_path(&child).exists());
    assert!(f.lifecycle.status().work.is_empty());

    // Retire the actual served project with the publishing connection
    // still live. The weak projection cannot retain or reacquire it.
    f.placement
        .projects()
        .close_project(&f.placement, &f.project, false)
        .await;
    assert!(!f.placement.serves(&f.project));
    no_context(&f).await;
    denied(publish(&inactive, set(2, address, None)).await);
    close(inactive, inactive_server).await;
    f.placement.projects().close_all(&f.placement).await;
}

#[tokio::test]
async fn actual_native_local_active_projection_refuses_nonlocal_unserved_and_retargeted_source() {
    let f = RecoveryClaimFixture::new_with_anchor(true).await;
    let child = clean_open_project(&f).await;
    let address = f.host.local_project_address("unopened".into());
    let (local_client, local_server) = connect_interface(&f).await;
    publish(&local_client, set(1, address.clone(), None))
        .await
        .unwrap();
    assert_context(&f, &f.project, None).await;

    let (io, forged_server) = accepted_interface_with_provenance(&f, false).await;
    let forged = ChannelClient::connect(io, desktop_hello()).await.unwrap();
    assert!(
        !forged
            .hello()
            .capabilities
            .contains(&Capability::LocalMcpActiveContext)
    );
    assert!(matches!(
        publish(&forged, set(1, address.clone(), Some("child"))).await,
        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
    ));
    close(forged, forged_server).await;

    let (io, owner_server) = accepted_interface(&f).await;
    let owner = ChannelClient::connect_owner(
        io,
        desktop_hello(),
        DeviceIdentity {
            id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
            name: "Remote owner device".into(),
        },
        Some(f.host.identity().machine.id),
    )
    .await
    .unwrap();
    assert!(
        !owner
            .hello()
            .capabilities
            .contains(&Capability::LocalMcpActiveContext)
    );
    assert!(matches!(
        publish(&owner, set(1, address.clone(), Some("child"))).await,
        Err(ChannelError::Operation(RuntimeError::CapabilityUnavailable))
    ));
    close(owner, owner_server).await;

    let mut agent_listener = local::AgentListener::bind(f.host.clone(), Placement::Standalone)
        .await
        .unwrap();
    let agent_server = tokio::spawn(async move {
        agent_listener
            .accept()
            .await
            .unwrap()
            .serve_empty_projection_for_test("active-context-fixture")
            .await
            .unwrap();
    });
    let agent = local::connect_agent(&f.config, Placement::Standalone, "active-context-fixture")
        .await
        .unwrap();
    assert!(
        !agent
            .hello()
            .capabilities
            .contains(&Capability::LocalMcpActiveContext)
    );
    assert!(matches!(
        publish(&agent, set(1, address.clone(), Some("child"))).await,
        Err(ChannelError::Operation(RuntimeError::ProjectionDenied))
    ));
    close(agent, agent_server).await;
    assert_context(&f, &f.project, None).await;

    let registry_before = fs::read(registry::file(&f.config)).unwrap();
    let (invalid, invalid_server) = connect_interface(&f).await;
    let foreign = ProjectAddress {
        machine_id: "00000000-0000-4000-8000-000000000001".parse().unwrap(),
        ..address.clone()
    };
    denied(publish(&invalid, set(1, foreign, None)).await);
    denied(
        publish(
            &invalid,
            set(2, f.host.local_project_address("unknown".into()), None),
        )
        .await,
    );
    // The operation's DTO cannot supply local paths or claimed identity.
    assert!(matches!(
        invalid.call(RequestAddress::Host, PUBLISH_LOCAL_MCP_ACTIVE_CONTEXT,
            object(json!({"type":"set","revision":3,"project":address,"spaceId":null,"projectPath":f.replacement}))).await,
        Err(ChannelError::Operation(RuntimeError::InvalidParameters { .. }))
    ));
    assert_context(&f, &f.project, None).await;
    close(invalid, invalid_server).await;
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    assert!(
        f.listener
            .owner()
            .project_owner(&f.replacement)
            .unwrap()
            .is_none()
    );
    assert!(!database_path(&f.replacement).exists());
    assert!(!f.replacement.join(".svode/index.db").exists());

    // A selected source physically replaced under the same ready Space
    // spelling is not the publication's original source/generation.
    publish(&local_client, set(2, address.clone(), Some("child")))
        .await
        .unwrap();
    assert_context(&f, &f.project, Some("child")).await;
    let moved = f.project.join("moved");
    fs::rename(&child, &moved).unwrap();
    fs::create_dir(&child).unwrap();
    fs::create_dir(child.join(".svode")).unwrap();
    fs::copy(
        moved.join(".svode/config.json"),
        child.join(".svode/config.json"),
    )
    .unwrap();
    no_context(&f).await;
    denied(publish(&local_client, set(3, address.clone(), Some("child"))).await);
    assert!(!database_path(&child).exists());
    assert!(!child.join(".svode/index.db").exists());
    fs::remove_dir_all(&child).unwrap();
    fs::rename(&moved, &child).unwrap();
    no_context(&f).await;

    // A registration pointing elsewhere cannot be rebound, even with a
    // readable, valid replacement project. The internal candidate is
    // re-observed; no extra native ownership or stores are acquired.
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.replacement, &f.alias).unwrap();
    denied(publish(&local_client, set(4, address, None)).await);
    no_context(&f).await;
    assert!(
        f.listener
            .owner()
            .project_owner(&f.replacement)
            .unwrap()
            .is_none()
    );
    assert!(!database_path(&f.replacement).exists());
    assert!(!f.replacement.join(".svode/index.db").exists());
    assert_eq!(
        fs::read(registry::file(&f.config)).unwrap(),
        registry_before
    );
    fs::remove_file(&f.alias).unwrap();
    std::os::unix::fs::symlink(&f.project, &f.alias).unwrap();
    close(local_client, local_server).await;
    f.placement.projects().close_all(&f.placement).await;
}
