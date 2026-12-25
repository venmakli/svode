//! Passive installed-server observation. Each request gives one credit for a
//! fresh complete sample. Slow readers never accumulate snapshots, acquire
//! project leases or enter the ordinary Interface/Agent admission paths.

use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use svode_core::process::native_sources::{NativeExecutableSource, NativeProcessObservation};
use svode_install::{InstalledPeerImage, Layout, ObservationSelection};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(target_os = "macos")]
use tokio::net::UnixStream as ClientStream;
#[cfg(windows)]
use tokio::net::windows::named_pipe::NamedPipeClient as ClientStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;
use uuid::Uuid;

use super::control::LocalControl;
use super::platform::{ObservationListener, ObservationStream, connect_observer};
use super::{LocalError, LocalListener, owner::verify_server_instance, server_lease_held};
use crate::lifecycle::{Guarantees, Lifecycle, LifecycleStatus};

pub mod menu;

const SUMMARY: u8 = 1;
const INVENTORY: u8 = 2;
const SHOW_INDICATOR: u8 = 3;
const MAX_FRAME: usize = 8 * 1024 * 1024;
const MAX_READERS: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCounts {
    pub agents: usize,
    pub routines: usize,
    pub terminals: usize,
    pub other: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WorkSummary {
    Detailed(WorkCounts),
    Total { total: usize },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub instance_id: Uuid,
    pub guarantees: Guarantees,
    pub clients: usize,
    pub counts: WorkSummary,
    pub reading: bool,
    pub recovery: bool,
    pub stopping: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inventory: Option<Box<LifecycleStatus>>,
}

/// A disabled or broken observer endpoint must not prevent normal service.
/// Tasks own only authenticated streams and detached replies, never Lifecycle.
pub struct ObservationServer {
    endpoint: ObservationListener,
    readers: JoinSet<Option<(ObservationStream, bool)>>,
    indicator: Option<mpsc::Sender<oneshot::Sender<()>>>,
}

impl ObservationServer {
    pub async fn bind(server: &LocalListener) -> Result<Self, LocalError> {
        Ok(Self {
            endpoint: ObservationListener::bind(server).await?,
            readers: JoinSet::new(),
            indicator: None,
        })
    }

    /// Only the elected host starts an indicator. A user-opened check can
    /// ask it to reveal the summary without reserving an ordinary client.
    pub fn indicator_requests(&mut self) -> mpsc::Receiver<oneshot::Sender<()>> {
        let (sender, receiver) = mpsc::channel(1);
        self.indicator = Some(sender);
        receiver
    }

    /// Drive after the service's admission and retirement branches. Only a
    /// valid request reaches the snapshot owner and only at the time of use.
    pub async fn step(&mut self, lifecycle: &Lifecycle, clients: usize) -> Result<(), LocalError> {
        tokio::select! {
            result = self.readers.join_next(), if !self.readers.is_empty() => {
                if let Some(Ok(Some((stream, inventory)))) = result {
                    let reply = lifecycle.passive_snapshot(clients, inventory);
                    self.readers.spawn(exchange(stream, Some(reply), self.indicator.clone()));
                }
            }
            result = self.endpoint.accept(), if self.readers.len() < MAX_READERS => {
                match result {
                    Ok(stream) => { self.readers.spawn(exchange(stream, None, None)); }
                    Err(LocalError::WrongPeer) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(())
    }
}

async fn exchange(
    mut stream: ObservationStream,
    reply: Option<Observation>,
    indicator: Option<mpsc::Sender<oneshot::Sender<()>>>,
) -> Option<(ObservationStream, bool)> {
    if let Some(reply) = reply {
        let bytes = serde_json::to_vec(&reply).ok()?;
        if bytes.len() > MAX_FRAME {
            return None;
        }
        timeout(REQUEST_TIMEOUT, async {
            stream.write_u32(bytes.len() as u32).await?;
            stream.write_all(&bytes).await
        })
        .await
        .ok()?
        .ok()?;
    }
    let request = timeout(Duration::from_secs(15), stream.read_u8())
        .await
        .ok()?
        .ok()?;
    match request {
        SUMMARY | INVENTORY => Some((stream, request == INVENTORY)),
        SHOW_INDICATOR => {
            let (ack, receipt) = oneshot::channel();
            indicator?.try_send(ack).ok()?;
            timeout(REQUEST_TIMEOUT, async {
                receipt.await.ok()?;
                stream.write_u8(SHOW_INDICATOR).await.ok()
            })
            .await
            .ok()?;
            None
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ServerState {
    Unknown,
    Stopped,
    Unsupported,
    Switching,
    Running {
        generation: String,
        waiting_for_update: bool,
        snapshot: Observation,
    },
}

/// Serial ownership prevents an old response from overwriting a newer one.
/// A cancelled read drops the stream, including any queued response bytes.
pub struct ServerObserver {
    control: LocalControl,
    stream: Option<Subscription>,
    #[cfg(all(feature = "test-support", target_os = "macos"))]
    fixture: Option<Layout>,
    #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
    hold_reply: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
}

struct Subscription {
    io: ClientStream,
    generation: String,
    instance: Option<Uuid>,
    peer: NativeProcessObservation,
    image: InstalledPeerImage,
}

impl ServerObserver {
    pub fn new(config: PathBuf, build: &str) -> Self {
        Self {
            control: LocalControl::installed(config, build),
            stream: None,
            #[cfg(all(feature = "test-support", target_os = "macos"))]
            fixture: None,
            #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
            hold_reply: None,
        }
    }

    /// Redirect only the passive read. LocalControl still requires the installed account.
    #[cfg(all(feature = "test-support", target_os = "macos"))]
    pub fn for_test(config: PathBuf, layout: Layout) -> Self {
        Self {
            fixture: Some(layout),
            ..Self::new(config, "observation-test")
        }
    }

    #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
    pub fn hold_next_reply_for_test(&mut self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (ready, received) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        self.hold_reply = Some((ready, wait));
        (received, release)
    }

    /// Always request a new snapshot when reopening a menu or waking up.
    pub async fn refresh(&mut self) -> ServerState {
        self.sample(false).await
    }

    /// A one-shot check consumes its already authenticated subscription.
    /// Missing acknowledgement leaves the caller's own summary visible.
    pub async fn show_indicator(&mut self) -> bool {
        let Some(mut stream) = self.stream.take() else {
            return false;
        };
        timeout(REQUEST_TIMEOUT, async {
            stream.io.write_u8(SHOW_INDICATOR).await.is_ok()
                && matches!(stream.io.read_u8().await, Ok(SHOW_INDICATOR))
        })
        .await
        .unwrap_or(false)
    }

    /// The full work and its exact confirmation are returned atomically.
    pub async fn inventory(&mut self) -> ServerState {
        self.sample(true).await
    }

    pub async fn next_change(&mut self, previous: &ServerState) -> ServerState {
        loop {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let state = self.refresh().await;
            if state != *previous || !matches!(state, ServerState::Running { .. }) {
                return state;
            }
        }
    }

    async fn sample(&mut self, inventory: bool) -> ServerState {
        let stream = self.stream.take();
        let layout = self.control.installed_layout();
        #[cfg(all(feature = "test-support", target_os = "macos"))]
        let layout = self.fixture.clone().map_or(layout, Ok);
        let Ok(layout) = layout else {
            return ServerState::Unknown;
        };
        let result = timeout(
            Duration::from_secs(15),
            self.read(layout, stream, inventory),
        )
        .await;
        result.ok().flatten().unwrap_or(ServerState::Unknown)
    }

    async fn read(
        &mut self,
        layout: Layout,
        stream: Option<Subscription>,
        inventory: bool,
    ) -> Option<ServerState> {
        let before = selection(&layout).await?;
        if before == ObservationSelection::Switching {
            return Some(ServerState::Switching);
        }
        if !server_lease_held(&self.control.config).await.ok()? {
            if selection(&layout).await? != before
                || server_lease_held(&self.control.config).await.ok()?
            {
                return None;
            }
            return match before {
                ObservationSelection::Active { waiting: true, .. } => None,
                _ => Some(ServerState::Stopped),
            };
        }
        let ObservationSelection::Active {
            generation,
            supports_observation,
            waiting,
        } = &before
        else {
            return None;
        };
        if !supports_observation {
            return (selection(&layout).await? == before
                && server_lease_held(&self.control.config).await.ok()?)
            .then_some(ServerState::Unsupported);
        }
        let mut subscription = match stream.filter(|old| &old.generation == generation) {
            Some(stream) => stream,
            None => {
                Subscription::connect(&self.control.config, &layout, generation.clone()).await?
            }
        };
        let start = SystemTime::now();
        let snapshot = timeout(REQUEST_TIMEOUT, subscription.request(inventory))
            .await
            .ok()??;
        #[cfg(all(any(test, feature = "test-support"), target_os = "macos"))]
        if let Some((ready, wait)) = self.hold_reply.take() {
            ready.send(()).ok()?;
            wait.await.ok()?;
        }
        if !verify_server_instance(&self.control.config, snapshot.instance_id)
            .await
            .ok()?
        {
            return None;
        }
        let subscription = subscription.verified(&layout).await?;
        if selection(&layout).await? != before || start.elapsed().ok()? > REQUEST_TIMEOUT {
            return None;
        }
        self.stream = Some(subscription);
        Some(ServerState::Running {
            generation: generation.clone(),
            waiting_for_update: *waiting,
            snapshot,
        })
    }
}

async fn selection(layout: &Layout) -> Option<ObservationSelection> {
    let layout = layout.clone();
    tokio::task::spawn_blocking(move || layout.observation_selection())
        .await
        .ok()?
        .ok()
}

impl Subscription {
    async fn connect(config: &Path, layout: &Layout, generation: String) -> Option<Self> {
        let source = layout.clone();
        let image =
            tokio::task::spawn_blocking(move || InstalledPeerImage::for_observation(&source))
                .await
                .ok()?
                .ok()?;
        let (io, peer) = connect_observer(config).await.ok()?;
        Self {
            io,
            generation,
            instance: None,
            peer,
            image,
        }
        .verified(layout)
        .await
    }

    async fn verified(self, layout: &Layout) -> Option<Self> {
        let layout = layout.clone();
        tokio::task::spawn_blocking(move || {
            let image = self.image.recheck_for_observation(&layout).ok()?;
            let source = NativeExecutableSource::observe(image.executable())?;
            source
                .matches_loaded(&self.peer)
                .then_some(Self { image, ..self })
        })
        .await
        .ok()?
    }

    async fn request(&mut self, inventory: bool) -> Option<Observation> {
        self.io
            .write_u8(if inventory { INVENTORY } else { SUMMARY })
            .await
            .ok()?;
        let snapshot = receive(&mut self.io).await.ok()?;
        if snapshot.inventory.is_some() != inventory
            || snapshot
                .inventory
                .as_ref()
                .is_some_and(|status| status.instance_id != snapshot.instance_id)
            || self.instance.is_some_and(|id| id != snapshot.instance_id)
        {
            return None;
        }
        self.instance = Some(snapshot.instance_id);
        Some(snapshot)
    }
}

async fn receive(io: &mut ClientStream) -> io::Result<Observation> {
    let len = io.read_u32().await? as usize;
    if len > MAX_FRAME {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; len];
    io.read_exact(&mut bytes).await?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

#[cfg(all(test, target_os = "macos"))]
mod tests;
