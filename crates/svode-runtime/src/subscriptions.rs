//! Connection-local interests and shared project watch leases.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::AppError;
use crate::signals::{Signal, SignalScope, SignalTarget};
use crate::watcher::{WatchHost, WatchLease};

#[derive(Default)]
pub struct SignalSubscriptions {
    next_id: AtomicU64,
    clients: Mutex<HashMap<String, Arc<SignalSubscriber>>>,
}

impl SignalSubscriptions {
    /// Install an empty generation. The caller separately releases any
    /// transport resources associated with the replaced generation.
    pub fn connect(
        &self,
        executor: &tokio::runtime::Handle,
        client: &str,
        send: impl Fn(&Signal) + Send + Sync + 'static,
    ) -> (u64, Option<u64>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let subscriber = Arc::new(SignalSubscriber::new(id, send));
        let previous = self
            .clients
            .lock()
            .expect("runtime subscription mutex poisoned")
            .insert(client.to_owned(), subscriber);
        (
            id,
            previous.map(|subscriber| subscriber.disconnect(executor)),
        )
    }

    #[cfg(test)]
    pub(crate) fn connection_count(&self) -> usize {
        self.clients.lock().unwrap().len()
    }

    pub fn subscriber(&self, client: &str, id: u64) -> Option<Arc<SignalSubscriber>> {
        self.with_subscriber(client, id, Arc::clone)
    }

    /// Keep a transport action atomic with a disconnect or replacement.
    pub fn with_subscriber<T>(
        &self,
        client: &str,
        id: u64,
        action: impl FnOnce(&Arc<SignalSubscriber>) -> T,
    ) -> Option<T> {
        self.clients
            .lock()
            .expect("runtime subscription mutex poisoned")
            .get(client)
            .filter(|subscriber| subscriber.id() == id)
            .map(action)
    }

    pub fn disconnect(&self, executor: &tokio::runtime::Handle, client: &str) -> Option<u64> {
        let subscriber = self
            .clients
            .lock()
            .expect("runtime subscription mutex poisoned")
            .remove(client);
        subscriber.map(|subscriber| subscriber.disconnect(executor))
    }

    pub fn publish(&self, signal: &Signal) {
        let subscribers: Vec<_> = self
            .clients
            .lock()
            .expect("runtime subscription mutex poisoned")
            .values()
            .filter(|subscriber| subscriber.interested(signal.target()))
            .cloned()
            .collect();
        for subscriber in subscribers {
            (subscriber.send)(signal);
        }
    }
}

pub struct SignalSubscriber {
    id: u64,
    send: Box<dyn Fn(&Signal) + Send + Sync>,
    /// A passive interest receives existing signals without a watch lease.
    spaces: Mutex<HashMap<String, Option<WatchLease>>>,
    scopes: Mutex<Option<HashSet<SignalScope>>>,
    updates: Mutex<()>,
}

impl SignalSubscriber {
    fn new(id: u64, send: impl Fn(&Signal) + Send + Sync + 'static) -> Self {
        Self {
            id,
            send: Box::new(send),
            spaces: Mutex::default(),
            scopes: Mutex::new(Some(HashSet::new())),
            updates: Mutex::default(),
        }
    }

