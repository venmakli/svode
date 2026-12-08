//! Runtime of external agents, free of Tauri and windows: the runtime plane
//! of the adapter registry, the ACP client, connections, session runtime
//! and the activity projection its hosts deliver. Desktop is one host; a
//! headless host drives the same library.

mod acp;
pub mod activity;
pub mod adapters;
pub mod catalog;
mod changes;
pub mod custom;
pub mod drafts;
pub mod environment;
mod error;
pub mod host;
pub mod identity;
pub mod interaction;
pub mod native_settings;
mod process;
mod projection;
pub mod prompt;
pub mod registry;
mod runtime;
pub mod session_files;
pub mod status;
pub mod turns;
pub mod writer;

pub use error::{AgentRuntimeError, SettingRefusal};
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub use runtime::SessionConnectionRootObservation;
pub use runtime::{
    AcpLaunch, AgentCapabilities, AgentCheck, AgentInfo, AgentRuntime, CanonicalPromptAcceptance,
    ConnectionId, ConnectionLease, ConnectionStatus, ExclusiveContinuedSelection,
    ExclusiveSourceStamp, ExistingSessionDirectory, IdleExclusiveWriter, LaunchEnvironment,
    LaunchRefused, LaunchValues, Retention, RuntimeConfig, ScopedNoSendRefusal, ScopedPrompt,
    ScopedPromptRejection, ScopedTerminalOrigin, ScopedTerminalReceipt, SessionFileProof,
    SessionSubscription, SessionTurnWitness, SessionWriterWitness, SettingValue,
};
