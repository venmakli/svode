use super::*;
use svode_runtime::{ChannelRegistry, channel::serve_channel};
use tokio::time::{error::Elapsed, timeout};

#[tokio::test]
async fn launched_owner_can_finish_recovery_before_welcome_on_the_first_socket() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!("fixture did not win the election");
    };

    // The elected owner binds before protected recovery starts accepting clients.
    // Keep its first socket open and hold Welcome past a passive join's budget.
    let connecting = async {
        let client = join_after_launch(&config, START_TIMEOUT, false).await?;
        verify_projects(&client, &host, &[]).await?;
        Ok::<_, Box<dyn std::error::Error>>(client)
    };
    let mut connecting = std::pin::pin!(timeout(START_TIMEOUT, connecting));
    let (io, caller) = tokio::select! {
        accepted = listener.accept() => accepted.unwrap(),
        _ = &mut connecting => panic!("startup finished before accept"),
    };
    assert!(
        timeout(
            CONNECT_TIMEOUT + Duration::from_millis(500),
            &mut connecting
        )
        .await
        .is_err(),
        "startup abandoned the original socket at the passive join deadline"
    );
    let registry = ChannelRegistry::new([]);
    let (served, ()) = tokio::join!(
        serve_channel(
            io,
            &host,
            &caller,
            &registry,
            BUILD,
            |_, _, _| false,
            ChannelResources::default(),
        ),
        async {
            let client = connecting.await.unwrap().unwrap();
            assert_eq!(client.hello().instance_id, host.identity().instance_id);
            client.close().await.unwrap();
        }
    );
    served.unwrap();
}

#[tokio::test]
async fn passive_join_keeps_its_short_welcome_deadline() {
    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let LocalStart::Serve(_listener) = start_or_connect(host).await.unwrap() else {
        panic!("fixture did not win the election");
    };
    let result = timeout(CONNECT_TIMEOUT + Duration::from_secs(2), join(&config))
        .await
        .expect("passive join used the startup deadline");
    assert!(matches!(result, Err(error) if error.is::<Elapsed>()));
}

