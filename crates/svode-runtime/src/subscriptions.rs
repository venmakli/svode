//! Connection-local interests and shared project watch leases.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::Notify;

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
        _executor: &tokio::runtime::Handle,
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
        (id, previous.map(|subscriber| subscriber.disconnect()))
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

    pub fn disconnect(&self, _executor: &tokio::runtime::Handle, client: &str) -> Option<u64> {
        let subscriber = self
            .clients
            .lock()
            .expect("runtime subscription mutex poisoned")
            .remove(client);
        subscriber.map(|subscriber| subscriber.disconnect())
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
        #[cfg(windows)]
        if std::env::var_os("SVODE_DF423_TRACE").is_some() {
            let item = match signal {
                Signal::Actors(crate::signals::ActorSignal::CatalogInvalidated {
                    project_path,
                    ..
                }) => Some(("actors:invalidated", project_path)),
                Signal::Git(crate::git::GitSignal::Committed { space_path, .. }) => {
                    Some(("git:committed", space_path))
                }
                _ => None,
            };
            if let Some((name, path)) = item
                && Path::new(path).ends_with("A")
            {
                eprintln!(
                    "DF423F publish {name} target={path:?} subscribers={}",
                    subscribers.len()
                );
            }
        }
        for subscriber in subscribers {
            (subscriber.send)(signal);
        }
    }
}

enum FileInterest {
    Passive,
    Starting(WatchRequest),
    Active(WatchLease),
}

struct WatchRequest {
    cancelled: Arc<Notify>,
    restore: bool,
}

impl Drop for WatchRequest {
    fn drop(&mut self) {
        self.cancelled.notify_one();
    }
}

pub struct SignalSubscriber {
    id: u64,
    send: Box<dyn Fn(&Signal) + Send + Sync>,
    /// A passive interest receives existing signals without a watch lease.
    spaces: Mutex<HashMap<String, FileInterest>>,
    scopes: Mutex<Option<HashSet<SignalScope>>>,
}

impl SignalSubscriber {
    fn new(id: u64, send: impl Fn(&Signal) + Send + Sync + 'static) -> Self {
        Self {
            id,
            send: Box::new(send),
            spaces: Mutex::default(),
            scopes: Mutex::new(Some(HashSet::new())),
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
        self.scopes
            .lock()
            .expect("runtime signal interest mutex poisoned")
            .is_some()
    }

    /// Call on the blocking executor since the OS watcher starts synchronously.
    pub fn watch(
        &self,
        host: impl WatchHost,
        executor: tokio::runtime::Handle,
        space: String,
        watch_files: bool,
    ) -> Result<(), AppError> {
        let connected = self
            .scopes
            .lock()
            .expect("runtime signal interest mutex poisoned");
        connected.as_ref().ok_or_else(channel_closed)?;
        let mut spaces = self.spaces.lock().expect("runtime interest mutex poisoned");
        drop(connected);
        if !watch_files {
            let previous = spaces.insert(space, FileInterest::Passive);
            drop(spaces);
            drop(previous);
            return Ok(());
        }
        if matches!(spaces.get(&space), Some(FileInterest::Active(lease)) if lease.is_active()) {
            return Ok(());
        }

        // Receive signals during setup and carry a passive fallback across retries.
        let cancelled = Arc::new(Notify::new());
        let restore = matches!(
            spaces.get(&space),
            Some(
                FileInterest::Passive | FileInterest::Starting(WatchRequest { restore: true, .. })
            )
        );
        let previous = spaces.insert(
            space.clone(),
            FileInterest::Starting(WatchRequest {
                cancelled: cancelled.clone(),
                restore,
            }),
        );
        drop(spaces);
        drop(previous);

        let runtime = host.project_runtime();
        let path = Path::new(&space);
        let admission = async {
            let (project, lifecycle) = runtime.observation_gate(path).await;
            if let Some(project) = project
                && !runtime.serves_observed_space(&project, path).await
            {
                return Err(AppError::SpaceNotFound(space.clone()));
            }
            Ok(lifecycle)
        };
        let admitted = executor.block_on(async {
            tokio::select! {
                biased;
                _ = cancelled.notified() => None,
                result = admission => Some(result),
            }
        });
        let Some(admitted) = admitted else {
            return Ok(());
        };
        let watchers = runtime.watchers().clone();
        let watched = admitted.and_then(|_lifecycle| watchers.watch(space.clone(), host, executor));
        self.finish_watch(space, cancelled, watched)
    }

    fn finish_watch(
        &self,
        space: String,
        cancelled: Arc<Notify>,
        watched: Result<WatchLease, AppError>,
    ) -> Result<(), AppError> {
        let mut spaces = self.spaces.lock().expect("runtime interest mutex poisoned");
        // OS setup can finish after a replacement. Drop its result outside the
        // mutex, leaving the current interest and its lease untouched.
        if !matches!(spaces.get(&space), Some(FileInterest::Starting(request)) if Arc::ptr_eq(&request.cancelled, &cancelled))
        {
            drop(spaces);
            return Ok(());
        }
        match watched {
            Ok(lease) => {
                spaces.insert(space, FileInterest::Active(lease));
                Ok(())
            }
            Err(error) => {
                if matches!(
                    spaces.remove(&space),
                    Some(FileInterest::Starting(WatchRequest { restore: true, .. }))
                ) {
                    spaces.insert(space, FileInterest::Passive);
                }
                Err(error)
            }
        }
    }

    /// Releasing the final lease may synchronously close the OS watcher.
    pub fn unwatch(&self, space: &str) {
        let previous = self
            .spaces
            .lock()
            .expect("runtime interest mutex poisoned")
            .remove(space);
        drop(previous);
    }

    /// Receive signals from an existing watcher without owning the watcher.
    pub(crate) fn set_passive_file_interest(&self, space: &str, enabled: bool) {
        let connected = self
            .scopes
            .lock()
            .expect("runtime signal interest mutex poisoned");
        if connected.is_none() {
            return;
        }
        let mut spaces = self.spaces.lock().expect("runtime interest mutex poisoned");
        if matches!(spaces.get(space), Some(FileInterest::Active(_))) {
            return;
        }
        if enabled {
            spaces.insert(space.to_owned(), FileInterest::Passive);
        } else {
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
            #[cfg(windows)]
            if std::env::var_os("SVODE_DF423_TRACE").is_some() {
                match &scope {
                    SignalScope::Project { project } if Path::new(project).ends_with("A") => {
                        eprintln!("DF423F interest Project={project:?}")
                    }
                    SignalScope::Space { space, .. } if Path::new(space).ends_with("A") => {
                        eprintln!("DF423F interest Space={space:?}")
                    }
                    _ => {}
                }
            }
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
                .is_some_and(|interest| match interest {
                    FileInterest::Active(lease) => lease.is_active(),
                    FileInterest::Passive | FileInterest::Starting(_) => true,
                }),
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

    fn disconnect(&self) -> u64 {
        self.scopes
            .lock()
            .expect("runtime signal interest mutex poisoned")
            .take();
        let previous =
            std::mem::take(&mut *self.spaces.lock().expect("runtime interest mutex poisoned"));
        drop(previous);
        self.id
    }
}

fn channel_closed() -> AppError {
    AppError::General("Runtime signal channel is closed".into())
}
