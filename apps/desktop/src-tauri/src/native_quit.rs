//! Process-side normal Quit admission for the prepared client placement.
//! Window tokens are presentation evidence only; drafts and save decisions
//! remain in each exact renderer and no server work is stopped here.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, EventTarget, Manager, Window};

use crate::AppError;

#[cfg(target_os = "macos")]
mod macos;

pub(crate) const MENU_QUIT: &str = "app:quit";
const BEGIN: &str = "app-windows:quit-guard";
const END: &str = "app-windows:quit-guard-ended";
// A living renderer can wait in its existing save/decision dialog as long as
// needed. Missing heartbeats cancel the entire attempt, never approve it.
const HEARTBEAT_DEADLINE: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Ticket {
    attempt: u64,
    registration: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Participant {
    ticket: Ticket,
    started: Option<Instant>,
    ready: bool,
    waiting: bool,
}

#[derive(Debug)]
struct Attempt {
    id: u64,
    windows: BTreeMap<String, Participant>,
    order: Vec<String>,
    bindings: BTreeMap<String, Option<String>>,
}

#[derive(Default, Debug)]
struct State {
    registrations: BTreeMap<String, String>,
    next: u64,
    attempt: Option<Attempt>,
    topology_changes: usize,
    closing: BTreeSet<String>,
    // A queued app.exit may arrive after a reload/cancellation. It cannot
    // become a new ordinary exit request or consume an unrelated approval.
    requested_exit: Option<u64>,
    exited: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    None,
    Begin(String, Ticket),
    Cancel(Vec<(String, Ticket)>),
    Commit(u64),
}

impl State {
    fn cancel(&mut self) -> Action {
        self.attempt.take().map_or(Action::None, |attempt| {
            Action::Cancel(
                attempt
                    .windows
                    .into_iter()
                    .filter(|(_, participant)| participant.started.is_some())
                    .map(|(label, participant)| (label, participant.ticket))
                    .collect(),
            )
        })
    }

    fn register(&mut self, label: &str, registration: String) -> Action {
        if self.exited {
            return Action::None;
        }
        if self.registrations.get(label) == Some(&registration) {
            return Action::None;
        }
        self.registrations.insert(label.into(), registration);
        self.cancel()
    }

    fn invalidate(&mut self, label: &str) -> Action {
        self.registrations.remove(label);
        self.closing.remove(label);
        if self.exited {
            return Action::None;
        }
        self.cancel()
    }

    fn begin(
        &mut self,
        labels: Vec<String>,
        bindings: BTreeMap<String, Option<String>>,
        now: Instant,
    ) -> Action {
        if self.exited
            || self.attempt.is_some()
            || self.requested_exit.is_some()
            || self.topology_changes != 0
            || !self.closing.is_empty()
        {
            return Action::None;
        }
        let Some(registrations) = labels
            .iter()
            .map(|label| {
                self.registrations
                    .get(label)
                    .map(|id| (label.clone(), id.clone()))
            })
            .collect::<Option<Vec<_>>>()
        else {
            // A loading/unregistered window cannot be treated as clean.
            tracing::warn!("Quit deferred: a window draft guard has not registered");
            return Action::None;
        };
        self.next += 1;
        self.attempt = Some(Attempt {
            id: self.next,
            order: labels,
            bindings,
            windows: registrations
                .into_iter()
                .map(|(label, registration)| {
                    (
                        label,
                        Participant {
                            ticket: Ticket {
                                attempt: self.next,
                                registration,
                            },
                            started: None,
                            ready: false,
                            waiting: false,
                        },
                    )
                })
                .collect(),
        });
        self.next_window(now)
    }

    fn next_window(&mut self, now: Instant) -> Action {
        let attempt = self.attempt.as_mut().expect("active quit");
        for label in &attempt.order {
            let participant = attempt.windows.get_mut(label).expect("captured window");
            if !participant.ready {
                if participant.started.is_some() {
                    return Action::None;
                }
                participant.started = Some(now);
                return Action::Begin(label.clone(), participant.ticket.clone());
            }
        }
        Action::Commit(attempt.id)
    }

    fn live(&self, label: &str, ticket: &Ticket, now: Instant) -> bool {
        self.attempt.as_ref().is_some_and(|attempt| {
            attempt.windows.get(label).is_some_and(|participant| {
                participant.ticket == *ticket
                    && participant.started.is_some_and(|seen| {
                        now.saturating_duration_since(seen) < HEARTBEAT_DEADLINE
                    })
                    && self.registrations.get(label) == Some(&ticket.registration)
            })
        })
    }

    fn timed_out(&self, now: Instant) -> bool {
        self.attempt.as_ref().is_some_and(|attempt| {
            attempt.windows.values().any(|participant| {
                participant
                    .started
                    .is_some_and(|seen| now.saturating_duration_since(seen) >= HEARTBEAT_DEADLINE)
            })
        })
    }

    fn acknowledge(&mut self, label: &str, ticket: &Ticket, ready: bool, now: Instant) -> Action {
        if self.timed_out(now) {
            return self.cancel();
        }
        if !self.live(label, ticket, now) {
            return Action::None;
        }
        let participant = self
            .attempt
            .as_mut()
            .unwrap()
            .windows
            .get_mut(label)
            .unwrap();
        if !ready {
            return self.cancel();
        }
        // Only the first acknowledgement changes the barrier. A repeated
        // response cannot issue another commit or another window request.
        if participant.ready {
            return Action::None;
        }
        participant.ready = true;
        participant.started = Some(now);
        self.next_window(now)
    }

    fn heartbeat(
        &mut self,
        label: &str,
        ticket: &Ticket,
        waiting: bool,
        now: Instant,
    ) -> (bool, bool, Action) {
        if self.timed_out(now) {
            return (false, false, self.cancel());
        }
        if !self.live(label, ticket, now) {
            return (false, false, Action::None);
        }
        let participant = self
            .attempt
            .as_mut()
            .unwrap()
            .windows
            .get_mut(label)
            .unwrap();
        participant.started = Some(now);
        let focus = waiting && !participant.waiting && !participant.ready;
        participant.waiting = waiting;
        (true, focus, Action::None)
    }

    fn can_commit(
        &self,
        attempt_id: u64,
        bindings: &BTreeMap<String, Option<String>>,
        now: Instant,
    ) -> bool {
        !self.exited
            && self.topology_changes == 0
            && self.closing.is_empty()
            && self.attempt.as_ref().is_some_and(|attempt| {
                attempt.id == attempt_id
                    && attempt.bindings == *bindings
                    && attempt.windows.len() == bindings.len()
                    && attempt.windows.iter().all(|(label, participant)| {
                        participant.ready
                            && bindings.contains_key(label)
                            && self.live(label, &participant.ticket, now)
                    })
            })
    }

    fn queue_commit(
        &mut self,
        id: u64,
        bindings: &BTreeMap<String, Option<String>>,
        now: Instant,
    ) -> bool {
        if self.requested_exit.is_some() || !self.can_commit(id, bindings, now) {
            return false;
        }
        self.requested_exit = Some(id);
        true
    }

    /// Consume the permission only at Tauri's cancellable exit event,
    /// rechecking the exact membership and live, sealed renderer tickets.
    fn exit_request(
        &mut self,
        code: Option<i32>,
        bindings: &BTreeMap<String, Option<String>>,
        now: Instant,
    ) -> ExitRequest {
        if self.exited {
            return ExitRequest::Prevent;
        }
        if code == Some(0)
            && let Some(id) = self.requested_exit.take()
        {
            if self.can_commit(id, bindings, now) {
                self.exited = true;
                self.attempt = None;
                return ExitRequest::Allow;
            }
            return ExitRequest::Cancel(self.cancel());
        }
        if self.requested_exit.is_some() {
            return ExitRequest::Prevent;
        }
        ExitRequest::Begin
    }
}

enum ExitRequest {
    Allow,
    Prevent,
    Begin,
    Cancel(Action),
}

#[derive(Default)]
pub(crate) struct QuitCoordinator {
    state: Arc<Mutex<State>>,
}

pub(crate) fn enabled(app: &AppHandle) -> bool {
    app.try_state::<crate::runtime::remote::RemoteRoutes>()
        .is_some_and(|routes| routes.is_client_only())
}

fn state(app: &AppHandle) -> Arc<Mutex<State>> {
    app.state::<QuitCoordinator>().state.clone()
}

fn bindings(app: &AppHandle) -> BTreeMap<String, Option<String>> {
    let labels = app.webview_windows().into_keys().collect();
    app.state::<crate::app_windows::AppWindowState>()
        .quit_binding_snapshot(&labels)
}

/// Fence admission of native membership/retarget effects, including changes
/// already admitted before Quit. This is an app lifecycle lease, not a lock
/// on project data or a server runtime hold.
pub(crate) struct TopologyChange(Arc<Mutex<State>>);

impl Drop for TopologyChange {
    fn drop(&mut self) {
        self.0.lock().unwrap().topology_changes -= 1;
    }
}

pub(crate) fn topology_change(app: &AppHandle) -> Result<Option<TopologyChange>, AppError> {
    if !enabled(app) {
        return Ok(None);
    }
    let state = state(app);
    {
        let mut inner = state.lock().unwrap();
        if inner.attempt.is_some() || inner.exited || inner.requested_exit.is_some() {
            return Err(AppError::General("A window Quit guard is active".into()));
        }
        inner.topology_changes += 1;
    }
    Ok(Some(TopologyChange(state)))
}

pub(crate) fn begin_close(app: &AppHandle, label: &str) -> bool {
    let state = state(app);
    let mut inner = state.lock().unwrap();
    if inner.attempt.is_some() || inner.exited || inner.requested_exit.is_some() {
        return false;
    }
    inner.closing.insert(label.into());
    true
}

pub(crate) fn cancel_close(app: &AppHandle, label: &str) {
    if enabled(app) {
        state(app).lock().unwrap().closing.remove(label);
    }
}

pub(crate) fn invalidate_window(app: &AppHandle, label: &str) {
    if enabled(app) {
        let action = state(app).lock().unwrap().invalidate(label);
        dispatch(app, action);
    }
}

pub(crate) fn install(app: &AppHandle) -> Result<(), AppError> {
    if !enabled(app) {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        let app = app.clone();
        macos::install(move || {
            // AppKit is in a native termination callback. Return Cancel
            // first; queue our coordinator outside that callback/run-loop.
            let handle = app.clone();
            tauri::async_runtime::spawn(async move {
                let queued = handle.clone();
                if let Err(error) = handle.run_on_main_thread(move || request(&queued)) {
                    tracing::error!(%error, "could not queue guarded native Quit");
                }
            });
        })
        .map_err(AppError::General)?;
    }
    Ok(())
}

pub(crate) fn request(app: &AppHandle) {
    if !enabled(app) {
        return;
    }
    let snapshot = bindings(app);
    let mut windows: Vec<_> = snapshot.keys().cloned().collect();
    if let Some(focused) = app
        .state::<crate::app_windows::AppWindowState>()
        .last_focused_window()
    {
        windows.sort_by_key(|label| label != &focused);
    }
    let (action, id) = {
        let state = state(app);
        let mut inner = state.lock().unwrap();
        let previously_active = inner.attempt.is_some();
        let action = inner.begin(windows, snapshot, Instant::now());
        let id = (!previously_active)
            .then(|| inner.attempt.as_ref().map(|attempt| attempt.id))
            .flatten();
        (action, id)
    };
    if let Some(id) = id {
        let handle = app.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let action = {
                    let state = state(&handle);
                    let mut inner = state.lock().unwrap();
                    if inner
                        .attempt
                        .as_ref()
                        .is_none_or(|attempt| attempt.id != id)
                    {
                        return;
                    }
                    if inner.timed_out(Instant::now()) {
                        inner.cancel()
                    } else {
                        Action::None
                    }
                };
                if !matches!(action, Action::None) {
                    dispatch(&handle, action);
                    return;
                }
            }
        });
    }
    dispatch(app, action);
}

