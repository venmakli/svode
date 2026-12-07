//! One ephemeral attachment registry for both embedded and byte-channel PTYs.
//! Positions cover output and writer/lifecycle transitions; only output bytes
//! are retained. The channel owns transport credit, not a terminal history.

use super::*;
use crate::channel::{PositionedItem, StreamSource};
use serde_json::json;
use tokio::sync::{broadcast, mpsc as async_mpsc};

const LIVE_QUEUE: usize = 1024;

#[derive(Clone)]
pub struct TerminalClient {
    pub connection: String,
    pub device: Uuid,
    pub name: String,
}

#[derive(Clone)]
struct Grant {
    attachment: Uuid,
    id: Uuid,
    device: Uuid,
    name: String,
    valid: Arc<AtomicBool>,
}

#[derive(Clone)]
enum Change {
    Output(String),
    Writer(Option<Grant>),
    Exit,
    Error(String),
}

#[derive(Clone)]
struct Event {
    position: u64,
    change: Change,
}

struct Viewer {
    client: TerminalClient,
    order: u64,
    local: Option<async_mpsc::UnboundedSender<Event>>,
}

pub(super) struct Attachments {
    viewers: HashMap<Uuid, Viewer>,
    writer: Option<Grant>,
    next_view: u64,
    events: broadcast::Sender<Event>,
}

impl Default for Attachments {
    fn default() -> Self {
        Self {
            viewers: Default::default(),
            writer: None,
            next_view: 0,
            events: broadcast::channel(LIVE_QUEUE).0,
        }
    }
}

impl Attachments {
    pub(super) fn never_attached(&self) -> bool {
        self.next_view == 0
    }

    fn publish(&self, position: u64, change: Change) {
        let event = Event { position, change };
        let _ = self.events.send(event.clone());
        for viewer in self.viewers.values() {
            if let Some(local) = &viewer.local {
                let _ = local.send(event.clone());
            }
        }
    }

    fn revoke(&mut self) {
        if let Some(old) = self.writer.take() {
            old.valid.store(false, Ordering::Release);
        }
    }

    fn select(&mut self, attachment: Uuid) {
        self.revoke();
        let viewer = &self.viewers[&attachment];
        self.writer = Some(Grant {
            attachment,
            id: Uuid::new_v4(),
            name: viewer.client.name.clone(),
            device: viewer.client.device,
            valid: Arc::new(AtomicBool::new(true)),
        });
    }

    fn owns(&self, attachment: Uuid, connection: &str) -> bool {
        self.viewers
            .get(&attachment)
            .is_some_and(|v| v.client.connection == connection)
    }
}

impl Drop for Attachments {
    fn drop(&mut self) {
        self.revoke();
    }
}

impl PanelEntry {
    pub(super) fn output(&mut self, data: String) {
        self.tail.push(data.clone());
        self.attachments
            .publish(self.tail.position, Change::Output(data));
    }

    fn writer_changed(&mut self) {
        self.tail.position += 1;
        self.attachments.publish(
            self.tail.position,
            Change::Writer(self.attachments.writer.clone()),
        );
    }

    pub(super) fn end(&mut self) {
        self.attachments.revoke();
        self.tail.position += 1;
        self.attachments.publish(self.tail.position, Change::Exit);
    }

    pub(super) fn error(&mut self, message: String) {
        self.tail.position += 1;
        self.attachments
            .publish(self.tail.position, Change::Error(message));
    }

    fn detach(&mut self, id: Uuid) {
        self.attachments.viewers.remove(&id);
        if let Some(writer) = self
            .attachments
            .writer
            .as_ref()
            .filter(|writer| writer.attachment == id)
        {
            let device = writer.device;
            let previous = self
                .attachments
                .viewers
                .iter()
                .filter(|(_, viewer)| viewer.client.device == device)
                .max_by_key(|(_, viewer)| viewer.order)
                .map(|(id, _)| *id);
            if let Some(previous) = previous {
                self.attachments.select(previous);
            } else {
                self.attachments.revoke();
            }
            self.writer_changed();
        }
    }

    fn snapshot(&self, attachment: Uuid, after: u64) -> PositionedItem {
        let gap = after < self.tail.evicted_through || after > self.tail.position;
        let boundary = if gap {
            self.tail.evicted_through
        } else {
            after
        };
        let chunks = self
            .tail
            .chunks
            .iter()
            .filter(|chunk| chunk.position > boundary)
            .collect::<Vec<_>>();
        let mut value = json!({
            "attachmentId": attachment,
            "writer": writer_value(self.attachments.writer.as_ref(), attachment),
            "chunks": chunks,
            "gap": gap,
            "live": self.ended.is_none(),
        });
        if let Some(error) = &self.private_exit_error {
            value["error"] = json!(error);
        }
        PositionedItem::Snapshot {
            position: self.tail.position,
            value,
        }
    }
}

