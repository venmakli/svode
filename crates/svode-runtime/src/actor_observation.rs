use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;

use notify::{Event, RecommendedWatcher, RecursiveMode, Watcher};

use crate::error::AppError;
use svode_core::git::actor_sources::{ActorSources, StateFingerprint};
use svode_core::git::cli::GitCli;

enum Message {
    Event(notify::Result<Event>),
    Stop,
}

/// The Git state of the repository at the last state change signal.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Observed {
    State(StateFingerprint),
    Unresolved,
}

/// What a reconciliation of the observed sources found.
struct Reconciled {
    /// Every source is watched.
    healthy: bool,
    /// The repository resolved; otherwise the previous sources stay.
    resolved: bool,
}

/// A Space owns the subscription; every signal is addressed to its resolved
/// repository. `invalidate` hears changes of the Human Actors inputs,
/// `changed` changes of HEAD, refs or the index by any Git process: an
/// observed event, including a watcher error, only makes the observation
/// compare the repository state with the one of the last signal.
///
/// Dropping it stops the observation without waiting for its thread (DF-363):
/// a resolution may wait for a Git process slot held by work that itself
/// waits for the caller. The thread starts no signal after the stop and ends
/// once its current work returns.
pub(super) struct ActorObservation {
    sender: mpsc::Sender<Message>,
    stopped: Arc<AtomicBool>,
}

impl Drop for ActorObservation {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = self.sender.send(Message::Stop);
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static RUNTIME_ERROR: std::cell::Cell<Option<std::io::Error>> = const { std::cell::Cell::new(None) };
}

fn observation_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    #[cfg(test)]
    if let Some(error) = RUNTIME_ERROR.take() {
        return Err(error);
    }
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