fn dispatch(app: &AppHandle, action: Action) {
    match action {
        Action::None => {}
        Action::Begin(label, ticket) => {
            if let Err(error) = app.emit_to(EventTarget::window(&label), BEGIN, &ticket) {
                tracing::warn!(%error, "failed to ask Quit draft guard");
                let action =
                    state(app)
                        .lock()
                        .unwrap()
                        .acknowledge(&label, &ticket, false, Instant::now());
                dispatch(app, action);
            }
        }
        Action::Cancel(tickets) => {
            for (label, ticket) in tickets {
                // The renderer also polls status while held, so a lost
                // cancellation notification cannot leave a permanent freeze.
                if let Err(error) = app.emit_to(EventTarget::window(label), END, ticket) {
                    tracing::warn!(%error, "failed to notify cancelled Quit guard");
                }
            }
        }
        Action::Commit(id) => {
            let handle = app.clone();
            if let Err(error) = app.run_on_main_thread(move || {
                let membership = bindings(&handle);
                let queued =
                    state(&handle)
                        .lock()
                        .unwrap()
                        .queue_commit(id, &membership, Instant::now());
                if queued {
                    handle.exit(0);
                } else {
                    let action = cancel_if_current(&handle, id);
                    dispatch(&handle, action);
                }
            }) {
                tracing::warn!(%error, "could not queue guarded Quit commit");
                let action = cancel_if_current(app, id);
                dispatch(app, action);
            }
        }
    }
}

