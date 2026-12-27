use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::error::AppError;
use crate::stream::Stream;

use super::super::{GitTransferFrame, GitTransferUpdate};

/// Transfer snapshots and their ordered deltas for all clients of a runtime.
#[derive(Clone, Default)]
pub struct GitTransfers(Arc<Mutex<Transfers>>);

impl GitTransfers {
    pub fn subscribe(
        &self,
        connection: u64,
        project: String,
        stream: Stream,
    ) -> Result<u64, AppError> {
        self.state().subscribe(connection, project, stream)
    }

    /// Positioned channel adapter over the same ordered snapshot and deltas.
    /// A bounded receiver closes on overflow; the client resubscribes from
    /// a fresh atomic snapshot rather than inventing missed progress.
    pub fn open_positioned(
        &self,
        project: &std::path::Path,
    ) -> Result<crate::channel::StreamSource, svode_protocol::RuntimeError> {
        use svode_protocol::stream::PositionedItem;
        let (sender, receiver) = tokio::sync::mpsc::channel(128);
        let root = project.to_path_buf();
        let stream = Stream::new(move |encoded| {
            let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&encoded) else {
                return false;
            };
            if crate::git::channel_projection::project_paths(&root, &mut value).is_err() {
                return false;
            }
            let Some(position) = value["position"].as_u64() else {
                return false;
            };
            let item = if value["type"] == "snapshot" {
                PositionedItem::Snapshot { position, value }
            } else {
                PositionedItem::Delta { position, value }
            };
            sender.try_send(item).is_ok()
        });
        // Channel subscriptions own their exact ID, independently of the
        // embedded IPC signal connection IDs.
        let connection = u64::MAX;
        let id = self.subscribe(
            connection,
            svode_core::system_path::user_facing_path(project),
            stream,
        )?;
        let guard = ChannelSubscription {
            owner: self.clone(),
            connection,
            id,
        };
        let items =
            futures_util::stream::unfold((receiver, guard), |(mut receiver, guard)| async move {
                receiver.recv().await.map(|item| (item, (receiver, guard)))
            });
        Ok(crate::channel::StreamSource::positioned(items))
    }

    pub fn release_connection(&self, connection: u64) {
        self.state().release_connection(connection);
    }

    pub fn unsubscribe(&self, connection: u64, id: u64) {
        self.state().unsubscribe(connection, id);
    }

    pub(super) fn publish(&self, projects: HashSet<String>, update: GitTransferUpdate) {
        self.state().publish(projects, update);
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Transfers> {
        self.0.lock().unwrap_or_else(|error| error.into_inner())
    }
}

struct ChannelSubscription {
    owner: GitTransfers,
    connection: u64,
    id: u64,
}
impl Drop for ChannelSubscription {
    fn drop(&mut self) {
        self.owner.unsubscribe(self.connection, self.id);
    }
}

#[derive(Default)]
struct Transfers {
    active: HashMap<String, (HashSet<String>, GitTransferUpdate)>,
    subscriptions: HashMap<u64, Subscription>,
    next_id: u64,
}

struct Subscription {
    connection: u64,
    project: String,
    stream: Stream,
    position: u64,
}

impl Transfers {
    fn subscribe(
        &mut self,
        connection: u64,
        project: String,
        stream: Stream,
    ) -> Result<u64, AppError> {
        let items = self
            .active
            .values()
            .filter(|(projects, _)| projects.contains(&project))
            .map(|(_, update)| update.clone())
            .collect();
        if !stream.send(GitTransferFrame::Snapshot { position: 0, items }) {
            return Err(AppError::General("Git transfer channel is closed".into()));
        }
        let id = self.next_id;
        self.next_id += 1;
        self.subscriptions.insert(
            id,
            Subscription {
                connection,
                project,
                stream,
                position: 0,
            },
        );
        Ok(id)
    }

    fn release_connection(&mut self, connection: u64) {
        self.subscriptions
            .retain(|_, subscription| subscription.connection != connection);
    }