fn writer_value(writer: Option<&Grant>, attachment: Uuid) -> serde_json::Value {
    match writer {
        None => serde_json::Value::Null,
        Some(writer) => json!({
            "name": writer.name,
            "grant": (writer.attachment == attachment).then_some(writer.id),
        }),
    }
}

enum Receiver {
    Local(async_mpsc::UnboundedReceiver<Event>),
    Remote(broadcast::Receiver<Event>),
}

pub struct PanelSubscription {
    panels: PanelRegistry,
    pty: String,
    id: Uuid,
    first: Option<PositionedItem>,
    position: u64,
    receiver: Receiver,
    ended: bool,
}

impl PanelSubscription {
    pub fn id(&self) -> Uuid {
        self.id
    }

    pub async fn next(&mut self) -> Option<PositionedItem> {
        if let Some(first) = self.first.take() {
            return Some(first);
        }
        if self.ended {
            return None;
        }
        let event = match &mut self.receiver {
            Receiver::Local(queue) => queue.recv().await?,
            Receiver::Remote(queue) => match queue.recv().await {
                Ok(event) => event,
                Err(broadcast::error::RecvError::Closed) => return None,
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    // Rebind the receiver and snapshot under the same lock.
                    // A slow remote renderer can recover any retained bytes,
                    // or see a gap, without a second stream or a guessed screen.
                    let panels = self.panels.lock().unwrap();
                    let Some(entry) = panels.get(&self.pty) else {
                        // An explicit close removed the registry record
                        // while this consumer was behind. Do not report a
                        // still-live, unavailable terminal.
                        self.ended = true;
                        return Some(PositionedItem::Snapshot {
                            position: self.position,
                            value: json!({
                                "attachmentId": self.id, "writer": null, "chunks": [], "gap": true, "live": false,
                            }),
                        });
                    };
                    if !entry.attachments.viewers.contains_key(&self.id) {
                        return None;
                    }
                    self.receiver = Receiver::Remote(entry.attachments.events.subscribe());
                    let snapshot = entry.snapshot(self.id, self.position);
                    self.position = entry.tail.position;
                    self.ended = entry.ended.is_some();
                    return Some(snapshot);
                }
            },
        };
        self.position = event.position;
        let value = match event.change {
            Change::Output(data) => json!({"type":"output", "data":data}),
            Change::Writer(writer) => {
                json!({"type":"writer", "writer":writer_value(writer.as_ref(), self.id)})
            }
            Change::Exit => {
                self.ended = true;
                json!({"type":"exit"})
            }
            Change::Error(message) => json!({"type":"error", "message": message}),
        };
        Some(PositionedItem::Delta {
            position: event.position,
            value,
        })
    }

    pub fn into_source(self) -> StreamSource {
        StreamSource::positioned(futures_util::stream::unfold(
            self,
            |mut subscription| async move {
                let item = subscription.next().await?;
                Some((item, subscription))
            },
        ))
    }
}

impl Drop for PanelSubscription {
    fn drop(&mut self) {
        if let Some(entry) = self.panels.lock().unwrap().get_mut(&self.pty) {
            entry.detach(self.id);
        }
    }
}

impl TerminalManager {
    pub(crate) fn attach_panel(
        &self,
        project: &TerminalProject,
        pty_id: &str,
        client: TerminalClient,
        after: u64,
        local: bool,
    ) -> Result<PanelSubscription, AppError> {
        self.attach_origin(
            &TerminalOrigin::Project(project.clone()),
            pty_id,
            client,
            after,
            local,
        )
    }

