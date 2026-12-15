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
        let client = join_after_launch(&config).await?;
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