    fn unsubscribe(&mut self, connection: u64, id: u64) {
        if self
            .subscriptions
            .get(&id)
            .is_some_and(|subscription| subscription.connection == connection)
        {
            self.subscriptions.remove(&id);
        }
    }

    fn publish(&mut self, mut projects: HashSet<String>, update: GitTransferUpdate) {
        // Closing a project can remove its routing before a transfer ends.
        // Keep prior recipients until the final update, and admit new ones.
        if let Some((previous, _)) = self.active.get(&update.repository) {
            projects.extend(previous.iter().cloned());
        }
        if update.progress.is_some() {
            self.active.insert(
                update.repository.clone(),
                (projects.clone(), update.clone()),
            );
        } else {
            self.active.remove(&update.repository);
        }
        self.subscriptions.retain(|_, subscription| {
            if !projects.contains(&subscription.project) {
                return true;
            }
            subscription.position += 1;
            subscription.stream.send(GitTransferFrame::Update {
                position: subscription.position,
                update: update.clone(),
            })
        });
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use svode_core::git::transfer::{TransferDirection, TransferProgress};

    use super::*;

    fn capture() -> (Stream, Arc<Mutex<Vec<Value>>>) {
        let frames = Arc::new(Mutex::new(Vec::new()));
        let sink = frames.clone();
        let stream = Stream::new(move |frame| {
            sink.lock()
                .unwrap()
                .push(serde_json::from_str(&frame).unwrap());
            true
        });
        (stream, frames)
    }

    #[test]
    fn positioned_transfer_subscription_releases_exact_source_on_drop() {
        let transfers = GitTransfers::default();
        let project = Path::new(if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        });
        let first = transfers.open_positioned(project).unwrap();
        let second = transfers.open_positioned(project).unwrap();
        assert_eq!(transfers.state().subscriptions.len(), 2);
        drop(first);
        assert_eq!(transfers.state().subscriptions.len(), 1);
        drop(second);
        assert!(transfers.state().subscriptions.is_empty());
    }

    #[test]
    fn snapshots_existing_transfer_delivers_end_in_order_and_releases_connection() {
        let transfers = GitTransfers::default();
        let (stream, frames) = capture();
        let (other_stream, other_frames) = capture();
        let progress = |bytes| GitTransferUpdate {
            repository: "/project/notes".into(),
            progress: Some(TransferProgress {
                direction: TransferDirection::Download,
                file: 1,
                files: 1,
                path: "media/video.mov".into(),
                bytes,
                size: 100,
            }),
        };
        transfers.publish(HashSet::from(["/project".into()]), progress(10));
        let id = transfers.subscribe(1, "/project".into(), stream).unwrap();
        transfers
            .subscribe(2, "/other".into(), other_stream)
            .unwrap();
        transfers.unsubscribe(2, id);
        transfers.publish(HashSet::from(["/project".into()]), progress(20));
        transfers.publish(HashSet::from(["/project".into()]), progress(100));
        transfers.publish(
            HashSet::from(["/project/notes".into()]),
            GitTransferUpdate {
                repository: "/project/notes".into(),
                progress: None,
            },
        );
        transfers.release_connection(1);
        transfers.publish(HashSet::from(["/project".into()]), progress(10));

        let frames = frames.lock().unwrap();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames[0]["type"], "snapshot");
        assert_eq!(frames[0]["items"][0]["progress"]["bytes"], 10);
        assert_eq!(frames[1]["update"]["progress"]["bytes"], 20);
        assert_eq!(frames[2]["update"]["progress"]["bytes"], 100);
        assert_eq!(frames[3]["update"]["progress"], Value::Null);
        for (position, frame) in frames.iter().enumerate() {
            assert_eq!(frame["position"], position);
        }
        assert_eq!(
            *other_frames.lock().unwrap(),
            [json!({"type":"snapshot","position":0,"items":[]})]
        );
    }
}