#[tokio::test]
async fn passive_observation_never_restarts_the_real_idle_clock() {
    use std::{fs, os::unix::fs::PermissionsExt};
    use svode_runtime::local::{LocalOwner, observation::Observation};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::UnixStream;
    use tokio::time::{advance, pause, resume};

    async fn read(io: &mut UnixStream, inventory: bool) -> Observation {
        io.write_u8(if inventory { 2 } else { 1 }).await.unwrap();
        let size = io.read_u32().await.unwrap();
        assert!(size < 1024);
        let mut bytes = vec![0; size as usize];
        io.read_exact(&mut bytes).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    for observe in [false, true] {
        let root = tempfile::Builder::new()
            .prefix("sv-o-")
            .tempdir_in("/tmp")
            .unwrap();
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let data = root.path().canonicalize().unwrap().join("data");
        svode_core::runtime::device::create_config_dir(&data).unwrap();
        let config = root.path().canonicalize().unwrap().join("config");
        let project = root.path().canonicalize().unwrap().join("project");
        svode_core::runtime::device::create_config_dir(&config).unwrap();
        svode_core::project::scaffold::scaffold(
            &project,
            "Passive",
            "",
            "",
            svode_core::project::scaffold::Storage::Own,
        )
        .unwrap();
        fs::set_permissions(project.join(".svode"), fs::Permissions::from_mode(0o700)).unwrap();
        registry::add(&config, "registered", project.to_str().unwrap()).unwrap();
        let host = Arc::new(RuntimeHost::open(&config).unwrap());
        let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
            panic!("fixture did not win the election");
        };
        let probe = LocalOwner::embedded(&RuntimeHost::open(&config).unwrap()).unwrap();
        let mut restart = None;
        let mut server = Box::pin(serve(
            listener,
            host.clone(),
            data,
            foreground_spec(vec![project.clone()]),
            true,
            &mut restart,
        ));
        let client = tokio::select! {
            result = &mut server => panic!("unexpected early return: {result:?}"),
            result = join_after_launch(&config, START_TIMEOUT, false) => result.unwrap(),
        };
        assert!(probe.claim_project(&project).is_err());
        let socket = config.join(".rt/o");
        let mut active = None;
        let mut stalled = None;
        if observe {
            let mut channel = UnixStream::connect(&socket).await.unwrap();
            let first = tokio::select! {
                result = &mut server => panic!("server left: {result:?}"),
                value = read(&mut channel, false) => value,
            };
            assert_eq!(first.instance_id, host.identity().instance_id);
            assert_eq!(first.clients, 1);
            assert!(first.inventory.is_none());
            active = Some(channel);
            let mut slow = UnixStream::connect(&socket).await.unwrap();
            slow.write_all(&[1; 1024]).await.unwrap();
            stalled = Some(slow);
        }
        // Exercise the same project admission used by an ordinary client
        // while the slow observer is not consuming responses.
        tokio::select! {
            result = &mut server => panic!("unexpected early return: {result:?}"),
            result = verify_projects(&client, &host, std::slice::from_ref(&project)) => result.unwrap(),
        }
        let (status, inventory) = tokio::select! {
            result = &mut server => panic!("unexpected early return: {result:?}"),
            result = async { tokio::join!(status(&client), async {
                match active.as_mut() {
                    Some(io) => Some(read(io, true).await),
                    None => None,
                }
            }) } => result,
        };
        let status = status.unwrap();
        assert!(status.work.is_empty());
        if let Some(snapshot) = inventory {
            assert_eq!(snapshot.clients, 1);
            assert_eq!(snapshot.inventory.as_deref(), Some(&status));
        }
        // The real Interface disconnect starts the only idle deadline. Keep
        // yielding to serve and its socket tasks without advancing test time.
        pause();
        // Keep the test clock under explicit control while the OS delivers IO.
        let driver = tokio::spawn(async {
            loop {
                tokio::task::yield_now().await;
            }
        });
        client.close().await.unwrap();
        for _ in 0..100 {
            tokio::select! {
                result = &mut server => panic!("early exit: {result:?}"),
                _ = tokio::task::yield_now() => {}
            }
        }
        for tick in 1..=29 {
            advance(Duration::from_millis(100)).await;
            if let Some(io) = active.as_mut() {
                let snapshot = tokio::select! {
                    result = &mut server => panic!("early exit: {result:?}"),
                    value = read(io, tick % 2 == 0) => value,
                };
                assert_eq!(snapshot.clients, 0);
                assert_eq!(snapshot.counts.total(), 0);
                assert_eq!(snapshot.inventory.is_some(), tick % 2 == 0);
                assert!(!snapshot.stopping && !snapshot.recovery);
                if tick == 15 {
                    drop(stalled.take());
                    stalled = Some(UnixStream::connect(&socket).await.unwrap());
                }
            } else {
                tokio::select! {
                    result = &mut server => panic!("early exit: {result:?}"),
                    _ = tokio::task::yield_now() => {}
                }
            }
        }
        assert!(probe.claim_project(&project).is_err());
        // The socket closes at retirement, before async project shutdown.
        // Bound native IO by wall time without moving the idle deadline.
        assert!(socket.exists());
        advance(Duration::from_millis(101)).await;
        let wall = std::time::Instant::now();
        let finished = loop {
            tokio::select! {
                result = &mut server => {
                    result.unwrap();
                    break true;
                }
                _ = tokio::task::yield_now() => {
                    if !socket.exists() {
                        break false;
                    }
                    assert!(wall.elapsed() < Duration::from_secs(5), "observer extended idle: {observe}");
                }
            }
        };
        driver.abort();
        resume();
        if !finished {
            timeout(Duration::from_secs(10), &mut server)
                .await
                .expect("project shutdown")
                .unwrap();
        }
        drop(server);
        // A process-wide Tokio runtime can retain the placement until
        // process exit. Project ownership must end in serve itself.
        assert!(probe.claim_project(&project).is_ok());
        assert!(!socket.exists());
        drop((active, stalled));
    }
}

// Replace one native acceptance, never the existing channels or their
// commands. The real server and its clients run in the same joined task.
tokio::task_local! {
    pub(super) static FAIL_ACCEPT: std::cell::Cell<bool>;
}

pub(super) fn accept_result<T>(peer: T) -> std::result::Result<T, LocalError> {
    if FAIL_ACCEPT
        .try_with(|fail| fail.replace(false))
        .unwrap_or(false)
    {
        return Err(io::Error::from_raw_os_error(libc::EMFILE).into());
    }
    Ok(peer)
}

pub(super) async fn fail_next_accept<T, E>(
    connect: impl Future<Output = std::result::Result<T, E>>,
) {
    FAIL_ACCEPT.with(|fail| fail.set(true));
    assert!(connect.await.is_err());
    FAIL_ACCEPT.with(|fail| assert!(!fail.get(), "the connection must reach accept"));
}