    pub(super) fn attach_origin(
        &self,
        origin: &TerminalOrigin,
        pty_id: &str,
        client: TerminalClient,
        after: u64,
        local: bool,
    ) -> Result<PanelSubscription, AppError> {
        let mut panels = self.panels.lock().unwrap();
        let entry = panels
            .get_mut(pty_id)
            .filter(|entry| &entry.owner.origin == origin)
            .ok_or_else(|| session_not_found(pty_id))?;
        let id = Uuid::new_v4();
        let (sender, receiver) = if local {
            // Preserve the live native renderer's history: the embedded
            // delivery queue is ephemeral, not bounded by the detached tail.
            let (sender, receiver) = async_mpsc::unbounded_channel();
            (Some(sender), Receiver::Local(receiver))
        } else {
            (None, Receiver::Remote(entry.attachments.events.subscribe()))
        };
        let device = client.device;
        entry.attachments.next_view += 1;
        entry.attachments.viewers.insert(
            id,
            Viewer {
                client,
                order: entry.attachments.next_view,
                local: sender,
            },
        );
        if entry.ended.is_none()
            && entry
                .attachments
                .writer
                .as_ref()
                .is_none_or(|writer| writer.device == device)
        {
            // Same device: newest view wins. Another device must explicitly take over.
            entry.attachments.select(id);
            entry.writer_changed();
        }
        // Drop the just-emitted writer event from the new view's queue;
        // it already belongs to the atomic snapshot.
        let receiver = match receiver {
            Receiver::Local(mut receiver) => {
                while receiver.try_recv().is_ok() {}
                Receiver::Local(receiver)
            }
            Receiver::Remote(_) => Receiver::Remote(entry.attachments.events.subscribe()),
        };
        Ok(PanelSubscription {
            panels: self.panels.clone(),
            pty: pty_id.into(),
            id,
            first: Some(entry.snapshot(id, after)),
            position: entry.tail.position,
            receiver,
            ended: entry.ended.is_some(),
        })
    }

    pub fn detach_client(&self, connection: &str) {
        let mut panels = self.panels.lock().unwrap();
        for entry in panels.values_mut() {
            let ids = entry
                .attachments
                .viewers
                .iter()
                .filter_map(|(id, viewer)| (viewer.client.connection == connection).then_some(*id))
                .collect::<Vec<_>>();
            let writer = entry
                .attachments
                .writer
                .as_ref()
                .map(|writer| writer.attachment);
            for id in ids.iter().filter(|id| Some(**id) != writer) {
                entry.detach(*id);
            }
            if let Some(writer) = writer.filter(|id| ids.contains(id)) {
                entry.detach(writer);
            }
        }
    }

    pub(crate) fn detach_panel(&self, project: &TerminalProject, connection: &str, id: Uuid) {
        let mut panels = self.panels.lock().unwrap();
        for entry in panels
            .values_mut()
            .filter(|entry| entry.owner.origin.project() == Some(project))
        {
            if entry.attachments.owns(id, connection) {
                entry.detach(id);
            }
        }
    }

    pub(crate) fn takeover_panel(
        &self,
        project: &TerminalProject,
        pty_id: &str,
        connection: &str,
        id: Uuid,
    ) -> Result<(), AppError> {
        let mut panels = self.panels.lock().unwrap();
        let entry = panels
            .get_mut(pty_id)
            .filter(|entry| entry.owner.origin.project() == Some(project) && entry.ended.is_none())
            .ok_or_else(|| session_not_found(pty_id))?;
        if !entry.attachments.owns(id, connection) {
            return Err(writer_refused());
        }
        entry.attachments.select(id);
        entry.writer_changed();
        Ok(())
    }

    pub(super) fn grant(
        &self,
        origin: &TerminalOrigin,
        pty_id: &str,
        connection: &str,
        id: Uuid,
    ) -> Result<Arc<AtomicBool>, AppError> {
        let panels = self.panels.lock().unwrap();
        let entry = panels
            .get(pty_id)
            .filter(|entry| &entry.owner.origin == origin && entry.ended.is_none())
            .ok_or_else(|| session_not_found(pty_id))?;
        let grant = entry
            .attachments
            .writer
            .as_ref()
            .filter(|grant| grant.id == id && entry.attachments.owns(grant.attachment, connection))
            .ok_or_else(writer_refused)?;
        Ok(grant.valid.clone())
    }

    pub(crate) fn panel_write(
        &self,
        project: &TerminalProject,
        pty_id: &str,
        connection: &str,
        grant: Uuid,
        data: String,
    ) -> Result<impl Future<Output = Result<(), AppError>> + Send + use<>, AppError> {
        self.write_attached(
            &TerminalOrigin::Project(project.clone()),
            pty_id,
            connection,
            grant,
            data,
        )
    }

    pub(super) fn write_attached(
        &self,
        origin: &TerminalOrigin,
        pty_id: &str,
        connection: &str,
        grant: Uuid,
        data: String,
    ) -> Result<impl Future<Output = Result<(), AppError>> + Send + use<>, AppError> {
        let fence = self.grant(origin, pty_id, connection, grant)?;
        let (done, written) = tokio::sync::oneshot::channel();
        self.queue_write_fenced(pty_id, data, Some(fence), move |result| {
            let _ = done.send(result);
        })?;
        let pty_id = pty_id.to_owned();
        Ok(async move {
            written
                .await
                .unwrap_or_else(|_| Err(session_not_found(&pty_id)))
        })
    }

