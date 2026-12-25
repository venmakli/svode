use super::*;
use svode_runtime::local::observation::menu::{MenuSummary, Phase, StopDialog, StopStep};
use svode_runtime::local::observation::{ServerObserver, ServerState};
use tokio::sync::oneshot;

pub(super) struct OpenMenu {
    dialog: StopDialog,
    release: oneshot::Sender<()>,
    delayed: std::pin::Pin<Box<dyn Future<Output = ServerState>>>,
}

pub(super) async fn open(
    installation: &Installation,
    layout: &Layout,
    client: &ChannelClient,
) -> OpenMenu {
    let mut observer = ServerObserver::for_test(installation.config().into(), layout.clone());
    let summary = MenuSummary::from_state(&observer.refresh().await, BootStart::Unknown);
    let (step, current) = tokio::join!(summary.prepare_stop(&mut observer), status(client));
    let StopStep::Confirm(dialog) = step else {
        panic!("no stop dialog: {summary:?} {step:?}");
    };
    assert_eq!(dialog.status(), &current.unwrap());
    assert!(!dialog.status().work.is_empty());
    let (ready, release) = observer.hold_next_reply_for_test();
    // Suspend consumption of this exact response across the whole handoff.
    let mut delayed = Box::pin(async move { observer.inventory().await });
    tokio::select! {
        result = &mut delayed => panic!("missing delayed inventory: {result:?}"),
        result = ready => result.unwrap(),
    }
    let writer = fs::File::open(layout.root().parent().unwrap()).unwrap();
    writer
        .try_lock()
        .expect("pending reply retained publication lock");
    OpenMenu {
        dialog,
        release,
        delayed,
    }
}

impl OpenMenu {
    pub(super) async fn after_publication(
        self,
        installation: &Installation,
        layout: &Layout,
        client: &ChannelClient,
    ) -> ServerObserver {
        self.release.send(()).unwrap();
        let stale = MenuSummary::from_state(&self.delayed.await, BootStart::Unknown);
        assert_eq!(stale.phase, Phase::Unknown);
        assert!(!stale.can_stop());
        let mut observer = ServerObserver::for_test(installation.config().into(), layout.clone());
        let (state, current) = tokio::join!(observer.inventory(), status(client));
        let current = current.unwrap();
        assert_ne!(self.dialog.status().instance_id, current.instance_id);
        assert!(matches!(self.dialog.check(&state), Err(StopStep::Replaced)));
        let ServerState::Running {
            snapshot,
            generation,
            waiting_for_update,
        } = state
        else {
            panic!("new generation unavailable: {state:?}");
        };
        assert!(!waiting_for_update);
        assert_eq!(snapshot.inventory.as_deref(), Some(&current));
        assert_eq!(
            layout.active().unwrap().dir.file_name().unwrap(),
            generation.as_str()
        );
        eprintln!(
            "published {} -> {} ({generation}), stale reply Unknown, old consent Replaced",
            self.dialog.status().instance_id,
            current.instance_id
        );
        assert!(matches!(
            self.dialog.confirm(&mut observer).await,
            StopStep::Replaced
        ));
        assert_eq!(status(client).await.unwrap(), current);
        observer
    }
}

pub(super) async fn stopped(mut observer: ServerObserver, layout: &Layout, config: &Path) {
    let pointer = layout.root().join("current");
    let journal = layout.root().join("pending-install.json");
    let before = fs::read_link(&pointer).unwrap();
    assert!(!journal.exists());
    assert_eq!(observer.refresh().await, ServerState::Stopped);
    assert_eq!(observer.inventory().await, ServerState::Stopped);
    assert!(!local::server_lease_held(config).await.unwrap());
    assert_eq!(fs::read_link(pointer).unwrap(), before);
    assert!(!journal.exists());
}