#[tokio::test(start_paused = true)]
async fn accept_retries_only_emfile_and_keeps_each_deadline_across_cancellation() {
    use tokio::time::{Instant, advance};

    let failure = |code| {
        std::future::ready(Err::<(), _>(LocalError::Io(io::Error::from_raw_os_error(
            code,
        ))))
    };
    let mut entry = LocalAccept::default();
    for _ in 0..2 {
        let start = Instant::now();
        assert_eq!(entry.next(failure(libc::EMFILE)).await.unwrap(), None);
        for _ in 0..4 {
            tokio::select! {
                biased;
                _ = entry.next(std::future::ready(Ok(()))) => panic!("retried while paused"),
                _ = std::future::ready(()) => {}
            }
            advance(ACCEPT_RETRY / 4).await;
        }
        assert_eq!(
            entry.next(std::future::ready(Ok(()))).await.unwrap(),
            Some(())
        );
        assert!(start.elapsed() < ACCEPT_RETRY * 2);
    }
    for code in [libc::EBADF, libc::ENFILE] {
        assert!(
            matches!(entry.next(failure(code)).await, Err(LocalError::Io(error)) if error.raw_os_error() == Some(code))
        );
    }
    assert!(
        entry
            .next(std::future::ready(Err::<(), _>(LocalError::WrongPeer)))
            .await
            .unwrap()
            .is_none()
    );
}

// Run the real bridge in its own process. Only the native job submission is
// replaced, so this test never registers a launchd job or a systemd unit.
#[test]
fn delayed_owner_bridge_child() {
    if std::env::var_os("SVODE_TEST_LAUNCH_RECEIPT").is_some() {
        bridge::run(std::iter::empty()).unwrap();
        // The pipe belongs to the bridge. Do not append a libtest summary
        // to the frame stream after the client has disconnected.
        std::process::exit(0);
    }
}

#[tokio::test]
async fn desktop_bootstrap_waits_for_delayed_welcome_and_returns_direct_channel() {
    use svode_runtime::local::control::LocalControl;
    use tokio::time::sleep;

    const RECEIPT: &str = "SVODE_TEST_LAUNCH_RECEIPT";
    let Some(receipt) = std::env::var_os(RECEIPT) else {
        let home = tempfile::Builder::new()
            .prefix("sv-d-")
            .tempdir_in("/tmp")
            .unwrap();
        let test = std::env::current_exe().unwrap();
        let result = timeout(
            Duration::from_secs(50),
            tokio::process::Command::new(&test)
                .arg("desktop_bootstrap_waits_for_delayed_welcome_and_returns_direct_channel")
                .arg("--nocapture")
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", home.path().join("config"))
                .env("XDG_DATA_HOME", home.path().join("data"))
                .env(device::PRODUCT_IDENTIFIER_ENV, "svode-test-delay")
                .env(RECEIPT, home.path().join("started"))
                .env("SVODE_TEST_SERVER", &test)
                .kill_on_drop(true)
                .status(),
        )
        .await
        .expect("client process deadline")
        .unwrap();
        assert!(result.success());
        return;
    };
    let config = device::config_dir().unwrap();
    let data = device::data_dir().unwrap();
    device::create_config_dir(&config).unwrap();
    device::create_config_dir(&data).unwrap();
    registry::initialize_new_registry(&config).unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let script = config.join("bridge");
    svode_testkit::write_executable(
        &script,
        r#"#!/bin/sh
test "$1" = stdio-bridge || exit 1
exec "$SVODE_TEST_SERVER" delayed_owner_bridge_child --quiet --nocapture
"#,
    )
    .unwrap();
    let control = LocalControl::new(&config, BUILD);
    let client = async {
        let direct = control.start_or_join(&script).await.unwrap();
        assert_eq!(direct.hello().instance_id, host.identity().instance_id);
        assert_eq!(
            status(&direct).await.unwrap().instance_id,
            host.identity().instance_id
        );
    };
    let owner = async {
        while !Path::new(&receipt).exists() {
            sleep(Duration::from_millis(10)).await;
        }
        let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
            panic!("unexpected incumbent");
        };
        sleep(Duration::from_secs(15)).await;
        serve(
            listener,
            host.clone(),
            data,
            foreground_spec(Vec::new()),
            true,
            &mut None,
        )
        .await
        .unwrap();
    };
    tokio::select! {
        _ = client => (),
        _ = owner => panic!("owner left before direct connection"),
    }
}

#[tokio::test]
async fn direct_join_rejects_a_welcome_from_an_unelected_instance() {
    use svode_runtime::local::control::{ControlError, LocalControl};

    let root = tempfile::tempdir().unwrap();
    let config = root.path().canonicalize().unwrap();
    let host = Arc::new(RuntimeHost::open(&config).unwrap());
    let LocalStart::Serve(listener) = start_or_connect(host.clone()).await.unwrap() else {
        panic!("unexpected incumbent");
    };
    let other = Arc::new(RuntimeHost::open(&config).unwrap());
    assert_ne!(other.identity().instance_id, host.identity().instance_id);
    let control = LocalControl::new(&config, BUILD);
    let (result, _) = tokio::join!(control.join_only(), async {
        let (stream, caller) = listener.accept().await.unwrap();
        serve_channel(
            stream,
            &other,
            &caller,
            &ChannelRegistry::new([]),
            BUILD,
            |_, _, _| false,
            ChannelResources::default(),
        )
        .await
    });
    assert!(matches!(result, Err(ControlError::UnknownOwner)));
}