    /// Send capability-private change evidence to its issuing connection only.
    pub fn send_owned(&self, signal: &Signal) {
        if self.interested(signal.target()) {
            (self.send)(signal);
        }
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn is_connected(&self) -> bool {
        self.scopes.lock().unwrap().is_some()
    }

    /// Call on the blocking executor since the OS watcher starts synchronously.
    pub fn watch(
        &self,
        host: impl WatchHost,
        executor: tokio::runtime::Handle,
        space: String,
        watch_files: bool,
    ) -> Result<(), AppError> {
        let _update = self.updates.lock().expect("runtime watch mutex poisoned");
        self.scopes
            .lock()
            .expect("runtime signal interest mutex poisoned")
            .as_ref()
            .ok_or_else(channel_closed)?;
        let mut spaces = self.spaces.lock().expect("runtime interest mutex poisoned");
        if !watch_files {
            let previous = spaces.insert(space, None);
            drop(spaces);
            drop(previous);
            return Ok(());
        }
        if spaces
            .get(&space)
            .and_then(Option::as_ref)
            .is_some_and(WatchLease::is_active)
        {
            return Ok(());
        }

        // Install interest before starting the watcher, restoring any
        // previous passive interest on startup failure.
        let previous = spaces.insert(space.clone(), None);
        drop(spaces);
        let watched = {
            let runtime = host.project_runtime();
            let path = Path::new(&space);
            let (project, _lifecycle) = executor.block_on(runtime.observation_gate(path));
            if project.is_some_and(|project| {
                !executor.block_on(runtime.serves_observed_space(&project, path))
            }) {
                Err(AppError::SpaceNotFound(space.clone()))
            } else {
                runtime
                    .watchers()
                    .clone()
                    .watch(space.clone(), host, executor)
            }
        };
        match watched {
            Ok(lease) => {
                self.spaces
                    .lock()
                    .expect("runtime interest mutex poisoned")
                    .insert(space, Some(lease));
                Ok(())
            }
            Err(error) => {
                let mut spaces = self.spaces.lock().expect("runtime interest mutex poisoned");
                match previous {
                    Some(previous) => {
                        spaces.insert(space, previous);
                    }
                    None => {
                        spaces.remove(&space);
                    }
                }
                Err(error)
            }
        }
    }

    /// Releasing the final lease may synchronously close the OS watcher.
    pub fn unwatch(&self, space: &str) {
        let _update = self.updates.lock().expect("runtime watch mutex poisoned");
        let previous = self
            .spaces
            .lock()
            .expect("runtime interest mutex poisoned")
            .remove(space);
        drop(previous);
    }

    /// Receive signals from an existing watcher without owning the watcher.
    pub(crate) fn set_passive_file_interest(&self, space: &str, enabled: bool) {
        let mut spaces = self.spaces.lock().expect("runtime interest mutex poisoned");
        if enabled {
            spaces.entry(space.to_owned()).or_insert(None);
        } else if matches!(spaces.get(space), Some(None)) {
            spaces.remove(space);
        }
    }

    pub fn set_signal_interest(&self, scope: SignalScope, enabled: bool) -> Result<(), AppError> {
        let mut state = self
            .scopes
            .lock()
            .expect("runtime signal interest mutex poisoned");
        let scopes = state.as_mut().ok_or_else(channel_closed)?;
        if enabled {
            scopes.insert(scope);
        } else {
            scopes.remove(&scope);
        }
        Ok(())
    }

    fn interested(&self, target: SignalTarget<'_>) -> bool {
        let state = self
            .scopes
            .lock()
            .expect("runtime signal interest mutex poisoned");
        let Some(scopes) = state.as_ref() else {
            return false;
        };
        match target {
            SignalTarget::Host => scopes.contains(&SignalScope::Host) || scopes.contains(&SignalScope::ExecutionHost),
            SignalTarget::Project(project) => scopes.iter().any(|scope| {
                matches!(scope, SignalScope::Project { project: observed } if observed == project)
            }),
            SignalTarget::FileWatch(space) => self
                .spaces
                .lock()
                .expect("runtime interest mutex poisoned")
                .get(space)
                .is_some_and(|lease| lease.as_ref().is_none_or(WatchLease::is_active)),
            SignalTarget::ProjectSpace { project, space } => {
                scopes.iter().any(|scope| match scope {
                    SignalScope::Host | SignalScope::ExecutionHost => false,
                    SignalScope::Project { project: observed } => project == observed,
                    SignalScope::Space {
                        project: observed_project,
                        space: observed_space,
                    } => project == observed_project && space == observed_space,
                })
            }
        }
    }

    fn disconnect(self: Arc<Self>, executor: &tokio::runtime::Handle) -> u64 {
        self.scopes
            .lock()
            .expect("runtime signal interest mutex poisoned")
            .take();
        let id = self.id;
        executor.spawn_blocking(move || {
            let _update = self.updates.lock().expect("runtime watch mutex poisoned");
            let previous =
                std::mem::take(&mut *self.spaces.lock().expect("runtime interest mutex poisoned"));
            drop(previous);
        });
        id
    }
}

fn channel_closed() -> AppError {
    AppError::General("Runtime signal channel is closed".into())
}