fn cancel_if_current(app: &AppHandle, id: u64) -> Action {
    let state = state(app);
    let mut inner = state.lock().unwrap();
    if inner
        .attempt
        .as_ref()
        .is_some_and(|attempt| attempt.id == id)
    {
        inner.cancel()
    } else {
        Action::None
    }
}

pub(crate) fn on_exit_requested(app: &AppHandle, api: &tauri::ExitRequestApi, code: Option<i32>) {
    if !enabled(app) {
        return;
    }
    // Tauri restart is not a cancellable normal Quit; its installer/guard
    // admission must be integrated by 7.5 before activation.
    if code == Some(tauri::RESTART_EXIT_CODE) {
        return;
    }
    let membership = bindings(app);
    let result = state(app)
        .lock()
        .unwrap()
        .exit_request(code, &membership, Instant::now());
    if matches!(result, ExitRequest::Allow) {
        return;
    }
    api.prevent_exit();
    match result {
        ExitRequest::Begin => request(app),
        ExitRequest::Cancel(action) => dispatch(app, action),
        _ => {}
    }
}

#[tauri::command]
pub(crate) fn register_window_quit_guard(
    app: AppHandle,
    window: Window,
    registration: String,
) -> bool {
    if enabled(&app) {
        let action = state(&app)
            .lock()
            .unwrap()
            .register(window.label(), registration);
        dispatch(&app, action);
        true
    } else {
        false
    }
}