impl ActorObservation {
    pub fn start(
        cli: GitCli,
        space: PathBuf,
        invalidate: impl Fn(&Path) + Send + 'static,
        changed: impl Fn(&Path) + Send + 'static,
    ) -> Result<Self, AppError> {
        let (sender, receiver) = mpsc::channel();
        let events = sender.clone();
        let mut watcher = notify::recommended_watcher(move |event| {
            let _ = events.send(Message::Event(event));
        })
        .map_err(|error| AppError::Watcher(error.to_string()))?;
        // This anchor survives gitfile replacement and repository initialization/recovery.
        watcher
            .watch(&space, RecursiveMode::NonRecursive)
            .map_err(|error| AppError::Watcher(error.to_string()))?;
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = stopped.clone();
        // Setup must succeed before publishing the lease. Git resolution stays
        // on the worker so it never holds up the shared watch registry.
        let runtime = observation_runtime()
            .map_err(|error| AppError::Watcher(format!("actor observation runtime: {error}")))?;
        let observe = move || {
            let live = || !stop.load(Ordering::Acquire);
            let invalidate = |repository: &Path| {
                if live() {
                    invalidate(repository);
                }
            };
            let changed = |repository: &Path| {
                if live() {
                    changed(repository);
                }
            };
            let mut sources: Option<ActorSources> = None;
            let mut watched = BTreeMap::from([(space.clone(), false)]);
            let mut reconcile =
                |watcher: &mut RecommendedWatcher, sources: &mut Option<ActorSources>| match runtime
                    .block_on(ActorSources::resolve(&cli, &space))
                {
                    Ok(next) => {
                        let changed = sources.as_ref() != Some(&next);
                        let mut healthy = true;
                        let removed: Vec<_> = watched
                            .keys()
                            .filter(|path| !path.is_dir())
                            .cloned()
                            .collect();
                        for path in removed {
                            let _ = watcher.unwatch(&path);
                            watched.remove(&path);
                        }
                        let mut desired: BTreeMap<_, _> = next.watch_paths().into_iter().collect();
                        desired.insert(space.clone(), false);
                        for (path, recursive) in &desired {
                            if watched.get(path) == Some(recursive) {
                                continue;
                            }
                            match watcher.watch(
                                path,
                                if *recursive {
                                    RecursiveMode::Recursive
                                } else {
                                    RecursiveMode::NonRecursive
                                },
                            ) {
                                Ok(()) => {
                                    watched.insert(path.clone(), *recursive);
                                }
                                Err(error) => {
                                    healthy = false;
                                    tracing::warn!("actor source observation failed: {error}");
                                    invalidate(&next.repository);
                                }
                            }
                        }
                        let obsolete: Vec<_> = watched
                            .keys()
                            .filter(|path| !desired.contains_key(*path))
                            .cloned()
                            .collect();
                        for path in obsolete {
                            let _ = watcher.unwatch(&path);
                            watched.remove(&path);
                        }
                        if changed {
                            invalidate(&next.repository);
                        }
                        *sources = Some(next);
                        Reconciled {
                            healthy,
                            resolved: true,
                        }
                    }
                    Err(error) => {
                        let stale: Vec<_> = watched
                            .keys()
                            .filter(|path| **path != space)
                            .cloned()
                            .collect();
                        for path in stale {
                            let _ = watcher.unwatch(&path);
                            watched.remove(&path);
                        }
                        if let Some(previous) = sources.as_ref() {
                            invalidate(&previous.repository);
                        }
                        tracing::warn!("actor source resolution failed: {error}");
                        Reconciled {
                            healthy: false,
                            resolved: false,
                        }
                    }
                };
            // Signal when the state differs from the one of the last signal;
            // false when it cannot be read now, to compare again later.
            let compare = |sources: &Option<ActorSources>, resolved: bool, last: &mut Observed| {
                let Some(source) = sources else {
                    return true;
                };
                let current = if resolved {
                    match source.state() {
                        Ok(state) => Observed::State(state),
                        Err(error) => {
                            tracing::warn!("repository state read failed: {error}");
                            return false;
                        }
                    }
                } else {
                    Observed::Unresolved
                };
                if current != *last {
                    *last = current;
                    changed(&source.repository);
                }
                true
            };
            if !live() {
                return;
            }
            let first = reconcile(&mut watcher, &mut sources);
            let mut healthy = first.healthy;
            let mut resolved = first.resolved;
            // The state at the start is the baseline, not a change.
            let mut last = match sources.as_ref().map(ActorSources::state) {
                Some(Ok(state)) if resolved => Observed::State(state),
                Some(Err(error)) if resolved => {
                    tracing::warn!("repository state read failed: {error}");
                    healthy = false;
                    Observed::Unresolved
                }
                _ => Observed::Unresolved,
            };
            loop {
                let message = if healthy {
                    receiver
                        .recv()
                        .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
                } else {
                    receiver.recv_timeout(Duration::from_secs(2))
                };
                let message = match message {
                    Ok(message) => message,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if !live() {
                            return;
                        }
                        let next = reconcile(&mut watcher, &mut sources);
                        resolved = next.resolved;
                        healthy = next.healthy;
                        if healthy && let Some(source) = &sources {
                            invalidate(&source.repository);
                        }
                        healthy &= compare(&sources, resolved, &mut last);
                        continue;
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => return,
                };
                let mut relevant = false;
                let mut state = false;
                let mut inspect = |message| match message {
                    Message::Stop => false,
                    Message::Event(event) => {
                        let (actors, git) = match event {
                            Err(_) => (true, true),
                            Ok(event) if matches!(event.kind, notify::EventKind::Access(_)) => {
                                (false, false)
                            }
                            Ok(event) => event.paths.iter().fold((false, false), |seen, path| {
                                let source = sources.as_ref();
                                (
                                    seen.0 || source.is_none_or(|source| source.contains(path)),
                                    seen.1
                                        || source.is_none_or(|source| source.changes_state(path)),
                                )
                            }),
                        };
                        relevant |= actors;
                        state |= git;
                        true
                    }
                };
                if !inspect(message) {
                    return;
                }
                let deadline = std::time::Instant::now() + Duration::from_millis(200);
                while let Ok(message) = receiver
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                {
                    if !inspect(message) {
                        return;
                    }
                    if std::time::Instant::now() >= deadline {
                        break;
                    }
                }
                if !live() {
                    return;
                }
                if relevant {
                    if let Some(source) = &sources {
                        invalidate(&source.repository);
                    }
                    let next = reconcile(&mut watcher, &mut sources);
                    resolved = next.resolved;
                    healthy = next.healthy;
                }
                if state || relevant {
                    healthy &= compare(&sources, resolved, &mut last);
                }
            }
        };
        std::thread::Builder::new()
            .spawn(observe)
            .map_err(|error| AppError::Watcher(format!("actor observation thread: {error}")))?;
        Ok(Self { sender, stopped })
    }
}

#[cfg(test)]
impl ActorObservation {
    /// Deliver a watcher error the way the backend reports one.
    pub(crate) fn inject_watcher_error(&self) {
        let _ = self
            .sender
            .send(Message::Event(Err(notify::Error::generic("injected"))));
    }
}
