use std::collections::{HashMap, HashSet};

use svode_runtime::git::{GitTransferFrame, GitTransferOperations, GitTransferUpdate};
use svode_runtime::stream::Stream;
use tauri::Manager;

use super::{LocalRuntime, RuntimeSignals};
use crate::AppError;

#[derive(Default)]
pub(super) struct GitTransfers {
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

impl GitTransfers {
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

    pub(super) fn release_connection(&mut self, connection: u64) {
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

impl RuntimeSignals {
    pub(crate) fn publish_git_transfer(
        &self,
        projects: HashSet<String>,
        update: GitTransferUpdate,
    ) {
        self.git_transfers
            .lock()
            .expect("Git transfer mutex poisoned")
            .publish(projects, update);
    }
}

impl GitTransferOperations for LocalRuntime<'_> {
    async fn subscribe_git_transfer(&self, project_path: String) -> Result<u64, AppError> {
        let stream = self
            .stream
            .clone()
            .ok_or_else(|| AppError::General("A Git transfer channel is required".into()))?;
        let subscriber = self
            .subscriber
            .as_ref()
            .ok_or_else(|| AppError::General("Runtime signal channel is closed".into()))?;
        let signals = self.app.state::<RuntimeSignals>();
        let windows = signals
            .windows
            .lock()
            .expect("runtime subscription mutex poisoned");
        if windows
            .get(self.webview_label)
            .is_none_or(|current| current.id != subscriber.id)
        {
            return Err(AppError::General("Runtime signal channel is closed".into()));
        }
        signals
            .git_transfers
            .lock()
            .expect("Git transfer mutex poisoned")
            .subscribe(subscriber.id, project_path, stream)
    }

    async fn unsubscribe_git_transfer(&self, subscription_id: u64) -> Result<(), AppError> {
        if let Some(subscriber) = &self.subscriber {
            self.app
                .state::<RuntimeSignals>()
                .git_transfers
                .lock()
                .expect("Git transfer mutex poisoned")
                .unsubscribe(subscriber.id, subscription_id);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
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
    fn snapshots_existing_transfer_delivers_end_in_order_and_releases_connection() {
        let mut transfers = GitTransfers::default();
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