#[tauri::command]
pub(crate) fn unregister_window_quit_guard(app: AppHandle, window: Window, registration: String) {
    if enabled(&app) {
        let action = {
            let state = state(&app);
            let mut inner = state.lock().unwrap();
            if inner.registrations.get(window.label()) == Some(&registration) {
                // Renderer provider disposal is not native window destruction.
                // Keep independent ordinary Close admission fenced until its
                // own reply, reload or Destroyed.
                inner.registrations.remove(window.label());
                inner.cancel()
            } else {
                Action::None
            }
        };
        dispatch(&app, action);
    }
}

#[tauri::command]
pub(crate) fn complete_window_quit_guard(
    app: AppHandle,
    window: Window,
    attempt: u64,
    registration: String,
    ready: bool,
) {
    if enabled(&app) {
        let action = state(&app).lock().unwrap().acknowledge(
            window.label(),
            &Ticket {
                attempt,
                registration,
            },
            ready,
            Instant::now(),
        );
        dispatch(&app, action);
    }
}

#[tauri::command]
pub(crate) fn window_quit_guard_status(
    app: AppHandle,
    window: Window,
    attempt: u64,
    registration: String,
    waiting: bool,
) -> bool {
    if !enabled(&app) {
        return false;
    }
    let (active, focus, action) = state(&app).lock().unwrap().heartbeat(
        window.label(),
        &Ticket {
            attempt,
            registration,
        },
        waiting,
        Instant::now(),
    );
    dispatch(&app, action);
    if focus && let Err(error) = window.set_focus() {
        tracing::warn!(%error, "could not focus window awaiting its draft decision");
    }
    active
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> State {
        let mut state = State::default();
        state.register("one", "generation-one".into());
        state.register("two", "generation-two".into());
        state
    }

    fn membership() -> BTreeMap<String, Option<String>> {
        [
            ("one".into(), Some("project-a".into())),
            ("two".into(), Some("project-b".into())),
        ]
        .into_iter()
        .collect()
    }

    fn begin(state: &mut State, now: Instant) -> Ticket {
        let Action::Begin(label, ticket) =
            state.begin(vec!["one".into(), "two".into()], membership(), now)
        else {
            panic!("first exact window must be asked");
        };
        assert_eq!(label, "one");
        ticket
    }

    fn second(state: &mut State, first: &Ticket, now: Instant) -> Ticket {
        let Action::Begin(label, ticket) = state.acknowledge("one", first, true, now) else {
            panic!("ready first window must ask second");
        };
        assert_eq!(label, "two");
        ticket
    }

    #[test]
    fn normal_quit_requires_every_current_generation_and_consumes_one_exit() {
        let now = Instant::now();
        let mut state = setup();
        assert!(matches!(
            state.exit_request(None, &membership(), now),
            ExitRequest::Begin
        ));
        let first = begin(&mut state, now);
        assert_eq!(
            state.begin(vec!["one".into(), "two".into()], membership(), now),
            Action::None
        );
        let second = second(&mut state, &first, now);
        assert_eq!(state.acknowledge("one", &first, true, now), Action::None);
        assert!(!state.queue_commit(first.attempt, &membership(), now));
        // A stale renderer cannot reply on another window or generation.
        assert_eq!(state.acknowledge("two", &first, true, now), Action::None);
        let mut stale = second.clone();
        stale.registration = "unregistered-old-generation".into();
        assert_eq!(state.acknowledge("two", &stale, true, now), Action::None);
        assert_eq!(
            state.acknowledge("two", &second, true, now),
            Action::Commit(first.attempt)
        );
        assert!(state.queue_commit(first.attempt, &membership(), now));
        assert!(!state.queue_commit(first.attempt, &membership(), now));
        assert!(matches!(
            state.exit_request(Some(0), &membership(), now),
            ExitRequest::Allow
        ));
        assert!(matches!(
            state.exit_request(Some(0), &membership(), now),
            ExitRequest::Prevent
        ));
    }

    #[test]
    fn cancellation_thaws_ready_and_waiting_windows_without_approving_exit() {
        let now = Instant::now();
        let mut state = setup();
        let first = begin(&mut state, now);
        let second = second(&mut state, &first, now);
        assert_eq!(
            state.acknowledge("two", &second, false, now),
            Action::Cancel(vec![
                ("one".into(), first.clone()),
                ("two".into(), second.clone())
            ])
        );
        assert_eq!(state.acknowledge("two", &second, true, now), Action::None);
        assert!(!state.heartbeat("one", &first, false, now).0);
        let next = begin(&mut state, now);
        assert_ne!(next.attempt, first.attempt);
        assert_eq!(state.acknowledge("one", &first, true, now), Action::None);
    }

    #[test]
    fn renderer_reload_invalidates_even_queued_commit_and_prevents_stale_exit() {
        let now = Instant::now();
        let mut state = setup();
        let first = begin(&mut state, now);
        let second = second(&mut state, &first, now);
        assert_eq!(
            state.acknowledge("two", &second, true, now),
            Action::Commit(first.attempt)
        );
        assert!(state.queue_commit(first.attempt, &membership(), now));
        assert!(matches!(state.invalidate("one"), Action::Cancel(_)));
        assert_eq!(
            state.begin(vec!["one".into(), "two".into()], membership(), now),
            Action::None
        );
        assert!(matches!(
            state.exit_request(Some(0), &membership(), now),
            ExitRequest::Cancel(_)
        ));
        assert_eq!(
            state.begin(vec!["one".into(), "two".into()], membership(), now),
            Action::None
        );
        state.register("one", "new-renderer".into());
        assert_ne!(begin(&mut state, now).registration, first.registration);
    }

    #[test]
    fn missing_heartbeat_cancels_but_a_living_user_decision_can_wait() {
        let now = Instant::now();
        let mut state = setup();
        let first = begin(&mut state, now);
        let second = second(&mut state, &first, now);
        for seconds in [5, 10, 14, 20, 30] {
            let time = now + Duration::from_secs(seconds);
            assert!(state.heartbeat("one", &first, false, time).0);
            let (active, focus, _) = state.heartbeat("two", &second, true, time);
            assert!(active);
            assert_eq!(focus, seconds == 5);
        }
        let time = now + Duration::from_secs(46);
        let (active, _, action) = state.heartbeat("two", &second, true, time);
        assert!(!active);
        assert!(matches!(action, Action::Cancel(_)));
        assert!(!state.queue_commit(first.attempt, &membership(), time));
    }

    #[test]
    fn unregistered_topology_and_membership_changes_are_not_clean() {
        let now = Instant::now();
        let mut state = setup();
        assert_eq!(
            state.begin(vec!["one".into(), "missing".into()], membership(), now),
            Action::None
        );
        state.topology_changes = 1;
        assert_eq!(
            state.begin(vec!["one".into(), "two".into()], membership(), now),
            Action::None
        );
        state.topology_changes = 0;
        state.closing.insert("two".into());
        assert_eq!(
            state.begin(vec!["one".into(), "two".into()], membership(), now),
            Action::None
        );
        state.closing.clear();
        let first = begin(&mut state, now);
        let second = second(&mut state, &first, now);
        assert_eq!(
            state.acknowledge("two", &second, true, now),
            Action::Commit(first.attempt)
        );
        let mut retargeted = membership();
        retargeted.insert("one".into(), Some("other-project".into()));
        assert!(!state.queue_commit(first.attempt, &retargeted, now));
        let mut changed = membership();
        changed.insert("new".into(), None);
        assert!(!state.queue_commit(first.attempt, &changed, now));
        assert!(matches!(
            state.register("new", "gen-new".into()),
            Action::Cancel(_)
        ));
    }
}
