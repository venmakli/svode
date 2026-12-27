//! Admission and retry policy. The adapter supplies a monotonic clock and
//! delivers changes to the machine's access state, even while joining.

use std::{sync::Arc, time::Duration};

use serde::Serialize;
use svode_protocol::RuntimeError;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ConnectionPhase {
    #[default]
    Connecting,
    Connected,
    Reconnecting,
    Restarted,
    Rejected,
    NeedsLogin,
    HostUnavailable,
    RuntimeStopped,
    Stopping,
    Disconnected,
    MachineRemoved,
    MachineChanged,
    ProjectUnavailable,
    MissingCapability,
    UpdateHost,
    UpdateClient,
}

impl From<RuntimeError> for ConnectionPhase {
    fn from(error: RuntimeError) -> Self {
        match error {
            RuntimeError::AddressDenied => Self::Rejected,
            RuntimeError::CapabilityUnavailable => Self::MissingCapability,
            RuntimeError::IncompatibleRuntime { update_host: true } => Self::UpdateHost,
            RuntimeError::IncompatibleRuntime { update_host: false } => Self::UpdateClient,
            _ => Self::Reconnecting,
        }
    }
}

/// Client-side SSH evidence is not a new RuntimeError on the R2 wire.
#[derive(Clone, Debug)]
pub struct ConnectionFailure {
    pub error: RuntimeError,
    pub phase: ConnectionPhase,
    pub diagnostic: Option<String>,
}

impl ConnectionFailure {
    pub fn transport(phase: ConnectionPhase, diagnostic: String) -> Self {
        Self {
            error: RuntimeError::RuntimeUnavailable,
            phase,
            diagnostic: Some(diagnostic),
        }
    }

    pub fn stopped_local() -> Self {
        Self {
            error: RuntimeError::RuntimeUnavailable,
            phase: ConnectionPhase::RuntimeStopped,
            diagnostic: None,
        }
    }

    pub fn machine_changed() -> Self {
        Self {
            error: RuntimeError::AddressDenied,
            phase: ConnectionPhase::MachineChanged,
            diagnostic: None,
        }
    }

    pub fn hydration(error: RuntimeError) -> Self {
        if matches!(error, RuntimeError::AddressDenied) {
            // The handshake was authenticated, but the runtime does not
            // currently admit the saved project. Don't silently select it
            // (which can add a project to the host service).
            return Self {
                error,
                phase: ConnectionPhase::ProjectUnavailable,
                diagnostic: None,
            };
        }
        error.into()
    }

    fn automatic_retry(&self) -> bool {
        matches!(
            self.phase,
            ConnectionPhase::Reconnecting
                | ConnectionPhase::HostUnavailable
                | ConnectionPhase::RuntimeStopped
        )
    }
}

impl From<RuntimeError> for ConnectionFailure {
    fn from(error: RuntimeError) -> Self {
        Self {
            phase: error.clone().into(),
            error,
            diagnostic: None,
        }
    }
}

/// A suspension invalidates a channel even if the native event loop only
/// observes the subsequent resume. Removed machines cannot be resumed.
#[derive(Clone, Default)]
pub struct Access {
    phase: Option<ConnectionPhase>,
    suspension: Option<Arc<()>>,
}

impl Access {
    pub fn suspend(&mut self, phase: ConnectionPhase) -> bool {
        // A late disconnect from a forgotten window must not make its
        // binding resumable if the same machine is added again.
        if self.phase == Some(ConnectionPhase::MachineRemoved) {
            return false;
        }
        self.phase = Some(phase);
        self.suspension = Some(Arc::new(()));
        true
    }

    pub fn phase(&self) -> Option<ConnectionPhase> {
        self.phase
    }

    pub fn resume(&mut self) -> bool {
        if self.phase != Some(ConnectionPhase::Disconnected) {
            return false;
        }
        self.phase = None;
        true
    }

    pub fn check(&self) -> Result<(), RuntimeError> {
        if self.phase.is_some() {
            Err(RuntimeError::RemoteConnectionUnavailable)
        } else {
            Ok(())
        }
    }

    pub fn same_epoch(&self, other: &Self) -> bool {
        match (&self.suspension, &other.suspension) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        }
    }
}

const MIN_PAUSE: Duration = Duration::from_millis(250);
const MAX_PAUSE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Wait {
    Ready,
    After(Duration),
    Explicit,
}

/// One schedule per recipient, shared by the signal relay, ordinary requests
/// and outcome reads. Waking a timer never grants admission by itself.
#[derive(Default)]
pub struct Recovery {
    failure: Option<ConnectionFailure>,
    next: Option<Duration>,
    pause: Duration,
}

impl Recovery {
    pub fn wait(&self, now: Duration) -> Wait {
        match (self.failure.as_ref(), self.next) {
            (Some(_), None) => Wait::Explicit,
            (_, Some(next)) if now < next => Wait::After(next - now),
            _ => Wait::Ready,
        }
    }

    pub fn check(&self, now: Duration) -> Result<(), RuntimeError> {
        match &self.failure {
            Some(failure) if self.wait(now) != Wait::Ready => Err(failure.error.clone()),
            _ => Ok(()),
        }
    }

    pub fn failed(&mut self, failure: ConnectionFailure, now: Duration) -> RuntimeError {
        let delay = self.pause.max(MIN_PAUSE);
        self.next = failure.automatic_retry().then(|| now.saturating_add(delay));
        self.pause = (delay * 2).min(MAX_PAUSE);
        let error = failure.error.clone();
        self.failure = Some(failure);
        error
    }

    pub fn failure(&self) -> Option<&ConnectionFailure> {
        self.failure.as_ref()
    }

    pub fn lost(&mut self, now: Duration) {
        if self.failure.is_none() {
            self.failed(RuntimeError::RuntimeUnavailable.into(), now);
        }
    }

    pub fn retry_now(&mut self, local: bool) {
        // Local retry only probes for a restored owner. Remote login, explicit
        // server start and project selection need the authenticated dialog.
        if local
            || !self.failure.as_ref().is_some_and(|failure| {
                matches!(
                    failure.phase,
                    ConnectionPhase::NeedsLogin
                        | ConnectionPhase::RuntimeStopped
                        | ConnectionPhase::ProjectUnavailable
                )
            })
        {
            *self = Self::default();
        }
    }
}