    pub(crate) fn panel_resize(
        &self,
        project: &TerminalProject,
        pty_id: &str,
        connection: &str,
        grant: Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<(), AppError> {
        self.resize_attached(
            &TerminalOrigin::Project(project.clone()),
            pty_id,
            connection,
            grant,
            cols,
            rows,
        )
    }

    pub(super) fn resize_attached(
        &self,
        origin: &TerminalOrigin,
        pty_id: &str,
        connection: &str,
        grant: Uuid,
        cols: u16,
        rows: u16,
    ) -> Result<(), AppError> {
        // Same lock ordering as list/reader finish. Writer selection cannot
        // change between grant verification and resize.
        let mut sessions = self.sessions.lock().unwrap();
        let panels = self.panels.lock().unwrap();
        let entry = panels
            .get(pty_id)
            .filter(|entry| &entry.owner.origin == origin)
            .ok_or_else(|| session_not_found(pty_id))?;
        if !entry.attachments.writer.as_ref().is_some_and(|writer| {
            writer.id == grant && entry.attachments.owns(writer.attachment, connection)
        }) {
            return Err(writer_refused());
        }
        let process = sessions
            .get_mut(pty_id)
            .ok_or_else(|| session_not_found(pty_id))?;
        let size = pty_size(cols, rows);
        process
            .master
            .as_mut()
            .ok_or_else(|| session_not_found(pty_id))?
            .resize(size)
            .map_err(|e| AppError::General(format!("Failed to resize terminal: {e}")))?;
        process.session.cols = size.cols;
        process.session.rows = size.rows;
        Ok(())
    }
}

pub(super) fn writer_refused() -> AppError {
    AppError::General("Terminal input is controlled by another attachment".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (TerminalManager, TerminalProject) {
        let manager = TerminalManager::new(WriterRegistry::default());
        let project = TerminalProject {
            config: PathBuf::new(),
            root: PathBuf::from("/fixture"),
            address: ProjectAddress {
                machine_id: Uuid::new_v4(),
                project_id: "test".into(),
            },
            instance_id: Uuid::new_v4(),
        };
        manager.panels.lock().unwrap().insert(
            "pty".into(),
            PanelEntry {
                owner: PanelOwner {
                    origin: TerminalOrigin::Project(project.clone()),
                    name: "test".into(),
                    space_id: None,
                    kind: TerminalViewKind::Panel,
                    attempt_id: None,
                },
                created_at: String::new(),
                tail: Default::default(),
                attachments: Default::default(),
                ended: None,
                private_exit_error: None,
            },
        );
        (manager, project)
    }

    fn client(name: &str) -> TerminalClient {
        TerminalClient {
            connection: name.into(),
            device: Uuid::new_v4(),
            name: name.into(),
        }
    }

    async fn snapshot(subscription: &mut PanelSubscription) -> serde_json::Value {
        match subscription.next().await.unwrap() {
            PositionedItem::Snapshot { value, .. } => value,
            _ => panic!("expected snapshot"),
        }
    }

    async fn writer(subscription: &mut PanelSubscription) -> serde_json::Value {
        match subscription.next().await.unwrap() {
            PositionedItem::Delta { value, .. } if value["type"] == "writer" => {
                value["writer"].clone()
            }
            _ => panic!("expected writer change"),
        }
    }

    fn grant(value: &serde_json::Value) -> Uuid {
        serde_json::from_value(value["grant"].clone()).unwrap()
    }

    #[tokio::test]
    async fn takeover_fences_old_generation_and_same_device_uses_latest_view() {
        let (manager, project) = fixture();
        let a = client("A");
        let b = client("B");
        let mut first = manager
            .attach_panel(&project, "pty", a.clone(), 0, true)
            .unwrap();
        let old = grant(&snapshot(&mut first).await["writer"]);
        let fence = manager
            .grant(
                &TerminalOrigin::Project(project.clone()),
                "pty",
                &a.connection,
                old,
            )
            .unwrap();
        let mut second = manager
            .attach_panel(&project, "pty", b.clone(), 0, false)
            .unwrap();
        let readonly = snapshot(&mut second).await;
        assert_eq!(readonly["writer"], json!({"name":"A","grant":null}));
        assert!(
            manager
                .grant(
                    &TerminalOrigin::Project(project.clone()),
                    "pty",
                    &b.connection,
                    old
                )
                .is_err()
        );
        assert!(
            manager
                .takeover_panel(&project, "pty", &a.connection, second.id())
                .is_err()
        );
        manager
            .takeover_panel(&project, "pty", &b.connection, second.id())
            .unwrap();
        assert_eq!(writer(&mut first).await, json!({"name":"B","grant":null}));
        let new = grant(&writer(&mut second).await);
        assert!(!fence.load(Ordering::Acquire));
        assert!(
            manager
                .grant(
                    &TerminalOrigin::Project(project.clone()),
                    "pty",
                    &a.connection,
                    old
                )
                .is_err()
        );
        // A write queued before a grant was revoked cannot reach the PTY
        // when dequeued after takeover.
        let mut output = Vec::new();
        assert!(
            write_input(
                &mut output,
                b"late",
                None,
                &AtomicBool::new(true),
                Some(&fence)
            )
            .is_err()
        );
        assert!(output.is_empty());

        let mut full = manager
            .attach_panel(&project, "pty", b.clone(), 0, false)
            .unwrap();
        let full_grant = grant(&snapshot(&mut full).await["writer"]);
        assert_ne!(full_grant, new);
        assert_eq!(writer(&mut second).await, json!({"name":"B","grant":null}));
        drop(full);
        let restored = grant(&writer(&mut second).await);
        assert_ne!(restored, new);
        assert_ne!(restored, full_grant);
        assert!(
            manager
                .grant(
                    &TerminalOrigin::Project(project.clone()),
                    "pty",
                    &b.connection,
                    new
                )
                .is_err()
        );

        manager.detach_client(&b.connection);
        assert!(
            manager
                .grant(
                    &TerminalOrigin::Project(project.clone()),
                    "pty",
                    &b.connection,
                    restored
                )
                .is_err()
        );
        // Explicit control can be obtained by the remaining device.
        manager
            .takeover_panel(&project, "pty", &a.connection, first.id())
            .unwrap();
        assert!(
            manager
                .grant(
                    &TerminalOrigin::Project(project.clone()),
                    "pty",
                    &a.connection,
                    old
                )
                .is_err()
        );
    }

    #[tokio::test]
    async fn bounded_recovery_does_not_limit_attached_local_output() {
        let (manager, project) = fixture();
        let mut local = manager
            .attach_panel(&project, "pty", client("local"), 0, true)
            .unwrap();
        let _ = snapshot(&mut local).await;
        let mut remote = manager
            .attach_panel(&project, "pty", client("remote"), 0, false)
            .unwrap();
        let _ = snapshot(&mut remote).await;
        let data = "x".repeat(8192);
        for _ in 0..LIVE_QUEUE + 1 {
            manager
                .panels
                .lock()
                .unwrap()
                .get_mut("pty")
                .unwrap()
                .output(data.clone());
        }
        // Remote receiver lag triggers an atomic retained-range recovery.
        let recovered = snapshot(&mut remote).await;
        assert_eq!(recovered["gap"], true);
        assert_eq!(recovered["chunks"].as_array().unwrap().len(), 256);
        let mut output_bytes = 0;
        for _ in 0..LIVE_QUEUE + 1 {
            match local.next().await.unwrap() {
                PositionedItem::Delta { value, .. } => {
                    output_bytes += value["data"].as_str().unwrap().len()
                }
                _ => panic!("embedded attachment lost output"),
            }
        }
        assert_eq!(output_bytes, data.len() * (LIVE_QUEUE + 1));
        manager
            .panels
            .lock()
            .unwrap()
            .get_mut("pty")
            .unwrap()
            .output("next".into());
        match remote.next().await.unwrap() {
            PositionedItem::Delta { value, .. } => {
                assert_eq!(value, json!({"type":"output","data":"next"}))
            }
            _ => panic!("recovery did not lead into live output"),
        }
        let resume = remote.position;
        drop(remote);
        manager
            .panels
            .lock()
            .unwrap()
            .get_mut("pty")
            .unwrap()
            .output("missed".into());
        let mut returned = manager
            .attach_panel(&project, "pty", client("returned"), resume, false)
            .unwrap();
        let replay = snapshot(&mut returned).await;
        assert_eq!(replay["gap"], false);
        assert_eq!(replay["chunks"].as_array().unwrap().len(), 1);
        assert_eq!(replay["chunks"][0]["data"], "missed");
    }
}
